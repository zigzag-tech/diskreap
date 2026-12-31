#!/usr/bin/env bash
# install.sh — build diskreap, schedule `diskreap auto` hourly, link the agent skill.
#
#   ./install.sh                 # binary + hourly guard (auto --min-level low: acts below
#                                # min(15%, 100 GiB) free, restores 15%) + skill links
#   ./install.sh --claude-hook   # also add a Claude Code SessionStart hook that
#                                # warns agents when the disk is low
#   ./install.sh --no-timer      # binary + skill only
#   ./install.sh --serve         # also run `diskreap serve` (Benchday Disk Cleanup plugin)
#   ./install.sh --prebuilt BIN  # install BIN (built elsewhere for this OS/arch) instead of
#                                # `cargo install`: for hosts that must not carry a Rust toolchain
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
timer=1
hook=0
serve=0
prebuilt=""
while [ $# -gt 0 ]; do
  case "$1" in
    --no-timer) timer=0 ;;
    --claude-hook) hook=1 ;;
    --serve) serve=1 ;;
    --prebuilt) [ $# -ge 2 ] || { echo "--prebuilt needs a binary path" >&2; exit 2; }; prebuilt="$2"; shift ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

if [ -n "$prebuilt" ]; then
  # Same destination as `cargo install`, so the timer/hook paths do not depend on how it got here.
  "$prebuilt" --version >/dev/null || { echo "--prebuilt $prebuilt does not run on this host" >&2; exit 1; }
  mkdir -p "$HOME/.cargo/bin"
  install -m 755 "$prebuilt" "$HOME/.cargo/bin/diskreap.new" && mv -f "$HOME/.cargo/bin/diskreap.new" "$HOME/.cargo/bin/diskreap"
  bin="$HOME/.cargo/bin/diskreap"
else
  cargo install --quiet --locked --path "$here" --force
  bin="$(command -v diskreap || echo "$HOME/.cargo/bin/diskreap")"
fi
echo "installed $bin"

# macOS ties a privacy approval (Full Disk Access) to the signature. An unsigned build has a new
# one every time, so each update would lose the approval; a Developer ID keeps it.
if [ "$(uname -s)" = Darwin ]; then
  id="${DISKREAP_SIGN_IDENTITY:-$(security find-identity -v -p codesigning | awk '/Developer ID Application/ {print $2; exit}')}"
  if [ -z "$id" ]; then
    echo "note: no Developer ID here; Full Disk Access must be granted again after every update"
  elif [ "$id" != - ]; then
    # Sign a copy and swap it in: an interrupted codesign leaves a file launchd refuses to
    # start (OS_REASON_CODESIGNING, 2026-12-30), and the scheduled job would die unseen.
    cp "$bin" "$bin.signing"
    sign=(codesign --force --timestamp=none --identifier io.github.diskreap --sign "$id" "$bin.signing")
    # Over SSH the keychain only answers in the logged-in user's session.
    [ -z "${SSH_CONNECTION:-}" ] || sign=(sudo -n launchctl asuser "$(id -u)" sudo -n -u "$(id -un)" "${sign[@]}")
    # A keychain prompt nobody sees would wait forever.
    "${sign[@]}" & pid=$!
    for _ in $(seq 60); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
    kill "$pid" 2>/dev/null || true
    wait "$pid" && codesign --verify --strict "$bin.signing" ||
      { rm -f "$bin.signing" "$bin.signing.cstemp"; echo "signing $bin failed; it is installed unsigned. A keychain prompt may be waiting on this Mac's screen (DISKREAP_SIGN_IDENTITY=- skips signing)" >&2; exit 1; }
    mv -f "$bin.signing" "$bin"
    echo "signed $bin"
  fi
fi

# Agent skill: link into every agent skill dir that exists.
for d in "$HOME/.claude/skills" "$HOME/.codex/skills" "$HOME/.agents/skills"; do
  [ -d "$d" ] || continue
  [ -e "$d/disk-cleanup" ] && continue # already provided (e.g. by a synced dotfiles repo)
  ln -sfn "$here/skills/disk-cleanup" "$d/disk-cleanup"
  echo "linked $d/disk-cleanup"
done

if [ "$timer" = 1 ]; then
  case "$(uname -s)" in
    Linux)
      ud="$HOME/.config/systemd/user"
      mkdir -p "$ud"
      sed "s#@BIN@#$bin#" "$here/deploy/diskreap.service" > "$ud/diskreap.service"
      cp "$here/deploy/diskreap.timer" "$ud/diskreap.timer"
      systemctl --user daemon-reload
      systemctl --user enable --now diskreap.timer
      if [ "$(loginctl show-user "$USER" -p Linger --value 2>/dev/null)" != "yes" ]; then
        echo "note: user timers stop at logout; run 'sudo loginctl enable-linger $USER' to keep them running"
      fi
      ;;
    Darwin)
      plist="$HOME/Library/LaunchAgents/io.github.diskreap.auto.plist"
      mkdir -p "$HOME/Library/LaunchAgents" "$HOME/.local/state/diskreap"
      sed -e "s#@BIN@#$bin#" -e "s#@HOME@#$HOME#g" "$here/deploy/io.github.diskreap.auto.plist" > "$plist"
      # gui/<uid> exists only with a login session; over SSH fall back to user/<uid>.
      loaded=0
      for dom in "gui/$(id -u)" "user/$(id -u)"; do
        launchctl bootout "$dom" "$plist" 2>/dev/null || true
        if launchctl bootstrap "$dom" "$plist" 2>/dev/null; then loaded=1; echo "launchd: loaded in $dom"; break; fi
      done
      if [ "$loaded" = 0 ]; then
        # Over SSH with no GUI session the launchd domains refuse (125 / 5): use cron.
        rm -f "$plist"
        line="17 * * * * PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin $bin auto --min-level low >> $HOME/.local/state/diskreap/auto.log 2>&1"
        { crontab -l 2>/dev/null | grep -v 'diskreap auto'; echo "$line"; } | crontab -
        echo "launchd unavailable (no GUI session) — scheduled via crontab instead"
      fi
      ;;
  esac
  echo "scheduled: diskreap auto, hourly"
fi

# A serve installed earlier keeps running the replaced binary until restarted,
# and a re-run without --serve (a fleet update) would leave it on old code:
# reinstall and restart it whenever it is already set up here.
if [ "$serve" = 0 ] && { [ -f "$HOME/.config/systemd/user/diskreap-serve.service" ] ||
  [ -f "$HOME/Library/LaunchAgents/io.github.diskreap.serve.plist" ] ||
  crontab -l 2>/dev/null | grep -q 'diskreap serve'; }; then
  echo "diskreap serve is installed here: restarting it on the new binary"
  serve=1
fi

if [ "$serve" = 1 ]; then
  mkdir -p "$HOME/.local/state/diskreap"
  case "$(uname -s)" in
    Linux)
      ud="$HOME/.config/systemd/user"
      mkdir -p "$ud"
      sed "s#@BIN@#$bin#" "$here/deploy/diskreap-serve.service" > "$ud/diskreap-serve.service"
      systemctl --user daemon-reload
      systemctl --user enable diskreap-serve.service
      systemctl --user restart diskreap-serve.service
      ;;
    Darwin)
      plist="$HOME/Library/LaunchAgents/io.github.diskreap.serve.plist"
      mkdir -p "$HOME/Library/LaunchAgents"
      sed -e "s#@BIN@#$bin#" -e "s#@HOME@#$HOME#g" "$here/deploy/io.github.diskreap.serve.plist" > "$plist"
      loaded=0
      for dom in "gui/$(id -u)" "user/$(id -u)"; do
        launchctl bootout "$dom" "$plist" 2>/dev/null || true
        if launchctl bootstrap "$dom" "$plist" 2>/dev/null; then loaded=1; echo "launchd: serve loaded in $dom"; break; fi
      done
      if [ "$loaded" = 0 ]; then
        # No GUI session over SSH: a cron watchdog starts it when it is not running.
        rm -f "$plist"
        pkill -f "$bin serve" 2>/dev/null || true
        line="*/5 * * * * pgrep -f '$bin serve' >/dev/null || nohup $bin serve >> $HOME/.local/state/diskreap/serve.log 2>&1 &"
        { crontab -l 2>/dev/null | grep -v 'diskreap serve'; echo "$line"; } | crontab -
        nohup "$bin" serve >> "$HOME/.local/state/diskreap/serve.log" 2>&1 &
        echo "launchd unavailable (no GUI session) — serve kept alive by a crontab watchdog"
      fi
      ;;
  esac
  echo "serving: diskreap serve (Benchday Disk Cleanup plugin)"
fi

if [ "$hook" = 1 ]; then
  settings="$HOME/.claude/settings.json"
  command -v jq >/dev/null || { echo "jq is required for --claude-hook" >&2; exit 1; }
  # A host without Claude Code yet has no ~/.claude; create it so the hook is
  # already in place when Claude Code is installed (zz-leaky, 2026-11-21).
  mkdir -p "$(dirname "$settings")"
  [ -f "$settings" ] || echo '{}' > "$settings"
  # Literal $HOME (the hook runs in a shell): one settings.json can serve
  # machines whose homes differ (/home/x vs /Users/x). Never fail a session.
  hbin="$bin"
  case "$bin" in "$HOME"/*) hbin="\$HOME/${bin#"$HOME"/}" ;; esac
  cmd="\"$hbin\" status --hook 2>/dev/null || true"
  tmp="$(mktemp)"
  # Replace any earlier diskreap hook (older path/format), then add ours once.
  jq --arg c "$cmd" '
    .hooks.SessionStart = (
      [(.hooks.SessionStart // [])[]
        | .hooks = [.hooks[]? | select((.command // "") | contains("diskreap status --hook") | not)]
        | select(.hooks | length > 0)]
      + [{"hooks":[{"type":"command","command":$c,"timeout":5}]}])' \
    "$settings" > "$tmp" && cat "$tmp" > "$settings" && rm -f "$tmp"
  echo "Claude Code SessionStart hook: $cmd"
fi
