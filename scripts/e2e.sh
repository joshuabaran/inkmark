#!/usr/bin/env bash
# Local end-to-end checks for the real Wayland window.
#
# They open a small floating window. On Hyprland its app id is inkmark-e2e:
# it floats, starts unfocused, and focus is given back to whatever was
# active. idle, shutdown, and big do not send keys. clipboard sends Ctrl+V,
# Ctrl+A, and Ctrl+C and briefly takes focus. soak does real work about once
# a minute: temp files, a private theme folder, and a paste.
#
#   scripts/e2e.sh idle [seconds]       stay open this long (default 300)
#   scripts/e2e.sh shutdown [seconds]   close itself after this long (default 20)
#   scripts/e2e.sh clipboard [seconds]  copy, paste, and close normally (default 4)
#   scripts/e2e.sh big [seconds]        idle on the 5 MB file (default 180)
#   scripts/e2e.sh soak [seconds]       work every E2E_ACT_EVERY seconds (default 1800, every 90)
#
# Soak never touches the desktop theme. The process gets its own
# XDG_STATE_HOME, and the theme folder under that tree is replaced the way
# `omarchy theme set` replaces `current/theme`. A paste or copy (in soak or
# clipboard) focuses inkmark-e2e for a moment and then returns focus. Text
# already on the clipboard is saved to a temp file and copied back afterwards
# (in clipboard mode, after inkmark exits so inkmark owns the selection during
# shutdown). Temp files stay inside the script's temp dir.
#
# A failure leaves target/e2e-$mode.log (and the full Wayland debug log when
# it is small enough to keep). All modes end with a normal close
# (INKMARK_E2E_QUIT_AFTER) and assert exit 0 plus `event_loop returned ok`.
set -euo pipefail
cd "$(dirname "$0")/.."

mode=${1:-idle}
case "$mode" in
  idle) seconds=${2:-300} ;;
  shutdown) seconds=${2:-20} ;;
  clipboard) seconds=${2:-4} ;;
  big) seconds=${2:-180} ;;
  soak) seconds=${2:-1800} ;;
  *)
    echo "usage: scripts/e2e.sh idle [seconds] | shutdown [seconds] | clipboard [seconds] | big [seconds] | soak [seconds]" >&2
    exit 2
    ;;
esac

tag=$mode
if [ "$mode" = soak ]; then
  tag="soak-$seconds"
fi

cargo build --release -p inkmark
bin=$PWD/target/release/inkmark
tmp=$(mktemp -d)
log=$tmp/session.log
wayland_log=$tmp/wayland.log
pid=""
focus_before=""
work=""
state=""
soak_n=0
act_every=${E2E_ACT_EVERY:-90}
case "$act_every" in
  ''|*[!0-9]*) echo "E2E_ACT_EVERY must be a positive number of seconds" >&2; exit 2 ;;
esac
if [ "$act_every" -lt 1 ]; then
  echo "E2E_ACT_EVERY must be a positive number of seconds" >&2
  exit 2
fi
next_act=$act_every
theme_i=0
palettes=()
clipboard_dirty=0
clipboard_had_text=0
clipboard_file=$tmp/clipboard.saved
paste_used_clipboard=0

hypr_rule_on() {
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl repl 'if inkmark_e2e_rule then inkmark_e2e_rule:set_enabled(false) end
inkmark_e2e_rule = hl.window_rule({
  name = "inkmark-e2e",
  match = { class = "^inkmark-e2e$" },
  float = true,
  no_initial_focus = true,
  focus_on_activate = false,
  size = {480, 320},
  move = {"monitor_w-window_w-16", "monitor_h-window_h-16"},
})' >/dev/null 2>&1 || true
}

hypr_rule_off() {
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl repl 'if inkmark_e2e_rule then inkmark_e2e_rule:set_enabled(false) end' >/dev/null 2>&1 || true
}

window_here() {
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl clients -j 2>/dev/null | python3 -c '
import json, sys
cs = json.load(sys.stdin)
ok = any(
    (c.get("class") or "") == "inkmark-e2e" or (c.get("initialClass") or "") == "inkmark-e2e"
    for c in cs
)
sys.exit(0 if ok else 1)
'
}

restore_focus() {
  [ -n "$focus_before" ] || return 0
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl repl "hl.dispatch(hl.dsp.focus({ window = \"address:${focus_before}\" }))" >/dev/null 2>&1 || true
}

repl() {
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl repl "$1" >/dev/null 2>&1 || echo "hyprctl repl failed: $1"
}

window_addr() {
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl clients -j 2>/dev/null | python3 -c '
import json, sys
cs = json.load(sys.stdin)
for c in cs:
    klass = c.get("class") or ""
    initial = c.get("initialClass") or ""
    if klass == "inkmark-e2e" or initial == "inkmark-e2e":
        addr = c.get("address") or ""
        if addr.startswith("address:"):
            addr = addr[len("address:"):]
        print(addr)
        break
'
}

active_addr() {
  command -v hyprctl >/dev/null 2>&1 || return 0
  hyprctl activewindow -j 2>/dev/null | python3 -c '
import json, sys
try:
    addr = json.load(sys.stdin).get("address") or ""
except Exception:
    addr = ""
if addr.startswith("address:"):
    addr = addr[len("address:"):]
print(addr)
' || true
}

# Save any plain-text clipboard content to a temp file so trailing newlines
# and raw bytes survive round-trip. Returns 0 on success, 1 if clipboard tools
# are missing, 2 if the clipboard is larger than 1 MB, 3 if it holds non-text.
save_clipboard() {
  command -v wl-paste >/dev/null 2>&1 || return 1
  command -v wl-copy >/dev/null 2>&1 || return 1
  if [ "$clipboard_dirty" = 1 ]; then
    return 0
  fi
  local types bytes
  types=$(wl-paste -l 2>/dev/null || true)
  clipboard_had_text=0
  rm -f "$clipboard_file"
  if printf '%s\n' "$types" | grep -qx 'text/plain'; then
    wl-paste --no-newline --type text/plain > "$clipboard_file" 2>/dev/null || true
    bytes=$(wc -c < "$clipboard_file")
    if [ "$bytes" -gt 1000000 ]; then
      rm -f "$clipboard_file"
      return 2
    fi
    clipboard_had_text=1
  elif [ -n "$types" ]; then
    return 3
  fi
  return 0
}

# Put back whatever text was on the clipboard before a paste or copy. A
# picture or other non-text offer is never overwritten, so there is nothing
# to restore.
restore_clipboard() {
  [ "$clipboard_dirty" = 1 ] || return 0
  if [ "$clipboard_had_text" = 1 ] && [ -f "$clipboard_file" ]; then
    wl-copy --type text/plain < "$clipboard_file"
  else
    wl-copy --clear
  fi
  clipboard_dirty=0
}

send_chord() {
  local addr=$1 mods=$2 key=$3 hold=${4:-0.03}
  repl "hl.dispatch(hl.dsp.send_key_state({ mods = \"${mods}\", key = \"${key}\", state = \"down\", window = \"address:${addr}\" }))"
  sleep "$hold"
  repl "hl.dispatch(hl.dsp.send_key_state({ mods = \"${mods}\", key = \"${key}\", state = \"up\", window = \"address:${addr}\" }))"
}

paste_or_type() {
  local text=$1
  local restore_now=${2:-1}
  local addr back rc
  paste_used_clipboard=0
  command -v hyprctl >/dev/null 2>&1 || return 0
  command -v wl-copy >/dev/null 2>&1 || return 0
  addr=$(window_addr)
  [ -n "$addr" ] || { echo "paste skipped: no inkmark-e2e window"; return 0; }
  back=$(active_addr)
  set +e
  save_clipboard
  rc=$?
  set -e
  if [ "$rc" -eq 2 ]; then
    echo "clipboard left alone (large); typing instead"
    type_chars "$text" "$addr" "$back"
    return 0
  elif [ "$rc" -eq 3 ]; then
    echo "clipboard left alone (not text); typing instead"
    type_chars "$text" "$addr" "$back"
    return 0
  elif [ "$rc" -ne 0 ]; then
    return 0
  fi
  printf '%s' "$text" | wl-copy --type text/plain || {
    echo "wl-copy failed"
    return 0
  }
  clipboard_dirty=1
  paste_used_clipboard=1
  # The seat only offers the clipboard to the focused window.
  repl "hl.dispatch(hl.dsp.focus({ window = \"address:${addr}\" }))"
  sleep 0.05
  send_chord "$addr" CTRL V 0.05
  # Stay focused while the data transfer finishes, then go back.
  sleep 0.25
  if [ -n "$back" ] && [ "$back" != "$addr" ]; then
    repl "hl.dispatch(hl.dsp.focus({ window = \"address:${back}\" }))"
  fi
  if [ "$restore_now" = 1 ]; then
    restore_clipboard
  fi
}

# Select all and copy, then wait until wl-paste returns a clipboard containing
# $expected (proving both paste and copy landed). Leaves clipboard_dirty=1 so
# inkmark still owns the selection through shutdown; wait_shutdown and cleanup
# restore the user's clipboard after the process exits.
copy_all() {
  local expected=$1
  local addr back rc attempt got
  command -v hyprctl >/dev/null 2>&1 || { echo "copy skipped: hyprctl missing"; return 1; }
  addr=$(window_addr)
  [ -n "$addr" ] || { echo "copy skipped: no inkmark-e2e window"; return 1; }
  back=$(active_addr)
  set +e
  save_clipboard
  rc=$?
  set -e
  if [ "$rc" -eq 1 ]; then
    echo "copy skipped: wl-paste or wl-copy missing"
    return 1
  elif [ "$rc" -eq 2 ]; then
    echo "copy skipped: large clipboard preserved"
    return 1
  elif [ "$rc" -eq 3 ]; then
    echo "copy skipped: non-text clipboard preserved"
    return 1
  fi
  clipboard_dirty=1
  # Clear before Ctrl+C so polling below can only match what inkmark copied.
  wl-copy --clear || true
  repl "hl.dispatch(hl.dsp.focus({ window = \"address:${addr}\" }))"
  sleep 0.05
  send_chord "$addr" CTRL A 0.03
  sleep 0.05
  send_chord "$addr" CTRL C 0.03
  got=""
  for ((attempt = 0; attempt < 20; attempt++)); do
    sleep 0.1
    got=$(wl-paste --no-newline --type text/plain 2>/dev/null || true)
    case "$got" in
      *"# e2e clipboard"*"$expected"*|*"$expected"*"# e2e clipboard"*)
        if [ -n "$back" ] && [ "$back" != "$addr" ]; then
          repl "hl.dispatch(hl.dsp.focus({ window = \"address:${back}\" }))"
        fi
        return 0
        ;;
    esac
  done
  if [ -n "$back" ] && [ "$back" != "$addr" ]; then
    repl "hl.dispatch(hl.dsp.focus({ window = \"address:${back}\" }))"
  fi
  echo "copy timed out waiting for '$expected' on clipboard"
  return 1
}

type_chars() {
  local text=$1 addr=$2 back=$3
  local i ch
  repl "hl.dispatch(hl.dsp.focus({ window = \"address:${addr}\" }))"
  sleep 0.05
  for ((i = 0; i < ${#text}; i++)); do
    ch=${text:i:1}
    case "$ch" in
      [a-z0-9]) ;;
      *) continue ;;
    esac
    repl "hl.dispatch(hl.dsp.send_key_state({ key = \"${ch}\", state = \"down\", window = \"address:${addr}\" }))"
    repl "hl.dispatch(hl.dsp.send_key_state({ key = \"${ch}\", state = \"up\", window = \"address:${addr}\" }))"
  done
  if [ -n "$back" ] && [ "$back" != "$addr" ]; then
    repl "hl.dispatch(hl.dsp.focus({ window = \"address:${back}\" }))"
  fi
}

soak_setup() {
  work=$tmp/work
  state=$tmp/state
  mkdir -p "$work" "$state/omarchy/current/theme"
  printf '# soak\n\n' > "$work/note.md"
  note=$work/note.md
  local dark="" light="" palette
  for palette in /usr/share/omarchy/themes/*/colors.toml; do
    [ -f "$palette" ] || continue
    if [ -z "$dark" ] && grep -q 'mode = "dark"' "$palette"; then
      dark=$palette
    elif [ -z "$light" ] && grep -q 'mode = "light"' "$palette"; then
      light=$palette
    fi
    [ -n "$dark" ] && [ -n "$light" ] && break
  done
  if [ -z "$dark" ] || [ -z "$light" ]; then
    dark=$tmp/dark.toml
    light=$tmp/light.toml
    printf 'mode = "dark"\nbackground = "#101010"\nforeground = "#e8e8e8"\n' > "$dark"
    printf 'mode = "light"\nbackground = "#f7f7f5"\nforeground = "#1c1c1c"\n' > "$light"
  fi
  palettes=("$dark" "$light")
  cp "${palettes[0]}" "$state/omarchy/current/theme/colors.toml"
  theme_i=0
}

soak_act() {
  case "$work" in
    "$tmp"/*) ;;
    *) echo "refusing to touch $work"; return 0 ;;
  esac
  local theme_dir=$state/omarchy/current/theme
  case "$theme_dir" in
    "$tmp"/state/omarchy/current/theme) ;;
    *) echo "refusing theme path $theme_dir"; return 0 ;;
  esac
  # A failed file or paste step should not end the run. The run ends if
  # the window dies.
  set +e
  soak_n=$((soak_n + 1))
  local dir=$work/folder-$soak_n
  mkdir -p "$dir"
  printf '# note %s\n\nTemp file for the soak.\n' "$soak_n" > "$dir/child.md"
  mv "$dir/child.md" "$dir/renamed.md"
  if [ "$soak_n" -gt 1 ]; then
    rm -rf "$work/folder-$((soak_n - 1))"
  fi
  theme_i=$(( (theme_i + 1) % ${#palettes[@]} ))
  rm -rf "$theme_dir"
  mkdir -p "$theme_dir"
  cp "${palettes[$theme_i]}" "$theme_dir/colors.toml"
  paste_or_type "soak${soak_n}"
  local theme_name title=""
  theme_name=$(basename "$(dirname "${palettes[$theme_i]}")")
  if command -v hyprctl >/dev/null 2>&1; then
    title=$(hyprctl clients -j 2>/dev/null | python3 -c '
import json, sys
cs = json.load(sys.stdin)
for c in cs:
    klass = c.get("class") or ""
    initial = c.get("initialClass") or ""
    if klass == "inkmark-e2e" or initial == "inkmark-e2e":
        print(c.get("title") or "")
        break
' || true)
  fi
  echo "action $soak_n create/rename/delete + theme + paste at t=$((SECONDS - start_s))s ($theme_name) title=${title}"
  set -e
  return 0
}

cleanup() {
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  restore_clipboard || true
  hypr_rule_off
  rm -rf "$tmp"
}
trap cleanup EXIT

note=$tmp/note.md
if [ "$mode" = big ]; then
  big=${E2E_BIG:-$HOME/Projects/inkmark/tolstoy.md}
  if [ ! -f "$big" ]; then
    echo "no 5 MB file at $big" >&2
    exit 2
  fi
  note=$big
elif [ "$mode" = soak ]; then
  soak_setup
else
  printf '# e2e %s\n\nidle\n' "$mode" > "$note"
fi

quit_after=$seconds
if [ "$mode" != shutdown ]; then
  quit_after=$((seconds + 2))
fi
launch_env=(
  INKMARK_E2E=1
  INKMARK_LOG="$log"
  INKMARK_HEARTBEAT_SECS=5
  INKMARK_E2E_QUIT_AFTER="$quit_after"
  RUST_BACKTRACE=1
  WAYLAND_DEBUG=1
)
if [ "$mode" = soak ]; then
  launch_env+=(XDG_STATE_HOME="$state")
fi

if command -v hyprctl >/dev/null 2>&1; then
  focus_before=$(hyprctl activewindow -j 2>/dev/null | python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("address") or "")
except Exception:
    print("")
' || true)
fi
hypr_rule_on

echo "e2e $mode for ${seconds}s"
echo "log $log"

env "${launch_env[@]}" "$bin" "$note" >"$wayland_log" 2>&1 &
pid=$!

keep_summary() {
  mkdir -p "$PWD/target"
  local kept=$PWD/target/e2e-$tag.log
  {
    echo "# e2e $mode"
    grep -E '^[0-9]{4}-' "$log" || true
    echo "# wayland lines matching error, protocol, closed, or fatal"
    if [ -f "$wayland_log" ]; then
      grep -Ei 'error|protocol|closed|fatal' "$wayland_log" | grep -v '^[0-9]\{4\}-' | tail -40 || true
    fi
  } > "$kept"
  echo "kept $kept"
}

fail() {
  local code=$1
  local dead=$2
  echo "FAILED $mode pid=$dead exit=$code"
  echo "log $log"
  if [ -f "$log" ]; then
    echo "--- session lines ---"
    grep -E '^[0-9]{4}-' "$log" | tail -40 || true
    echo "--- wayland errors ---"
    if [ -f "$wayland_log" ]; then
      grep -Ei 'error|protocol|closed|fatal' "$wayland_log" | grep -v '^[0-9]\{4\}-' | tail -20 || true
    fi
  fi
  coredumpctl info "$dead" --no-pager 2>&1 | head -30 || true
  keep_summary
  # Leave pid set so the trap SIGKILLs a process that is still up.
  if [ -f "$log" ]; then
    cp "$log" "$PWD/target/e2e-$tag-full.log" 2>/dev/null || true
    echo "kept $PWD/target/e2e-$tag-full.log"
  fi
  if [ -f "$wayland_log" ]; then
    local bytes
    bytes=$(wc -c < "$wayland_log" || echo 0)
    if [ "$bytes" -lt 20000000 ]; then
      cp "$wayland_log" "$PWD/target/e2e-$tag-wayland.log" 2>/dev/null || true
      echo "kept $PWD/target/e2e-$tag-wayland.log"
    fi
  fi
  exit 1
}

wait_shutdown() {
  local label=$1
  local limit=${2:-30}
  local end_s=$((SECONDS + limit))
  while [ "$SECONDS" -lt "$end_s" ]; do
    if [ "$restored" -eq 0 ] && window_here; then
      restore_focus
      restored=1
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
      set +e
      wait "$pid"
      code=$?
      set -e
      if [ "$code" -ne 0 ]; then
        fail "$code" "$pid"
      fi
      pid=""
      # The process has exited; safe to restore the clipboard now without
      # racing a late copy frame.
      restore_clipboard || true
      # `event_loop returned ok` is logged before main() returns; the upstream
      # Wayland clipboard crash would happen later during TLS teardown in
      # exit(), so the exit code above is the real check.
      if ! grep -q 'event_loop returned ok' "$log"; then
        echo "$label exited 0 without an event_loop line"
        fail 0 0
      fi
      keep_summary
      echo "$label ok"
      if [ "$mode" != shutdown ]; then
        grep -E '^[0-9]{4}-' "$log" | tail -5 || true
      fi
      exit 0
    fi
    sleep 1
  done
  echo "$label did not exit"
  fail 124 "$pid"
}

restored=0
if [ "$mode" = shutdown ]; then
  wait_shutdown "shutdown" "$((seconds + 30))"
fi

seen=0
clipboard_exercised=0
start_s=$SECONDS
deadline=$((start_s + seconds))
next_act=$((start_s + act_every))
appear_limit=$((seconds - 1))
if [ "$appear_limit" -gt 20 ]; then
  appear_limit=20
elif [ "$appear_limit" -lt 1 ]; then
  appear_limit=1
fi

while [ "$SECONDS" -lt "$deadline" ]; do
  if ! kill -0 "$pid" 2>/dev/null; then
    # If the app already initiated its scheduled e2e_quit, let wait_shutdown
    # verify the exit code and log instead of treating it as a mid-run crash.
    if [ -f "$log" ] && grep -q 'e2e_quit' "$log"; then
      break
    fi
    set +e
    wait "$pid"
    code=$?
    set -e
    fail "$code" "$pid"
  fi
  if window_here; then
    seen=1
    if [ "$restored" -eq 0 ]; then
      restore_focus
      restored=1
    fi
  elif [ "$seen" -eq 1 ]; then
    if [ -f "$log" ] && grep -q 'e2e_quit' "$log"; then
      break
    fi
    echo "window disappeared while pid $pid was still running"
    fail 0 "$pid"
  elif [ $((SECONDS - start_s)) -ge "$appear_limit" ]; then
    echo "window never appeared"
    fail 0 "$pid"
  fi
  if [ "$mode" = clipboard ] && [ "$seen" -eq 1 ] && [ "$clipboard_exercised" -eq 0 ]; then
    paste_or_type "clipboard-repro" 0
    if [ "$paste_used_clipboard" -ne 1 ]; then
      echo "clipboard mode could not paste via clipboard"
      fail 0 "$pid"
    fi
    if ! copy_all "clipboard-repro"; then
      fail 0 "$pid"
    fi
    clipboard_exercised=1
  fi
  if [ "$mode" = soak ] && [ "$seen" -eq 1 ] && [ "$SECONDS" -ge "$next_act" ]; then
    soak_act || echo "action failed at t=$((SECONDS - start_s))s"
    next_act=$((SECONDS + act_every))
  fi
  sleep 1
done

if [ "$seen" -eq 0 ]; then
  echo "window never appeared"
  fail 0 "$pid"
fi
if [ "$mode" = clipboard ] && [ "$clipboard_exercised" -ne 1 ]; then
  echo "clipboard mode did not exercise paste and copy"
  fail 0 "$pid"
fi

if [ "$mode" = soak ]; then
  wait_shutdown "soak (${seconds}s, ${soak_n} actions)"
elif [ "$mode" = clipboard ]; then
  wait_shutdown "clipboard (${seconds}s)"
else
  wait_shutdown "$mode (${seconds}s)"
fi
