#!/usr/bin/env bash
# End-to-end: build a throwaway $HOME with real git repos/worktrees and check
# every verdict, then apply and check what is gone and what survived.
#   tests/e2e.sh [path/to/diskreap]
# Run it on a host without an on-access file scanner: Tencent Cloud's YunJing (YDService, fanotify)
# reads every new file within a second, which resets the atime the idle/last-use checks age by, so
# those checks fail at random there (zz-tower2, 2026-12-25). `ls -l /proc/*/fd | grep fanotify` finds one.
set -euo pipefail

B="${1:-$(cd "$(dirname "$0")/.." && pwd)/target/release/diskreap}"
T="$(mktemp -d)"
trap 'kill $(jobs -p) 2>/dev/null; chmod -R u+w "$T" 2>/dev/null; rm -rf "$T"' EXIT
H="$T/home"
mkdir -p "$H"
mkdir -p "$T/tmp"
# DISKREAP_TMP_ROOTS: judge (and clean) only our own temp root, never this machine's /tmp.
unset XDG_STATE_HOME   # agent state dirs are looked for under $HOME/.local/state
export TMPDIR="$T/tmp" DISKREAP_TMP_ROOTS="$T/tmp" HOME="$H" DISKREAP_STATE="$T/state" GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
big() { mkdir -p "$(dirname "$1")"; head -c "$2" /dev/urandom >"$1"; }
huge() { mkdir -p "$(dirname "$1")"; fallocate -l "$2" "$1" 2>/dev/null || head -c "$2" /dev/zero >"$1"; }

cd "$H"
git init -q -b main repo
cd repo
printf 'artifacts/\nnode_modules/\n*.log\n.env\nvenv/\n' >.gitignore
echo '{}' >package.json
echo 'A=1' >.env
git add .gitignore package.json && git commit -qm init
git init -q --bare ../origin.git && git remote add origin ../origin.git && git push -q origin main   # origin/main, as agents' clones have
big node_modules/a/big 30M
big artifacts/run1/hub/node_modules/x/big 20M
echo '{}' >artifacts/run1/hub/package.json   # a staged release copy carries its manifest
chmod -R a-w artifacts/run1/hub # sealed release copy
head -c 120M /dev/zero >app.log

wt() { git worktree add -q "../$1" -b "$1"; }
wt wt-merged
wt wt-unmerged && (cd ../wt-unmerged && echo x >f && git add f && git commit -qm wip)
wt wt-stashed && (cd ../wt-stashed && echo y >>package.json && git stash -q)
wt wt-locked && git worktree lock ../wt-locked
wt wt-envdiff && echo 'A=2' >../wt-envdiff/.env
wt wt-envsame && cp .env ../wt-envsame/.env
git worktree add -q --detach ../wt-detached
# Fast-rule fixtures (aged 3 hours below, not 60 days): clean+merged, dirty, protected-by-branch, unmerged.
wt wt-recent; wt wt-recentdirty; wt keepme-recent; wt wt-recentahead
echo z >>../wt-recentdirty/package.json
(cd ../wt-recentahead && echo a >g && git add g && git commit -qm ahead)
big ../wt-merged/node_modules/z/big 15M

# A project whose venv an (absent) service references: protected.
git init -q -b main "$H/svc"
(cd "$H/svc" && printf 'venv/\n' >.gitignore && echo x >requirements.txt && git add . && git commit -qm i)
big "$H/svc/venv/lib/big" 12M
# Command-pruned caches (the tool path is under $HOME): a small one is not worth the tool's prune.
big "$H/miniconda3/pkgs/small/blob" 2M
mkdir -p "$H/miniconda3/bin"; printf '#!/bin/sh\nexit 0\n' >"$H/miniconda3/bin/conda"; chmod +x "$H/miniconda3/bin/conda"
touch "$H/svc/venv/pyvenv.cfg"
mkdir -p "$H/.config/systemd/user"
printf '[Service]\nExecStart=%s/svc/venv/bin/python -m srv\n' "$H" >"$H/.config/systemd/user/svc.service"

# Regression 2026-11-17: local npm dependencies of a served and of a running project. Node
# closes what it imports, so only the dependency edge protects them: a `file:` spec of a
# project a unit names, and a scoped node_modules symlink of a project a process is in.
for r in hubc libc; do
  git init -q -b main "$H/$r"; mkdir -p "$H/$r/packages/p"; echo '{}' >"$H/$r/packages/p/package.json"
  (cd "$H/$r" && printf 'node_modules/\n' >.gitignore && git add . && git commit -qm i)
  big "$H/$r/packages/p/node_modules/zod/big" 12M
done
mkdir -p "$H/srvapp" "$H/liveapp/node_modules/@s"
printf '{"dependencies":{"@hub/p":"file:../hubc/packages/p"}}\n' >"$H/srvapp/package.json"
printf '[Service]\nWorkingDirectory=%s/srvapp\nExecStart=/usr/bin/node server.js\n' "$H" >"$H/.config/systemd/user/srvapp.service"
ln -s "$H/libc/packages/p" "$H/liveapp/node_modules/@s/p"

# Regression 2026-12-29: a pinned checkout other checkouts mount by a plain symlink. It is as live
# as its liveliest user (pinlive: a user active just now; pinrun: a user a process is in), and
# prunable again once its users are idle (pinidle). A linked-to worktree is never removed.
for r in pinlive pinrun pinidle useractive userrun useridle; do
  git init -q -b main "$H/$r"; mkdir -p "$H/$r/packages/m"; echo '{}' >"$H/$r/packages/m/package.json"
  (cd "$H/$r" && printf 'node_modules/\npackages/pin*\n' >.gitignore && git add . && git commit -qm i)
done
for r in pinlive pinrun pinidle; do big "$H/$r/packages/m/node_modules/ws/big" 12M; done
ln -s "$H/pinlive" "$H/useractive/packages/pin"
ln -s ../../pinrun "$H/userrun/packages/pin"          # relative
ln -s "$H/pinidle" "$H/useridle/packages/pin"
(cd "$H/repo" && wt wt-linked); ln -s "$H/wt-linked" "$H/useridle/packages/pinwt"

mkdir -p "$H/plain/node_modules" && big "$H/plain/node_modules/f" 12M
# An exported (non-git) Cargo tree: target/ declares itself a cache via CACHEDIR.TAG.
big "$H/exported/daemon/target/release/big" 12M
printf 'Signature: 8a477f597d28d172789f06886806bc55\n' >"$H/exported/daemon/target/CACHEDIR.TAG"
echo '[package]' >"$H/exported/daemon/Cargo.toml"
big "$H/.cache/huggingface/hub/models--old/w" 11M
big "$H/.cache/huggingface/hub/models--new/w" 11M
# Idle by file times, but named by id in the script a unit's config file starts.
big "$H/.cache/huggingface/hub/models--acme--Voice-1.7B/w" 11M
big "$H/.cache/modelscope/hub/models/acme/Voice-1___7B/w" 11M; big "$H/.cache/modelscope/hub/models/acme/unused/w" 11M
mkdir -p "$H/ttsd"; echo 'MODEL = os.environ.get("TTS_MODEL", "acme/Voice-1.7B")' >"$H/ttsd/server.py"
printf '{"argv": ["/usr/bin/python3", "%s/ttsd/server.py"]}\n' "$H" >"$H/ttsd/node.json"
printf '[Service]\nExecStart=/usr/bin/python3 -m node %s/ttsd/node.json\n' "$H" >"$H/.config/systemd/user/ttsd.service"

big "$T/tmp/stale-build/blob" 11M
big "$T/tmp/live-session/blob" 11M
python3 -c "import socket,sys; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1])" "$T/tmp/live-session/sock"

# Regression 2026-10-02: installations that look like idle build output.
TAG='Signature: 8a477f597d28d172789f06886806bc55'
big "$H/.local/share/uv/tools/ytdl/lib/big" 12M            # uv tool venv: tagged by uv itself
touch "$H/.local/share/uv/tools/ytdl/pyvenv.cfg"; echo "$TAG" >"$H/.local/share/uv/tools/ytdl/CACHEDIR.TAG"
mkdir -p "$H/.local/bin" "$H/.local/share/uv/tools/ytdl/bin"; touch "$H/.local/share/uv/tools/ytdl/bin/ytdl"
ln -s "$H/.local/share/uv/tools/ytdl/bin/ytdl" "$H/.local/bin/ytdl"
big "$H/apps/tool/venv/lib/big" 12M; touch "$H/apps/tool/venv/pyvenv.cfg"   # venv with no project beside it
printf '#!%s/apps/tool/venv/bin/python\n' "$H" >"$H/.local/bin/tool"; chmod +x "$H/.local/bin/tool"
git init -q -b main "$H/active"                               # tagged Cargo target in a repo someone works in
(cd "$H/active" && echo '[package]' >Cargo.toml && printf 'target/\n' >.gitignore && git add . && git commit -qm i)
big "$H/active/target/debug/big" 12M; echo "$TAG" >"$H/active/target/CACHEDIR.TAG"

# Temp split one level down (and further, to 4 levels): a kept dir's entries are judged one by one.
big "$T/tmp/sess/old-a/blob" 11M; big "$T/tmp/sess/live/blob" 11M                 # live/blob held open below
big "$T/tmp/sess2/mod/x.mjs" 11M; big "$T/tmp/sess2/other/blob" 11M              # x.mjs named on a command line only
big "$T/tmp/claude-1000/proj/sess/scratch-old/blob" 11M; big "$T/tmp/claude-1000/proj/sess/live.txt" 11M
big "$T/tmp/deep/a/b/c/old/blob" 11M; big "$T/tmp/deep/a/b/c/live" 11M          # c is 4 deep: never split
big "$T/tmp/sess/input/blob" 11M                                                  # old mtime, read recently (atime set below)
# Unknown ~/.cache/<app> dirs: one idle, one (>= 1 GiB) held open.
big "$H/.cache/oldapp/store/blob" 11M
huge "$H/.cache/liveapp/pins/blob" 1100M
# Backups: a dated series of 5 (two beyond the newest 3), and a series whose newer runs are stubs.
for d in 1 2 3 4 5; do big "$H/db-backups/host1/unchain-2026110$d-043001.dump" 11M; done
big "$H/db-backups/stubs/site-20261101.tar" 11M
big "$H/db-backups/stubs/notes/a" 1K; big "$H/old-backup/cas/d895982f4f09ac4f" 11M   # undated: one report each, never rotated
for d in 2 3 4; do echo stub >"$H/db-backups/stubs/site-2026110$d.tar"; done
# Archives, not rotations: year folders, photos, dated records below an undated dir, and a copy of a home.
for y in 2021 2022 2023 2024 2025; do big "$H/my-backup/taxes/$y/return.pdf" 11M; done
for d in 1 2 3 4 5; do big "$H/my-backup/photos/IMG_2026071${d}_213510.jpg" 11M; big "$H/my-backup/meetings/2026021$d/notes" 11M; done
echo x >"$H/my-backup/.placeholder"; mkdir -p "$H/home-backup/.config"; echo x >"$H/home-backup/.bashrc"
for d in 1 2 3 4 5; do big "$H/home-backup/work/export-2026110$d.zip" 11M; done
# Offloaded: one unchanged since its ledger line, one changed.
big "$H/archive/run1/blob" 11M; big "$H/archive/run2/blob" 11M

# Agent session artifacts in an XDG state dir: old spools and checkpoints go; the database,
# transcripts and recent spool files stay; per-run temp files have their own 7-day horizon.
A="$H/.local/state/agentx/rust"
big "$A/conversations.sqlite" 1M; big "$A/transcript-1.jsonl" 1K
big "$A/tool-output/call_old.txt" 2M; big "$A/tool-output/call_new.txt" 1K
big "$A/host-exec/call_1.txt" 1K; big "$A/checkpoints/20720273-fcac-4e86/turns/t1" 1K
big "$A/model-choices-1.json" 1K; big "$A/model-choices-2.json" 1K

# Age everything 60 days, then make one model recently used.
chmod -R u+w "$H/repo/artifacts"
# Text streams beyond *.log (stream.rs): a time-stamped journal outside any repo or dot-dir is
# compressed; untimed text, an app's own journal, a database name, a fresh one and a kept one
# are not. Sparse middles keep the fixtures cheap; only the 64 KiB ends are sampled.
stream() { mkdir -p "$(dirname "$1")"; for i in $(seq 1 2000); do printf '{"ts":"2026-11-01T10:%02d:00Z","n":%d}\n' $((i % 60)) "$i"; done >"$1"; truncate -s 510M "$1"; for i in $(seq 1 2000); do printf '{"ts":"2026-11-02T10:%02d:00Z","n":%d}\n' $((i % 60)) "$i"; done >>"$1"; }
stream "$H/runs/events.jsonl"
stream "$H/runs/recent.jsonl"
stream "$H/runs/state.db"
stream "$H/.config/app/journal.jsonl"
stream "$H/runs/kept/events.jsonl"; touch "$H/runs/kept/.diskreap-keep"
{ for i in $(seq 1 3000); do echo "plain prose line $i without any clock"; done; } >"$H/runs/untimed.out"; truncate -s 510M "$H/runs/untimed.out"; for i in $(seq 1 3000); do echo "plain prose line $i"; done >>"$H/runs/untimed.out"
find "$H" "$T/tmp" -mindepth 1 -exec touch -h -a -m -d '60 days ago' {} +
chmod -R a-w "$H/repo/artifacts/run1/hub"
touch -a "$H/.cache/huggingface/hub/models--new/w"
touch -d '2 days ago' "$A/tool-output/call_new.txt"; touch -d '10 days ago' "$A/model-choices-1.json"; touch -d '3 days ago' "$A/model-choices-2.json"
touch "$H/active/.git/index"   # someone ran git there just now
touch "$H/useractive/.git/index"
for d in 1 2 3 4 5; do touch -d "$((11 - d)) days ago" "$H/db-backups/host1/unchain-2026110$d-043001.dump"; done
touch -d '10 days ago' "$H/db-backups/stubs/site-20261101.tar"
find "$H/my-backup" "$H/home-backup" -exec touch -d '40 days ago' {} +
touch -d '2 days ago' "$H/runs/recent.jsonl"   # < 7 x the 24 h log horizon
touch -a "$T/tmp/sess/input/blob"
for d in 2 3 4; do touch -d "$((10 - d)) days ago" "$H/db-backups/stubs/site-2026110$d.tar"; done
ledger() { # path bytes mtime
  printf '{"path":"%s","bytes":%s,"mtime":%s,"remote":"oss://bucket/x","verified_at":%s}\n' "$1" "$2" "$3" "$(date +%s)" >>"$T/state/offloaded.jsonl"
}
tree_bytes() { find "$1" -type f -printf '%s\n' | awk '{s+=$1} END {print s+0}'; }
tree_mtime() { find "$1" -printf '%T@\n' | sort -n | tail -1 | cut -d. -f1; }
mkdir -p "$T/state"
ledger "$H/archive/run1" "$(tree_bytes "$H/archive/run1")" "$(tree_mtime "$H/archive/run1")"
ledger "$H/archive/run2" "$(( $(tree_bytes "$H/archive/run2") + 1 ))" "$(tree_mtime "$H/archive/run2")"
echo 'not json' >>"$T/state/offloaded.jsonl"
for w in wt-recent wt-recentdirty keepme-recent wt-recentahead; do   # worked on 3 hours ago: idle for the fast rule, not for the 3d rule
  find "$H/$w" "$H/repo/.git/worktrees/$w" -exec touch -h -a -m -d '3 hours ago' {} +
done

cd /
# Consumers: open files, and a path named only on a command line (node --import=… closes the file).
sleep 600 <"$T/tmp/sess/live/blob" &
sleep 600 <"$T/tmp/claude-1000/proj/sess/live.txt" &
sleep 600 <"$T/tmp/deep/a/b/c/live" &
sleep 600 <"$H/.cache/liveapp/pins/blob" &
bash -c 'sleep 600; :' x "--import=$T/tmp/sess2/mod/x.mjs" &
(cd "$H/liveapp" && exec sleep 600) &   # only its cwd is held   # `; :` stops bash exec-ing sleep (losing argv)
(cd "$H/userrun" && exec sleep 600) &
sleep 0.5
DISKREAP_DEBUG=1 "$B" scan --level low --json >"$T/plan.json" 2>"$T/scan.err"
v() { local p="$1"; [[ "$p" == /* ]] || p="$H/$p"; jq -r --arg p "$p" '.items[] | select(.path==$p) | if .ok then "ok" else "skip: " + .why end' "${PLAN:-$T/plan.json}"; }
fail=0
expect() {
  local got; got="$(v "$1")"
  if [[ "$got" == $2* ]]; then echo "ok    $1 → $got"; else echo "FAIL  $1 → '$got' (want '$2…')"; fail=1; fi
}
expect repo/node_modules ok
expect repo/artifacts/run1/hub/node_modules ok
expect repo/app.log "skip: < 500"
expect runs/events.jsonl ok
expect runs/recent.jsonl "skip: written"
for f in runs/untimed.out runs/state.db .config/app/journal.jsonl runs/kept/events.jsonl; do
  [ -z "$(v "$f")" ] && echo "ok    $f is not a stream candidate" || { echo "FAIL  $f judged: $(v "$f")"; fail=1; }
done
expect wt-merged ok
expect wt-unmerged "skip: has commits not in"
expect wt-stashed "skip: a stash entry"
expect wt-locked "skip: locked"
expect wt-envdiff "skip: holds ignored data"
expect wt-envsame ok
expect wt-detached ok # 60d idle > 30d pin horizon
expect wt-recent "skip: active"   # no worktree_merged_idle_minutes configured: the 3d rule holds
expect svc/venv "skip: project referenced by"
expect hubc/packages/p/node_modules "skip: project referenced by a local dependency of $H/srvapp"
expect libc/packages/p/node_modules "skip: project referenced by a local dependency of $H/liveapp"
expect pinlive/packages/m/node_modules "skip: project linked from $H/useractive, active"
expect pinrun/packages/m/node_modules "skip: project linked from $H/userrun, in use"
expect pinidle/packages/m/node_modules ok
expect wt-linked "skip: linked from $H/useridle"
expect plain/node_modules "skip: no project manifest"
expect .local/share/uv/tools/ytdl "skip: inside an installation root"
expect apps/tool/venv "skip: no project manifest"
expect active/target "skip: active"
expect exported/daemon/target ok
expect .cache/huggingface/hub ok
expect miniconda3/pkgs "skip: 2.0M total, under 256.0M"
expect "$T/tmp/stale-build" ok
expect "$T/tmp/live-session" "skip: holds a socket"
expect "$T/tmp/sess" "skip: in use"
expect "$T/tmp/sess/old-a" ok
expect "$T/tmp/sess/live" "skip: in use"
expect "$T/tmp/sess/input" "skip: active"   # split entries count file atime as use
expect "$T/tmp/sess2/other" ok
expect "$T/tmp/sess2/mod/x.mjs" "skip: in use"
expect "$T/tmp/claude-1000/proj/sess/scratch-old" ok
expect "$T/tmp/deep/a/b/c" "skip: in use"
[ -z "$(v "$T/tmp/deep/a/b/c/old")" ] && echo "ok    temp is not judged below $T/tmp/deep/a/b/c (4 levels)" || { echo "FAIL  temp went deeper than 4 levels"; fail=1; }
cat_of() { jq -r --arg p "$H/$1" '.items[] | select(.path==$p) | .cat + ": " + .why' "${PLAN:-$T/plan.json}"; }
expect_cat() {
  local got; got="$(cat_of "$1")"
  if [[ "$got" == $2* ]]; then echo "ok    $1 → $got"; else echo "FAIL  $1 → '$got' (want '$2…')"; fail=1; fi
}
expect .cache/oldapp ok
expect_cat .cache/liveapp "report: unknown app cache, in use"
expect db-backups/host1/unchain-20261101-043001.dump ok
expect db-backups/host1/unchain-20261102-043001.dump ok
for d in 3 4 5; do expect_cat "db-backups/host1/unchain-2026110$d-043001.dump" "report: one of the newest 3 backups"; done
expect_cat db-backups/stubs/site-20261101.tar "report: backup kept: one of the newest 3 full-size"
expect_cat db-backups/stubs/notes "report: backup without a date stamp"
expect_cat old-backup "report: backup dir with no dated backups"
[ -z "$(v old-backup/cas/d895982f4f09ac4f)" ] && echo "ok    hash-named backup content is not a series" || { echo "FAIL  hash judged"; fail=1; }
expect_cat my-backup "report: backup dir with no dated backups"
expect_cat home-backup "report: a copy of a home directory"
expect archive/run1 ok
expect archive/run2 "skip: changed since it was offloaded"
grep -q "offloaded.jsonl line 3" "$T/scan.err" && echo "ok    malformed ledger line warned" || { echo "FAIL  ledger warning"; fail=1; }
sed -i '$d' "$T/state/offloaded.jsonl"
# Not under pressure: the same items wait.
DISKREAP_DEBUG=1 "$B" scan --level ok --json >"$T/plan-ok.json" 2>/dev/null
PLAN="$T/plan-ok.json"
expect .cache/oldapp "skip: only under disk pressure"
expect .local/state/agentx/rust ok
expect db-backups/host1/unchain-20261101-043001.dump "skip: only under disk pressure"
expect archive/run1 "skip: only under disk pressure"
expect_cat .cache/liveapp "report: unknown app cache, in use"
unset PLAN
DISKREAP_DEBUG=1 "$B" scan --level low --json >"$T/plan.json" 2>/dev/null   # clean acts on the last plan

"$B" clean --apply -c build-output -c worktree -c cache -c log -c tmp -c agent-spool -c backup -c offloaded >/dev/null 2>&1
gone() { if [ -e "$H/$1" ] || { [[ "$1" == /* ]] && [ -e "$1" ]; }; then echo "FAIL  $1 still exists"; fail=1; else echo "ok    $1 removed"; fi; }
kept() { if [ -e "$H/$1" ]; then echo "ok    $1 kept"; else echo "FAIL  $1 was removed"; fail=1; fi; }
gone repo/node_modules
gone exported/daemon/target
gone repo/artifacts/run1/hub/node_modules
gone wt-merged
gone .cache/huggingface/hub/models--old
kept .cache/huggingface/hub/models--new
kept .cache/huggingface/hub/models--acme--Voice-1.7B
kept .cache/modelscope/hub/models/acme/Voice-1___7B
gone .cache/modelscope/hub/models/acme/unused
kept wt-unmerged
kept wt-stashed
kept wt-envdiff/.env
kept svc/venv
kept hubc/packages/p/node_modules; kept libc/packages/p/node_modules
kept pinlive/packages/m/node_modules; kept pinrun/packages/m/node_modules; gone pinidle/packages/m/node_modules; kept wt-linked
kept .local/share/uv/tools/ytdl
kept apps/tool/venv
kept active/target
kept repo/app.log
gone runs/events.jsonl; kept runs/events.jsonl.zst
kept runs/recent.jsonl; kept runs/untimed.out; kept runs/state.db; kept .config/app/journal.jsonl; kept runs/kept/events.jsonl
gone "$T/tmp/stale-build"
gone "$T/tmp/sess/old-a"; gone "$T/tmp/sess2/other"; gone "$T/tmp/claude-1000/proj/sess/scratch-old"
for f in sess/input/blob sess/live/blob sess2/mod/x.mjs claude-1000/proj/sess/live.txt deep/a/b/c/old/blob; do
  [ -e "$T/tmp/$f" ] && echo "ok    $f kept" || { echo "FAIL  $f removed"; fail=1; }
done
gone .cache/oldapp; kept .cache/liveapp
gone db-backups/host1/unchain-20261101-043001.dump; gone db-backups/host1/unchain-20261102-043001.dump
kept db-backups/host1/unchain-20261103-043001.dump; kept db-backups/stubs/site-20261101.tar
for y in 2021 2022; do kept "my-backup/taxes/$y/return.pdf"; done
kept my-backup/photos/IMG_20260711_213510.jpg; kept my-backup/meetings/20260211/notes; kept home-backup/work/export-20261101.zip
gone archive/run1; kept archive/run2
gone .local/state/agentx/rust/tool-output/call_old.txt; gone .local/state/agentx/rust/host-exec/call_1.txt
gone .local/state/agentx/rust/checkpoints/20720273-fcac-4e86; gone .local/state/agentx/rust/model-choices-1.json
kept .local/state/agentx/rust/conversations.sqlite; kept .local/state/agentx/rust/transcript-1.jsonl
kept .local/state/agentx/rust/tool-output/call_new.txt; kept .local/state/agentx/rust/model-choices-2.json
[ -S "$T/tmp/live-session/sock" ] && echo "ok    live-session socket kept" || { echo "FAIL  socket dir removed"; fail=1; }
git -C "$H/repo" rev-parse -q --verify wt-merged >/dev/null && echo "ok    branch wt-merged kept" || { echo "FAIL  branch deleted"; fail=1; }
# Fast rule: worktree_merged_idle_minutes + protect_worktree_branches (config file), scan then dry run then apply.
echo '{"worktree_merged_idle_minutes": 60, "protect_worktree_branches": ["keepme-*"]}' >"$T/fast.json"
DISKREAP_CONFIG="$T/fast.json" "$B" scan --level low --json >"$T/plan2.json"
PLAN="$T/plan2.json"
expect wt-recent ok
expect wt-recentdirty "skip: 1 uncommitted"
expect wt-recentahead "skip: HEAD is not an ancestor"
expect keepme-recent "skip: branch keepme-recent protected"
[ "$(jq -r '[.review[] | select(.path|endswith("wt-recentdirty")) | .kind] | first' "$T/plan2.json")" = dirty ] && echo "ok    review lists the dirty worktree" || { echo "FAIL  review: dirty"; fail=1; }
[ "$(jq -r '[.review[] | select(.path|endswith("wt-recentahead")) | .kind] | first' "$T/plan2.json")" = unmerged ] && echo "ok    review lists the unmerged worktree" || { echo "FAIL  review: unmerged"; fail=1; }
[ "$(jq -r '[.review[] | select(.path|endswith("wt-recent") or endswith("keepme-recent"))] | length' "$T/plan2.json")" = 0 ] && echo "ok    review omits clean merged worktrees" || { echo "FAIL  review: clean listed"; fail=1; }
DISKREAP_CONFIG="$T/fast.json" "$B" clean -c worktree >"$T/dry.txt"
grep -q "would remove-worktree.*wt-recent .*branch wt-recent kept" "$T/dry.txt" && echo "ok    dry run says why" || { echo "FAIL  dry run reason"; cat "$T/dry.txt"; fail=1; }
# To a file, not a pipe: under pipefail, `grep -q` exiting early breaks diskreap's stdout.
DISKREAP_CONFIG="$T/fast.json" "$B" scan --level low >"$T/scan-low.txt"
grep -q "WORKTREES NEEDING A HUMAN" "$T/scan-low.txt" && echo "ok    scan prints the report section" || { echo "FAIL  report section"; fail=1; }
DISKREAP_CONFIG="$T/fast.json" "$B" clean --apply -c worktree >/dev/null
gone wt-recent
kept wt-recentdirty; kept wt-recentahead; kept keepme-recent
git -C "$H/repo" rev-parse -q --verify wt-recent >/dev/null && echo "ok    fast rule keeps the branch" || { echo "FAIL  fast rule deleted branch"; fail=1; }
echo '{"worktree_merged_idle_minutes": 5}' >"$T/bad.json"
rc=0; DISKREAP_CONFIG="$T/bad.json" "$B" scan >/dev/null 2>&1 || rc=$?
[ "$rc" = 2 ] && echo "ok    worktree_merged_idle_minutes below the floor exits 2" || { echo "FAIL  bad minutes rc=$rc"; fail=1; }
# Operator free-space floor. The scratch fs may have more than half free (a floor is capped at half
# the filesystem), so assert on the auto target, which a floor always raises: floor + 25%.
tgt() { "$B" status --json | sed -n 's/.*"target_avail_bytes":\([0-9]*\).*/\1/p'; }
base=$(tgt)
[ "$(DISKREAP_MIN_FREE_GIB=100000000 tgt)" -gt "$base" ] && echo "ok    min_free_gib env raises the auto target" || { echo "FAIL  env floor"; fail=1; }
mkdir -p "$H/.config/diskreap" && echo '{"min_free_gib": 100000000}' >"$H/.config/diskreap/config.json"
[ "$(tgt)" -gt "$base" ] && echo "ok    min_free_gib config file raises the auto target" || { echo "FAIL  config floor"; fail=1; }
rm "$H/.config/diskreap/config.json"
rc=0; DISKREAP_MIN_FREE_GIB=lots "$B" status >/dev/null 2>&1 || rc=$?
[ "$rc" = 2 ] && echo "ok    malformed min_free_gib exits 2" || { echo "FAIL  malformed floor rc=$rc"; fail=1; }
# dedupe (under pressure): identical idle files in ignored app caches of checkouts and in unknown
# ~/.cache/<app> dirs become one copy; differing, fresh, database, held and kept files do not.
for r in dd dd2; do git init -q -b main "$H/$r"; (cd "$H/$r" && echo '.cache/' >.gitignore && git add . && git commit -qm i); done
C="$H/dd/.cache"
big "$C/a/x.bin" 2M
for f in b/x.bin d/fresh.bin e/state.db f/held.bin k/keep.bin; do mkdir -p "$(dirname "$C/$f")"; cp "$C/a/x.bin" "$C/$f"; done
touch "$C/k/.diskreap-keep"
cp "$C/a/x.bin" "$C/c/y.bin" 2>/dev/null || { mkdir -p "$C/c"; cp "$C/a/x.bin" "$C/c/y.bin"; }
printf 'Z' | dd of="$C/c/y.bin" bs=1 seek=1000000 conv=notrunc status=none   # differs only mid-file
mkdir -p "$H/dd2/.cache" "$H/.cache/ddapp"; cp "$C/a/x.bin" "$H/dd2/.cache/z.bin"; cp "$C/a/x.bin" "$H/.cache/ddapp/u.bin"
big "$H/.cache/ddapp/filler" 9M
find "$H/dd" "$H/dd2" "$H/.cache/ddapp" -exec touch -h -m -d '10 days ago' {} +
touch "$C/d/fresh.bin"
sleep 600 <"$C/f/held.bin" &
sleep 0.3
ino() { stat -c %i "$1"; }
DISKREAP_DEBUG=1 "$B" scan --level ok --json >"$T/dd-ok.json" 2>/dev/null
[ "$(jq -r '.items[] | select(.cat=="dedupe") | .why' "$T/dd-ok.json")" = "only under disk pressure (level low/critical)" ] && echo "ok    dedupe waits for pressure" || { echo "FAIL  dedupe at level ok"; fail=1; }
DISKREAP_DEBUG=1 "$B" scan --level low --json >"$T/dd.json" 2>/dev/null
jq -e '.items[] | select(.cat=="dedupe") | .ok and .bytes >= 3*2097152' "$T/dd.json" >/dev/null && echo "ok    dedupe planned (3 copies of one file)" || { echo "FAIL  dedupe plan: $(jq -c '.items[] | select(.cat=="dedupe")' "$T/dd.json")"; fail=1; }
"$B" clean --apply -c dedupe >"$T/dd.out" 2>&1
k=$(ino "$C/a/x.bin")
for f in "$C/b/x.bin" "$H/dd2/.cache/z.bin" "$H/.cache/ddapp/u.bin"; do
  [ "$(ino "$f")" = "$k" ] && cmp -s "$f" "$C/e/state.db" && echo "ok    merged: ${f#$H/}" || { echo "FAIL  not merged: ${f#$H/}"; fail=1; }
done
for f in c/y.bin d/fresh.bin e/state.db f/held.bin k/keep.bin; do
  [ "$(ino "$C/$f")" != "$k" ] && echo "ok    kept separate: $f" || { echo "FAIL  merged: $f"; fail=1; }
done
ls -a "$C/b" | grep -q diskreap-dedupe && { echo "FAIL  temp name left behind"; fail=1; } || echo "ok    no temp names left"
DISKREAP_DEBUG=1 "$B" scan --level low --json >"$T/dd2.json" 2>/dev/null
[ "$(jq -r '[.items[] | select(.cat=="dedupe" and .ok)] | length' "$T/dd2.json")" = 0 ] && echo "ok    nothing left to merge on the next scan" || { echo "FAIL  dedupe not idempotent"; fail=1; }
# growth: a first run saves a snapshot; a second compares and names the directory that grew.
"$B" growth --no-procs >/dev/null
huge "$H/grow/here/big" 300M
o=$("$B" growth --since 0m --no-procs --json)
jq -e --arg p "$H/grow/here" '.grew[0].path == $p and .grew[0].delta >= 300*1048576' <<<"$o" >/dev/null && echo "ok    growth names the grown directory" || { echo "FAIL  growth: $o"; fail=1; }
# Still critical after the safe cleanup: marker + exit 3; cleared once space is fine. An empty PATH
# keeps auto away from this machine's docker; DISKREAP_TEST_AVAIL_BYTES fakes the free space.
M="$T/state/needs-supervision.json"
mkdir -p "$T/nobin"
rc=0; PATH="$T/nobin" DISKREAP_TEST_AVAIL_BYTES=1 "$B" auto --min-level critical >/dev/null 2>&1 || rc=$?
[ "$rc" = 3 ] && echo "ok    still critical: auto exits 3" || { echo "FAIL  critical auto rc=$rc"; fail=1; }
jq -e '.level == "critical" and .avail_bytes == 1 and .total_bytes > 0 and (.host|length) > 0 and .since > 0 and .updated >= .since and (.version|length) > 0' "$M" >/dev/null \
  && echo "ok    marker written" || { echo "FAIL  marker: $(cat "$M" 2>&1)"; fail=1; }
since=$(jq .since "$M"); sleep 1.1
PATH="$T/nobin" DISKREAP_TEST_AVAIL_BYTES=1 "$B" auto --min-level critical >/dev/null 2>&1 || true
[ "$(jq .since "$M")" = "$since" ] && [ "$(jq .updated "$M")" -gt "$since" ] && echo "ok    marker keeps since" || { echo "FAIL  since not kept"; fail=1; }
[ "$(DISKREAP_TEST_AVAIL_BYTES=1 "$B" status --json 2>/dev/null | jq -r .needs_supervision.level)" = critical ] && echo "ok    status --json carries needs_supervision" || { echo "FAIL  status needs_supervision"; fail=1; }
rc=0; PATH="$T/nobin" DISKREAP_TEST_AVAIL_BYTES=$((1 << 62)) "$B" auto --min-level critical >/dev/null 2>&1 || rc=$?
[ "$rc" = 0 ] && [ ! -e "$M" ] && echo "ok    fine again: marker cleared, exit 0" || { echo "FAIL  marker not cleared rc=$rc"; fail=1; }
[ "$("$B" status --json | jq -c .needs_supervision)" = null ] && echo "ok    status --json needs_supervision null" || { echo "FAIL  status not null"; fail=1; }
# Keep-above (0.6): just under the trigger, min(15%, 100 GiB), a big or small disk is low, the
# hourly guard (--min-level low) acts, escalates to a full scan once, and skips the full scan on
# the next run within 6 h. Just above it the disk is ok, while the stop target stays 15%.
tot=$("$B" status --json | jq .total_bytes); thr=$("$B" status --json | jq .low_avail_bytes)
want=$((tot * 15 / 100)); [ "$want" -gt $((100 << 30)) ] && want=$((100 << 30))
lo=$((tot * 30 / 100)); [ "$lo" -gt $((10 << 30)) ] && lo=$((10 << 30)); [ "$want" -lt "$lo" ] && want=$lo  # small-disk floor
[ "$thr" = "$want" ] && echo "ok    trigger is min(15%, 100 GiB)" || { echo "FAIL  trigger $thr != $want"; fail=1; }
[ "$("$B" status --json | jq .target_avail_bytes)" -ge $((tot * 15 / 100)) ] && echo "ok    target is at least 15%, uncapped" || { echo "FAIL  target capped"; fail=1; }
[ "$(DISKREAP_TEST_AVAIL_BYTES=$((thr + (1 << 20))) "$B" status --json 2>/dev/null | jq -r .home_level)" = ok ] && echo "ok    just above the trigger is ok" || { echo "FAIL  above trigger not ok"; fail=1; }
low=$((thr - (1 << 20)))
[ "$(DISKREAP_TEST_AVAIL_BYTES=$low "$B" status --json 2>/dev/null | jq -r .home_level)" = low ] && echo "ok    just below the trigger is low" || { echo "FAIL  below trigger not low"; fail=1; }
rm -f "$T/state/auto-full.stamp"
o1=$(PATH="$T/nobin" DISKREAP_TEST_AVAIL_BYTES=$low "$B" auto --min-level low 2>&1 || true)
grep -q '^full scan:' <<<"$o1" && echo "ok    low: auto acts and escalates to a full scan" || { echo "FAIL  low auto did not act: $o1"; fail=1; }
o2=$(PATH="$T/nobin" DISKREAP_TEST_AVAIL_BYTES=$low "$B" auto --min-level low 2>&1 || true)
grep -q 'full scan skipped' <<<"$o2" && echo "ok    full scan throttled within 6 h" || { echo "FAIL  full scan not throttled: $o2"; fail=1; }
# A RAM-backed temp root (tmpfs) clears entries idle hours (6 h at low); a disk-backed one keeps the level's days.
R="/dev/shm/diskreap-e2e-$$"; D="$(dirname "$B")/e2e-disk-$$"
if [ "$(stat -f -c %T /dev/shm 2>/dev/null)" = tmpfs ] && [ "$(stat -f -c %T "$(dirname "$D")")" != tmpfs ]; then
  big "$R/old/blob" 11M; big "$D/old/blob" 11M; big "$R/hours/blob" 11M; big "$R/fresh/blob" 11M
  touch -h -a -m -d '3 days ago' "$R/old/blob" "$R/old" "$D/old/blob" "$D/old"
  touch -h -a -m -d '8 hours ago' "$R/hours/blob" "$R/hours"
  touch -h -a -m -d '3 hours ago' "$R/fresh/blob" "$R/fresh"
  DISKREAP_TMP_ROOTS="$R:$D" "$B" scan --level low --json >"$T/ram.json" 2>/dev/null
  PLAN="$T/ram.json" expect "$R/old" ok
  PLAN="$T/ram.json" expect "$R/hours" ok
  [ "$(PLAN="$T/ram.json" v "$R/fresh")" != ok ] && echo "ok    $R/fresh kept (3 h < 6 h at low)" || { echo "FAIL  RAM temp entry cleared at 3 hours"; fail=1; }
  [ "$(PLAN="$T/ram.json" v "$D/old")" != ok ] && echo "ok    $D/old kept (disk temp keeps the level horizon)" || { echo "FAIL  disk temp entry cleared at 3 days"; fail=1; }
  rm -rf "$R" "$D"
else
  echo "skip  RAM temp horizon: needs a tmpfs /dev/shm and a disk-backed binary dir"
fi
exit $fail
