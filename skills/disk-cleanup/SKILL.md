---
name: disk-cleanup
description: >-
  Free disk space safely with `diskreap` — a hang-proof scanner plus a categorized, re-verifying
  cleaner. Use when a disk is low/full ("No space left on device", ENOSPC, builds failing on
  write, a session hook says DISK LOW/CRITICAL), when asked to "clean up disk", "free space",
  "what's using my disk", "why is the disk full", "what is writing / filling the disk", or before writing large outputs on a nearly
  full machine. Two stages — scan (quick or full, read-only) → clean (dry run, then --apply).
---

# Disk cleanup with diskreap

`diskreap` never deletes anything during a scan, and re-checks every item right
before acting. **Use it instead of `du` / `find` / `ncdu` over `$HOME`**: those
stat into network mounts (sshfs, NFS, rclone, SMB) and can hang forever;
diskreap reads the mount table first and never opens another mount, and a
watchdog abandons any directory that stalls.

If `diskreap` is not installed: `cargo install --git https://github.com/zigzag-tech/diskreap`
(then optionally `./install.sh` from a clone for the hourly timer).

## Stage 1 — scan (read-only)

| Command | When | Cost |
|---|---|---|
| `diskreap status` | how bad is it? | instant (statvfs) |
| `diskreap scan` | **quick**: candidates down to depth 6, only candidates are sized | seconds |
| `diskreap scan --full` | **complete**: every file sized, deep candidates, largest dirs, cold-data report | ~30 s per TB on NVMe |
| `diskreap du [PATH] --depth N` | hang-proof `du` replacement | like `--full`, one tree |
| `diskreap growth [--since 6h]` | **what is filling it**: directories that grew since an earlier snapshot (the hourly `auto` saves them), most specific first, plus processes writing now | one walk (~30 s per 200 GB) + 3 s sample |

Start with the quick scan. Run `--full` when the quick result is not enough, when
you need to know *where* the space is, or when looking for cold data. Add `-v`
to see every candidate and why each skipped one was skipped; `--json` for machine use.
A scan writes the plan to `~/.local/state/diskreap/plan.json`.

### Reading the report

Each category lists what is reclaimable now, plus skipped items with the reason:

- **docker** — build cache older than 24h (1h when critical) and dangling images;
  images no container uses (created 7d+ ago) only when critical. Sizes are
  upper bounds: recent cache is kept and image layers may be shared.
- **log** — `*.log` / `*.log.N` ≥ 500 MB (100 MB critical), unwritten for 24h,
  not open, not tracked by git → compressed with zstd (lossless). Any other name only as an
  append-only text stream (time-stamped text at both ends, not a database, not in a dot-dir
  or repo), unwritten and unread 7d.
- **tmp** — your own entries under `/tmp`, `/var/tmp`, `$TMPDIR`, untouched 7d
  (2d critical), not in use (open, cwd, or named on a command line), and holding
  no socket/FIFO. An entry kept for something inside it is split and its entries
  judged one by one, down to 4 levels below the temp root.
- **agent-spool** — coding agents' per-session files in XDG state dirs (found by
  layout: a `*.sqlite`, `tool-output/` or tool-call spool dir): spooled tool
  output, `history-*.txt` and `checkpoints/<session>/` idle 30d, and
  `model-choices-*.json` idle 7d. The conversation database is never touched.
- **build-output** — regenerable trees: `node_modules`, Cargo `target`, `build`
  (with a project marker), `.dart_tool`, `.gradle`, `.next`/`.nuxt`/…, Python
  virtualenvs (found by `pyvenv.cfg`, any name), `Pods`, tool caches. Only if
  git-ignored, untracked, idle ≥ 3d (1d critical), the project is not in use by
  any process or container, and **no systemd unit / cron / launchd job
  references the project** (an on-demand service is usually not running).
- **cache** — re-downloadable caches (pip, npm, pnpm, uv, cargo, go, gradle,
  maven, pub, conda pkgs, Playwright/Puppeteer browsers, browser caches,
  Hugging Face / ModelScope / torch models, Xcode DerivedData, `~/Library/Caches`),
  pruned by last use (file atime) — only entries unused for the horizon go. The Hugging Face
  hub is judged per repo through its links (shared blob stores included); content no link
  resolves to goes after 2d idle.
- **worktree** — linked git worktrees that are clean (no changes, no untracked
  files), fully merged into the main branch (incl. rebased equivalents), not
  locked, with no stash naming the branch and no ignored data beyond build
  artifacts or symlinks (an ignored `.env` that differs from the main checkout's keeps it),
  idle ≥ 3d (30d when HEAD is detached — likely a pin), not in use by a process
  or a tmux pane. The branch is kept.
- **Under pressure only** (level low/critical): unknown `~/.cache/<app>` dirs
  unused 3d as a whole, dated dumps/archives/snapshot dirs beyond the newest 3 of
  their series in a `*backup*` dir (`backup`; never photos, documents, year folders
  or a copy of a home directory), and data an offload ledger says is verified off-host
  (`offloaded`).
- **REPORT ONLY** — never auto-cleaned: app-local caches inside repos, data not
  modified for 90d+, trash, the newest 3 backups, live unknown app caches ≥ 1 GiB,
  and (full scan) git-ignored data, protected paths and root-owned dirs ≥ 1 GiB. **A human decides.** Present these to the user with
  sizes; do not delete them yourself unless the user says which.

Skipped worktrees ("uncommitted changes", "commits not in main") are often
the biggest remaining items: tell the user; do not discard work.

## Stage 2 — clean

```bash
diskreap clean                         # dry run: exactly what would happen
diskreap clean --apply                 # act on the plan (re-verifies each item first)
diskreap clean --apply -c docker -c build-output   # only some categories (docker log tmp agent-spool build-output cache offloaded worktree backup)
```

The plan expires after 6h — rescan if needed. Every action is appended to
`~/.local/state/diskreap/actions.jsonl` (what, where, estimated bytes; each run
ends with a `run-summary` line holding the measured df gain).

## Automatic mode

`diskreap auto --min-level low` is installed as an hourly guard (systemd user
timer / launchd / cron); routine maintenance is a daily `diskreap auto --min-level ok`
or an orchestrator calling `scan`/`clean --json`. `auto` does nothing below its level. When free space drops below
min(15% of the disk, 100 GiB) (**low**; or below the host's `min_free_gib`) it runs a quick scan + clean,
escalating to a full scan, and stops once 15% is free again (no cap: a 1.8 TiB disk climbs back to 270 GiB). Below 5% or 10 GiB (**critical**) the
age horizons shorten. If `$HOME` is still critical afterwards it exits 3 and writes
`~/.local/state/diskreap/needs-supervision.json` (`status --json` → `needs_supervision`). Check its log with `journalctl --user -u diskreap` (Linux)
or `~/.local/state/diskreap/auto.log` (macOS).

## Protecting something

Put an empty `.diskreap-keep` file in a directory: nothing inside it is ever a
candidate. Use it for anything expensive to rebuild that a rule would otherwise match.

## Workflow for an agent

1. `diskreap status` — level and free space.
2. `diskreap scan` → summarize the categories and totals for the user. If space keeps
   dropping, `diskreap growth` names where it goes; do not hand-roll `find -cmin` scans.
3. If the user asked to clean (or the disk is critical and you are blocked):
   `diskreap clean` (show the dry run), then `diskreap clean --apply`.
4. If still low: `diskreap scan --full -v`, then present the REPORT ONLY and
   skipped-worktree items, biggest first, and let the user choose. Never `rm -rf`
   report-only items, data, backups, or unmerged work on your own judgment.
5. Never run diskreap as root or with sudo; it only cleans the invoking user's files.
