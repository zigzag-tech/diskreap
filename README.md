# diskreap

A hang-proof disk scanner and a **safe, categorized** cleaner for developer
machines and the coding agents that work on them.

It is built around two stages:

1. **Scan** (read-only), writing a plan:
   - quick (seconds)
   - full (about 30 s per TB on NVMe)
2. **Clean**: every item is re-verified right before anything is touched. It's a dry run unless you pass `--apply`.

`diskreap auto` runs both stages from an hourly timer, but only when the disk is actually getting full.

```
$ diskreap scan
host — 220.8G free of 1.8T (12%), level Low; quick scan in 11.8s

docker: 36.0G reclaimable in 1 item(s), 0 skipped
build-output: 17.4G reclaimable in 64 item(s), 71 skipped
      3.0G  ~/langchainjs/node_modules
      …
cache: 4.8G reclaimable in 11 item(s), 0 skipped
      4.5G  ~/.cache/google-chrome  unused > 7d (4.5G total)
worktree: 244.6M reclaimable in 3 item(s), 40 skipped
      2.8G  ~/worktrees/app/feature-x  — 16 uncommitted/untracked change(s)
REPORT ONLY (a human decides):
     94.1G  ~/project/.cache  — app cache, modified 2m ago — safe only if the app re-derives it
     46.2G  ~/old-images      — cold: nothing modified in 481d

TOTAL reclaimable now: 58.5G. Next: `diskreap clean` (dry run) → `diskreap clean --apply`
```

## Why another cleaner

Every rule here comes from cleaning a real 1.8 TB workstation that hit 100% while several coding agents were running on it:

- **`du` hangs.** A home directory holding sshfs, NFS, rclone or SMB mounts will block a plain `du`/`find` forever on one dead mount. diskreap reads the mount table first and never opens a mountpoint below its root. It also never crosses a device boundary, and a watchdog abandons and reports any directory whose syscalls stall for more than 15 s.
- **Speed.** The walk runs in parallel and stats nothing outside candidates in quick mode. A full walk of 1.3 TB took 32 s, against more than 10 minutes for `du`.
- **"Not running" doesn't mean "not needed".** A venv belonging to an on-demand (socket/timer/lease-started) service looks idle. diskreap refuses to touch any project that a systemd unit, cron entry or launchd plist references, or that a small config file one of them names references (a broker that starts engines on demand names their interpreters there). A reference through a directory symlink protects the symlink's target too.
- **A live project's local dependencies are live too.** Node reads a module and closes it, so nothing holds a dependency's files open. For every project a service references or a process is in, diskreap follows the local packages it loads from elsewhere on disk: npm `file:`/`link:` specs in its `package.json`, and symlinked `node_modules` entries (how npm installs a `file:` dep and how workspaces link members), transitively. Each dependency, and its own `node_modules`, is protected like a referenced path (2026-11-17: a launchd server importing `file:../../hub-core/packages/identity` crash-looped on restart after that package's `node_modules` was pruned).
- **A checkout linked into others is as live as they are.** A repo can mount a pinned sibling with a plain symlink (`app/packages/lib -> ~/deps/lib`), which no manifest names. diskreap notes every symlink that leads from one git checkout into another, and prunes the target's build output only when every checkout that reaches it (directly or through another) is itself idle, unused and unreferenced. A linked-to worktree is never removed, since that would leave the link dangling (2026-12-29: the `node_modules` of a pin 13 worktrees link to was pruned, and their local builds failed).
- **The scan must not disturb what it measures.** Listing a directory updates its atime, and `git status` rewrites the index. Naive tools therefore see everything as "just used". diskreap counts only *file* atime as use, and runs git with `--no-optional-locks`.
- **Read-only trees.** Sealed release copies (`chmod a-w`) make `rm -rf` fail. diskreap restores `u+rwx` on the directories it empties. It never uses sudo and refuses to run as root.
- **Categories, not paths.** Nothing is specific to one machine: rules match *kinds* of data and gate them on evidence (git-ignored, untracked, idle, merged, unreferenced).

## Categories

| Category | What | Gate | Action |
|---|---|---|---|
| `docker` | build cache, dangling images, and (critical only) images no container uses, created 7d+ ago | age (24h / 1h) | `docker builder/image prune`; `docker rmi` per unused tag (`image prune -a` silently skips tagged images on the containerd image store) |
| `tmp` | user-owned entries under `/tmp`, `/var/tmp`, `$TMPDIR`: top level first; an entry kept because of something *inside* it (an open file, a path on a command line, a recent write) is split and its entries judged one by one, down to 4 levels below the temp root (a Claude Code session's entries, `/tmp/claude-<uid>/<project>/<session>/<entry>`). A directory that is itself a process's cwd, or holds a socket, is never split | idle ≥ 7d (2d critical), not in use, no socket/FIFO inside (a tmux/ssh-agent rendezvous looks idle), every directory above it ours and nobody's cwd | delete |
| `agent-spool` | coding agents' per-session artifacts in their XDG state dir (`$XDG_STATE_HOME`, else `~/.local/state`, 4 levels down). A dir is an *agent state dir* by layout, never by app name: it holds a `*.sqlite` file, a `tool-output/` dir, or a dir of tool-call files only (`call_*.txt`, `toolu_*.txt`, `history-*.txt`). Units inside it: every file of those spool dirs, loose `history-*.txt`, each `checkpoints/<session-id>/` as one unit, and `model-choices-*.json` (per-run temp) | newest mtime and file atime older than 30d (spools, history, checkpoints) or 7d (`model-choices-*`), not in use, not referenced, no `.diskreap-keep`; fixed horizons at every level. `*.sqlite*` (the conversation database), transcripts and anything unmatched are never touched | delete |
| `log` | `*.log`, `*.log.N` ≥ 500 MB (100 MB critical); any other name only as an append-only text stream: time-stamped text records at both ends, complete last record, not a database/table name, not under a dot-dir or in a repo (src/stream.rs) | unwritten 24h (streams: unwritten and unread 7x that), not open, not tracked, not referenced | zstd (lossless) |
| `build-output` | any directory carrying a valid `CACHEDIR.TAG` (the cache-tagging standard Cargo, pip and others use; honored even outside git), `node_modules`, Cargo `target`, `build`†, `.dart_tool`, `.gradle`†, `.next`/`.nuxt`/`.svelte-kit`/`.angular`†, Python venvs (by `pyvenv.cfg`), `Pods`†, `.build`†, `.tox`, `.pytest_cache`, … | git-ignored, no tracked files, idle ≥ 3d (1d critical), project not in use, not referenced by a service | delete |
| `cache` | pip, uv, npm, pnpm, yarn, bun, cargo, go, gradle, maven, pub, conda pkgs, Playwright, Puppeteer, Chrome/Chromium/Firefox, Hugging Face, ModelScope, torch, Android, Xcode, `~/Library/Caches` | last use (file atime) beyond the horizon; files held open are kept; the tool's own prune where one exists. A cache linked to another disk is judged by that disk: kept while it has room. A Hugging Face or ModelScope model a service names by id (`org/name`, in its definition, in a config file or script that names, or in a script a running process was started with) is kept however old its last use looks: macOS does not record every read. The Hugging Face hub is judged by its links: a repo with every content file its snapshot links resolve to (so a deduplicating layout with a shared `hub/blobs/` store works), and content no link resolves to goes after 2d idle with its `<name>.<ext>` sidecars | prune |
| `cache` (unknown app, **under pressure**) | `~/.cache/<app>` with no row in the table above | judged as ONE unit, never file by file (aging a live content store's files breaks its pins): nothing inside used (mtime or file atime) for 3d, nothing in use, not referenced, no socket, no mount | delete the dir |
| `dedupe` (**under pressure**) | identical files inside caches: app caches in git checkouts that git ignores and does not track (`.cache`, `cache`, `*-cache`), and unknown `~/.cache/<app>` dirs. Render caches copied between worktrees and experiment folders that copy the previous run's outputs are the typical case (39 GiB on one host, where nothing was deletable) | regular files ≥ 1 MiB, ours, same size/owner/mode, unmodified for the build-output horizon (3d low, 1d critical), not open or named by a process, no `.diskreap-keep`, not a database/lock/partial by name, every hard link of the copy among the scanned files; narrowed by the first and last 64 KiB, then every byte compared; the clean re-checks the file right before an atomic swap | copy-on-write clone (btrfs, xfs) or hard link (ext4: a later in-place write through one path changes the other, hence caches only, idle files only, pressure only). Merging changes ctime, never mtime |
| `offloaded` (**under pressure**) | paths in the offload ledger (below) | current size and newest mtime equal the ledger's, not a git repo, not in use, not referenced | delete |
| `worktree` | linked git worktrees | clean, merged into the main branch (incl. patch-equivalent), not locked, no stash entry naming the branch, no ignored data except build artifacts, symlinks, files identical to the main checkout's, or directories holding only those, idle ≥ 3d (30d if HEAD is detached; or `worktree_merged_idle_minutes`, below), not in use, not referenced | `git worktree remove` (branch kept) |
| `backup` (**under pressure**) | backup output in a directory named `*backup*` (any case): dated files with a dump/archive extension there or in its subdirectories (two levels), and dated directories directly in it; grouped into series by name with stamps stripped (`unchain-20261104-043001.dump` → `unchain#dump`; a stamp is a run of digits and `-_.:` with ≥ 8 digits, so `2022` is not one) | older than the newest 3 of its series (only a sibling at least half its size counts as newer, so a job writing stubs cannot push real backups out), idle ≥ 1d, not in use, not referenced; never inside a git repo, an app's own dir (a dot-dir or an install root), or a copy of a home directory (it holds `.bashrc`, `.config`, …) | delete |
| report only | app caches inside repos, data unmodified for 90d+, trash; the newest 3 backups of a series, undated backups, backup dirs in repos/app dirs; unknown `~/.cache/<app>` ≥ 1 GiB still written or in use; full scan: git-ignored data ≥ 1 GiB in a checkout, `protect_paths` entries ≥ 1 GiB, dirs ≥ 1 GiB owned by another user (root) | — | listed for a human |

† only next to a matching project marker (`Cargo.toml`, `package.json`, `build.gradle`, `Podfile`, `Package.swift`, …).

"In use" covers the cwd, executable, open files and mmapped libraries of every process you can inspect, plus the bind-mount sources of running Docker containers and the cwd of every tmux pane. The tmux check matters because sandboxed agents are often non-dumpable, so `/proc/<pid>/cwd` is unreadable even for your own uid. On macOS this comes from `lsof`. If the snapshot can't be taken, everything counts as in use.

On macOS, iCloud items that are not downloaded are never fetched: they take no local space, and opening one can block forever.

A file the system will not open is given up on, not retried: macOS holds such an open while a privacy approval is pending (a removable volume, Documents). diskreap names the file and carries on. If the file is one that says what services use, everything that check protects is kept until it can be read, and cleanup that does not depend on it still runs. To allow access, add the installed `diskreap` under System Settings → Privacy & Security → Full Disk Access. macOS ties that approval to the program's signature, so `install.sh` signs with a Developer ID Application identity when the Mac has one, and the approval then survives updates (`DISKREAP_SIGN_IDENTITY` picks another identity; `-` skips signing).

## What is filling the disk: `diskreap growth`

```
$ diskreap growth --since 6h
/home/u: +9.4G in the last 6.0h (since 6h); free space -9.1G (whole filesystem, now 40.2G)

GREW (most specific directory, depth ≤ 4):
     +6.6G  /home/u/app/.cache/reconstruction/episode-7  (now 9.0G)
     +1.2G  /home/u/.codex/sessions
…
WRITING NOW (3 s sample of processes you may inspect; sudo for all):
     9.8M/s   421010  node             /home/u/worktrees/app/render
```

A snapshot is the size of every directory down to depth 4 (≥ 16 MiB; hard links counted once, other
mounts skipped), plus free space. `auto` saves one for `$HOME` every hour while it is low and every 6 h
otherwise (one walk, about 30 s per 200 GB at background priority); `growth` takes a fresh one and
compares it with the newest snapshot at least `--since` old. A directory whose growth is mostly one
child's is shown as that child. `status --hook` adds the fastest grower to its low-disk line. Snapshots
are kept 7 days in `~/.local/state/diskreap/growth/`. `diskreap growth /` sizes the whole filesystem
(`sudo env DISKREAP_ALLOW_ROOT=1`). Why not ctime scans: they take minutes and count every in-place
rewrite (a database churning) as growth.

## Tiers

- **Always safe** (any level, horizons by level): `docker`, `log`, `tmp`, `agent-spool` (fixed horizons), `build-output`, the `cache` table, merged clean `worktree`s.
- **Safe under pressure** (scan level `low` or `critical` only; at `ok` they say `only under disk pressure`): unknown app caches, `backup`s beyond the newest 3, `offloaded` data, `dedupe`.
- **Needs a human** (`report`, never removed; `why` names the rule): see the last row above. Dirty/unmerged worktrees are listed under `WORKTREES NEEDING A HUMAN`.

**Offload ledger.** A tool that copies data off-host appends one JSON object per line to `~/.local/state/diskreap/offloaded.jsonl` *after* verifying the copy:

```json
{"path": "/home/u/histo-reader-archive", "bytes": 27487790694, "mtime": 1789370235, "remote": "oss://bucket/archive/", "verified_at": 1789371000}
```

`bytes` is the sum of `st_size` of every non-directory entry (for a file, its size; `find P -type f -printf '%s\n'` summed), `mtime` the newest mtime of any entry, the root included (unix seconds), `remote` non-empty, `verified_at` > 0. The last line for a path wins; malformed lines are ignored with a warning. Anything that changed since (one byte, one touch) is skipped.

**Still critical.** When `auto` ends with `$HOME` still `critical`, it writes `~/.local/state/diskreap/needs-supervision.json` = `{"host","since","updated","level","avail_bytes","total_bytes","version"}` (`since` kept from an earlier marker; unix seconds) and exits **3**. Any non-dry run that finds the level below critical removes it. `status --json` carries it as `"needs_supervision"` (the object, or `null`), for an orchestrator to start a supervised run.

## Pressure levels

diskreap watches `$HOME`'s filesystem and every temp root (`/tmp`, `/var/tmp`, `$TMPDIR`) that lives on a different one. A full tmpfs counts too: it is RAM. A RAM-backed temp root (tmpfs, ramfs) is `low` once it is half full, so the hourly `auto` clears it, and its entries go after hours idle, not days: 24 h when ok, 6 h when low, 2 h when critical (a killed tool's `TemporaryDirectory` never cleans itself up, and leaked ones can fill a tmpfs within a day). `status` and the hook report each one under pressure, and temp entries are judged by their own filesystem's level.


| Level | Free space | Effect |
|---|---|---|
| ok | ≥ min(15% of the disk, 100 GiB) (at least min(10 GiB, 30%)) | daily maintenance only: clearly stale items (build output idle 14d, worktrees 7d, caches at 2× horizon, logs ≥ 1 GB idle 7d, Docker cache older than 7d) |
| low | below that | normal horizons |
| critical | < 5% of the disk, clamped to [3, 30] GiB | shorter horizons (build/worktree 1d, logs 100 MB/6h, caches at 25% of their horizon, unused Docker images) |

**Operator floor.** A host that keeps a large working set (an object store, build caches) can raise the `low` threshold with `min_free_gib`, in `~/.config/diskreap/config.json` (`{"min_free_gib": 120}`, path overridable with `DISKREAP_CONFIG`) or `DISKREAP_MIN_FREE_GIB` (wins over the file). Free space on `$HOME`'s filesystem below it counts as `low` (never `critical`, never a lower level), `auto` acts on it even under `--min-level critical`, and its stop target becomes at least 125% of the floor. A floor above half the filesystem is capped there; a malformed value exits 2. Temp filesystems are not affected.

**Protected paths.** Also in `~/.config/diskreap/config.json`: `protect_paths` is a list of globs (`~` allowed) that are never removed, and `protect_config_refs` is a list of `{"file": F, "keys": [K, ...]}`: every string stored under key K, at any depth of JSON file F, is protected (a missing F is ignored, an unparsable F warns). Use the second form for a tool that registers checkouts by path, e.g. `{"protect_config_refs": [{"file": "~/.config/zzops/config.human.json", "keys": ["sourceRoot"]}]}`. A `protect_paths` path, everything inside it, and any directory above it are skipped for every category. A `protect_config_refs` path and the directories above it are skipped, like a path named in a service unit; a malformed key exits 2.

**Fast rule for merged worktrees.** Hosts where agents create a worktree per task (several an hour, GBs each) fill up faster than a 3 to 7 day idle window frees them. `{"worktree_merged_idle_minutes": 120}` makes a worktree removable after that many minutes idle (minimum 30; default: off, the idle-days rule applies) when ALL of these hold: its HEAD is a strict ancestor of the already-fetched `origin/<default branch>` (no network; a missing `origin/` ref means skip, local `main` is not trusted), `git status` is clean, no process or tmux pane has it as cwd (or holds files open in it), nothing in it was touched inside the window, it is not locked, not protected by `protect_paths`/`protect_config_refs`, its branch matches no glob in `protect_worktree_branches` (e.g. `["agent/keep-*"]`), and the usual stash/ignored-data checks pass. Removal is `git worktree remove --force` plus `git worktree prune` (so submodule checkouts do not block it, and no submodule is ever deinitialised); the local branch is kept. Detached-HEAD worktrees keep the 30 day pin horizon.

**Integration branches.** If a repo lands on an integration branch and moves the default branch only on release, add `"worktree_integration_refs": ["origin/dev"]`: a worktree merged into the default branch or any listed `origin/<branch>` qualifies (same strict/idle/clean rules; the reason line names the ref that matched).

**Worktrees that hold work are reported, never deleted.** `diskreap scan` ends with `WORKTREES NEEDING A HUMAN`: every dirty or unmerged worktree, biggest first, with size, kind, time since last activity, branch, what is wrong, a best-effort owner (a process or tmux pane with that cwd, or the `git worktree lock` reason) and the path, plus a count and total size. `status` repeats the count from the last scan. `clean` (dry run or not) prints why each worktree is removed (`clean, merged into origin/main, idle 3h (needs 2h, worktree_merged_idle_minutes); branch X kept, no process inside`).

**Act below min(15%, 100 GiB), restore 15%.** The installed hourly guard runs `auto --min-level low`: it acts whenever less than min(15% of the disk, 100 GiB) is free (or less than `min_free_gib`): 15% on disks up to ~667 GiB, 100 GiB above that. Once it acts it keeps going until 15% is free again (at least min(15 GiB, 40%); the target has no cap, so a 1.8 TiB disk that drops under 100 GiB climbs back to 270 GiB — a capped target left zz-tower0 at 3% free for weeks). `status` prints both numbers; `status --json` has `low_avail_bytes` and `target_avail_bytes`. It escalates in this order: Docker, logs, temp dirs, agent spools, build output, caches, offloaded data, worktrees, old backups. It runs the full scan only if the quick plan wasn't enough, and at most every 6 h unless the disk is critical (a disk that safe cleanup cannot bring back would otherwise be walked every hour). What is left is report-only: a person or a supervised run decides about it.

## Install

```bash
git clone https://github.com/zigzag-tech/diskreap && cd diskreap
./install.sh                 # binary + hourly keep-above guard (acts below min(15%, 100 GiB)) (systemd user / launchd / cron) + agent skill links
./install.sh --claude-hook   # also warn Claude Code sessions when the disk is low
./install.sh --prebuilt BIN  # install a binary built elsewhere (same OS/arch) instead of cargo install — for hosts without a Rust toolchain
```

Or just the binary: `cargo install --git https://github.com/zigzag-tech/diskreap`.

On Linux, user timers need lingering to run while you're logged out: `sudo loginctl enable-linger $USER`.

## Usage

```bash
diskreap status                 # free space, level, last plan
diskreap scan [--full] [-v] [--json] [--level low|critical]
diskreap clean [--apply] [-c CATEGORY]...   # docker log tmp agent-spool build-output cache offloaded worktree backup
diskreap auto [--dry-run] [--min-level ok|low|critical]   # schedule `--min-level ok` daily for maintenance; exit 3 = still critical
diskreap reap PATH --approval NOTE   # remove one human-approved report-only item
diskreap status|clean --json          # machine-readable, for orchestrators
diskreap du [PATH] [--depth N] [--top N]   # hang-proof du
```

- **State:** `~/.local/state/diskreap/`. It holds `plan.json` and `actions.jsonl`, an append-only audit log of everything that was compressed, pruned or removed. Per-item `est_bytes` are logical sizes. Each run's `run-summary` line holds the measured `df` gain, which on btrfs/ZFS keeps growing for a while after the run.
- **Protect a directory:** put an empty `.diskreap-keep` file in it.

## Supervised cleanups from Benchday (`diskreap serve`)

`diskreap serve` makes this host's diskreap a service of the
[Benchday](https://benchday.app) **Disk Cleanup** plugin: a person picks a machine,
gives instructions, watches candidates stream in, decides and comments per item,
confirms, and diskreap executes with progress and before/after free space. Install
it with `./install.sh --serve` (a systemd user service / launchd agent). It talks
only to the Benchday daemon's local socket (`~/.local/state/benchday-daemon/streams-ingress.sock`,
same user) and reconnects on its own.

- **Instructions only narrow.** Free text ("only caches older than 30d", "never touch
  ~/archive", "free 25%", "report only") is read by a deterministic parser; clauses it
  does not understand go to a YakGrid LLM router when one answers on
  `127.0.0.1:8188` (`llm_base_url` in the config; `"llm": false` turns it off) and are
  otherwise shown back as not understood. An instruction can remove candidates or
  lower an action; it can never make diskreap consider something its safety floor
  excludes.
- **Every candidate** carries size, age, category, a tier (`safe`, `pressure`,
  `human`, `protected`), a proposed action (`delete` for regenerable data diskreap
  would clean, `archive` for the rest when a destination is configured, `keep`
  otherwise), diskreap's reason, regenerable / personal-data / in-use / owner signals,
  and the last decision and comment for the same path. Photos, video and documents
  default to `keep` and are never deleted without archive. At most 400 per run.
- **Nothing changes without a person.** Decisions, rule edits and execution accept only
  human writers (`user:` principals through the Benchday hub); execution names the
  digest of the decided set it was shown and is refused if anything changed since.
  Each item is re-verified right before it is touched (the scanner's own check, or
  `reap`'s floor), and protect paths, protect rules and `.diskreap-keep` hold however
  the item got in.
- **Archive before delete.** `{"archive": {"dest": "cos:bucket/prefix", "script":
  "~/xc-setup/scripts/offload-verified.sh"}}` in the config: the script copies with
  checksums, verifies, and removes the source only on zero differences. With no
  destination an archive is refused, never turned into a delete.
- **Decisions become policy.** `~/.local/state/diskreap/feedback.jsonl` (2 MiB, rotated
  once) records every decision and comment; `policy.json` (at most 256 rules) holds
  rules. "Remember" on a decision creates an enabled rule (`keep` → `protect`); repeated
  keeps under one directory or in one category suggest a *disabled* learned rule that
  applies only once enabled. Enabled `protect` rules apply to `scan` and `auto` too.
  `runs/` keeps the 3 newest runs; `intents.json` the 64 newest requests.
- **Report-only items from any scan** (the timer, a weekly report pass, `diskreap scan`)
  appear as the latest run when no supervised run is newer.

Contracts and the plugin live in Benchday (`openspec/changes/disk-cleanup-plugin`).
Tests: `tests/serve-e2e.py [binary]` drives the real binary against a fake daemon in a
throwaway `$HOME`.

## Agent skill

`skills/disk-cleanup/SKILL.md` teaches coding agents (Claude Code, Codex, and others) the two-stage workflow. It also tells them to present report-only items to a human rather than delete them.

## Tests

```bash
cargo test                  # unit tests
cargo build --release && tests/e2e.sh   # real git repos/worktrees in a throwaway $HOME
```

Test hooks (never set them on a real host): `DISKREAP_TMP_ROOTS` (`:`-separated) replaces the temp roots, so the suite never touches the machine's `/tmp`; `DISKREAP_TEST_AVAIL_BYTES` makes every filesystem report that many bytes free (announced on stderr), to reach `critical` without filling a disk.

## License

MIT
