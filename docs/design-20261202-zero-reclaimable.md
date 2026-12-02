# Design note 2026-12-02: "0 B reclaimable" on a 98% full disk

## The case

xc-tower-ubuntu, `/home` 1.8 TiB with 42 GiB free (level low). A training-custody job
refuses to archive below 40 GiB free. `diskreap scan --full` reported **0 B reclaimable**
while `~/.cache` held 364 GiB, `~/worktrees` 357 GiB (505 worktrees "needing a human",
225.7 GiB) and `~/.local/state` 55 GiB.

## Why it said 0 B (from `scan --full -v` and the plan)

| Where | Size | Why it was not reclaimable |
|---|---|---|
| `~/.cache/huggingface/hub` | 337 GiB | Deduplicating layout: content in a shared `hub/blobs/<xx>/<sha>` store (marker `.huggingface-shared-blobs`, `<sha>.refs`/`.lock` sidecars), repos hold only symlinks. The rule aged the hub's **top-level entries**: each `models--*` was a few KiB of links, `blobs/` one 272 GiB unit used yesterday. Result "nothing unused > 45d" (0 B, so dropped from the plan as noise). Latent hazard: the day the whole store looked idle it would have gone as ONE entry, leaving every repo dangling. 14 content files (29 GiB) no link resolved to — a removed repo's leftovers — were invisible. |
| same, as build output | 337 GiB | `CACHEDIR.TAG` makes the walker offer it as build output too; correctly refused ("no project manifest"). Harmless, just noise. |
| 161 merged worktrees | 107 GiB | Clean, merged into origin/main, idle — and kept for `fixtures/mesh-egress/`: an **ignored directory holding only symlinks** (8 KiB) that a link script creates. `ignored_data` allowed an ignored *symlink* but treated any ignored *directory* as data without looking inside. |
| 276 worktrees "HEAD is not an ancestor of origin/main" | 177 GiB | Active 2 h to 3 d ago and not landed (fast rule needs strict ancestry; the slow rule needs 3 d). Mostly pushed agent branches in flight. Correctly kept. |
| 104 dirty / 43 with unlanded commits | 43 GiB | Work. Correctly kept, listed for a human. |
| build output inside those worktrees | small | Refutes the guess that unmerged worktrees hide big `node_modules`/`target`: a benchday worktree is ~714 MiB, nearly all tracked files; its `node_modules` are links. |
| `~/.cache/uv` | 20 GiB | `uv cache prune` is the right tool and frees ~0: `archive-v0` entries are what installed venvs link to. Correct. |
| `~/.local/state/{jingway-worker,livestack-workloads}`, `~/.config/benchday/client`, `~/.codex/sessions` | 22+22+44+25 GiB | Live app data / content stores. No generic rule can know their invariants; only their owners can GC them. Correctly not touched. |

## Options weighed

1. **Correctness fixes** (chosen). Two rules were wrong about what they looked at:
   - *HF hub by links.* Units are repos (`models--`/`datasets--`/`spaces--`), each judged
     with every content file its links resolve to inside the hub (last use = newest use of
     any of them; held open/mapped by a process or referenced by a service = kept). A repo
     that goes takes the content no remaining link resolves to. Content in a `blobs` dir
     that **no link resolves to** is an orphan: HF only opens content through a snapshot
     link, so nothing can load it; it goes after 2 days idle (a download writes the blob
     before its link), with its `<name>.<ext>` sidecars. Dot-files (the layout's marker)
     are never units. Works for HF's own layout too (a stale revision's unlinked blobs).
   - *Ignored directories are judged by content.* An ignored dir whose entries are all
     symlinks, artifact dirs, or files identical to the main checkout's loses nothing when
     the worktree goes. Anything else, or more than 10 000 entries, still counts as data.

   Both are general (no path, no host), make existing safety arguments true rather than
   weaker, and together reach the target here (≈107 + 29 GiB) without any new risk tier.

2. **Levels (an opt-in aggressive tier).** Two candidates were measured:
   - *Pushed worktrees*: clean, no stash, no unique ignored data, idle ≥ N days, and HEAD
     contained in an `origin/*` ref. ~300 worktrees / ~205 GiB here. No commit would be
     lost (the work is on the remote, the local branch is kept), but it removes the
     checkout of unlanded work that an agent may resume, which the operator's rule "never
     delete unmerged work" reads as off limits. Not built now; a future
     `worktree_pushed_idle_days` (default off) is the shape if an operator asks for it.
   - *Models by a shorter horizon*: ~110 GiB of models were idle 10 days, but several are
     served on demand by inference services that name them only in code, and a re-download
     is tens of GiB. Shortening the horizon trades a safety property for space; not done.
     The 45 d horizon now works (before the fix no horizon could have reclaimed anything).

3. **An operator policy or prompt.** `diskreap serve` already takes free-text
   instructions that can only *narrow*, and `config.json` has `protect_paths`,
   `protect_config_refs`, `worktree_integration_refs`. A policy that can *widen* what is
   deleted is exactly the kind of input that should not bypass the per-rule evidence gates;
   it would not have fixed either bug above. Not done.

## Not handled, on purpose — and what that left on the table

App-owned stores (`livestack-workloads/authority`, `jingway-worker/repo-sync`,
`~/.config/benchday/client`, agent session logs) need their owners' GC. They stay
report-only.

The same day, those stores turned out to be the largest wins, freed by hand by another
agent: 94 GiB of a sync tool's `integration/` scratch trees for runs that had succeeded
more than 7 days earlier, and a 44 GiB append-only event journal that zstd compressed to 83 MiB.
diskreap saw neither (one sits in `~/.local/state`, the other in `~/.config`, and neither
matches any rule). Neither a level nor a widening policy fixes this generally: what makes
such data disposable ("the run succeeded", "the journal is append-only and replayed from
the start") is known only to the app. The general mechanism is the one diskreap already
has for offloaded data — **the owner declares, diskreap verifies and acts**:

- a reclaim ledger, like `offloaded.jsonl`, where an app appends
  `{"path", "bytes", "mtime", "reason"}` for a tree it no longer needs. diskreap removes the
  tree only if it is unchanged since (same size, same newest mtime), not in use and not referenced;
- the `log` rule widened to any large file that is append-only and unwritten for the
  horizon, not just `*.log`. **Implemented in 0.7.2** (below).

The ledger is still a follow-up. Neither was needed to reach the target on 2026-12-02.

## 0.7.2: append-only text streams beyond `*.log` (src/stream.rs)

zstd is lossless, but compressing renames the file (`x` → `x.zst`): any reader that opens the
path, or seeks into it by byte offset, breaks. So "append-only" has to be shown, not assumed
from a name. A file of any name is compressed only when all of this holds:

| Evidence | How it is read | What it excludes |
|---|---|---|
| text records at both ends | a 64 KiB sample of the head and of the tail: no NUL byte, valid UTF-8, ≥ 16 lines each | SQLite (also by its `SQLite format 3` magic), its WAL/journal, LMDB, parquet, archives, weights: every format a reader seeks into by offset is binary |
| time-stamped records | ≥ 80% of the sampled lines at EACH end carry an ISO date, a clock time or a 10/13-digit epoch | datasets, source, documents, prose: text, but not a stream of events |
| a complete last record | the file ends with `\n` | a file mid-write |
| not a database or table by name | `.db .sqlite* -wal -shm -journal .wal .ldb .mdb .idx .pack .csv .tsv .parquet .arrow .lock .part …`, already compressed (`.zst .gz` and magic) | names that promise structure even when the sampled ends look like text |
| not app-owned state | not below a dot-dir of `$HOME` (`~/.config`, `~/.local/state`, …), not inside a git checkout | an app's own journal that it replays by path at start (the 44 GiB journal of 2026-12-02 lives in `~/.config`: that is the owner's call, via the ledger) |
| idle for 7x the log horizon | mtime AND atime older than 7 d (low), 42 h (critical), 49 d (ok); the samples are read with O_NOATIME | anything still read or written |

Then the existing `log` gates: at least the level's size threshold (500 MB low, 100 MB critical,
1 GB ok), not open by any process, not referenced by a service/cron/config (`protect_paths`
included), not tracked by git, re-checked right before compressing. The walker never reports
files under a `.diskreap-keep` dir, and the verdict checks the marker again. A large file that
fails the content or placement evidence is not listed at all (a full scan meets every model and
database; they are simply not this rule's business). A quick scan stats only likely names
(`.jsonl .ndjson .out .err .txt .trace .events`); a full scan considers every name.

Not proven, and accepted: a tool that tails a stream by saved offset after a week of silence
(a log shipper's cursor). The process is not running (not open), no unit names the file, and
the horizon is a week. The same risk has always applied to `*.log`.
