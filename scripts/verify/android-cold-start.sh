#!/usr/bin/env bash
# Cold-start check for the Android host: does every launch leave the splash?
#
# Each run is a first launch (app data cleared) with cold file caches and the
# CPU busy for 6 s — what a phone full of background apps does to a start.
# A run is STUCK when the splash is still up on the last screenshot, whatever
# the log claims. Then the Activity is recreated once (font size change).
#
# EMULATOR ONLY: it clears the app's data. It refuses any other device.
#   scripts/verify/android-cold-start.sh emulator-5580 [runs=4] [busy loops=12]
# Setup: docs/commands.org "Cold start under memory pressure".
set -euo pipefail
SERIAL="${1:?usage: android-cold-start.sh emulator-NNNN [runs] [busy loops]}"
[[ "$SERIAL" == emulator-* ]] || { echo "refusing $SERIAL: this clears app data, emulators only" >&2; exit 1; }
RUNS="${2:-4}"; HOGS="${3:-12}"; P="${TENDRL_APP_ID:-io.github.limina1.tendrl}"
A=("${ADB:-$HOME/Android/Sdk/platform-tools/adb}" -s "$SERIAL")
OUT=$(mktemp -d); stuck=0
"${A[@]}" root >/dev/null; sleep 1; "${A[@]}" wait-for-device
# The splash is a flat page: its screenshot is ~33 KB, the app's 85 KB and up.
shot() { "${A[@]}" exec-out screencap -p > "$OUT/$1.png"; [[ $(stat -c %s "$OUT/$1.png") -lt 60000 ]] && echo splash || echo app; }
log() { "${A[@]}" logcat -d | grep -E ' tendrl  ' | grep -E -o 'splash (loaded|is back).*|navigating.*|web app is up.*|no sign.*|Engine failed.*' | tr '\n' '|' || true; }
for i in $(seq 1 "$RUNS"); do
  "${A[@]}" shell am force-stop $P; "${A[@]}" shell pm clear $P >/dev/null
  sleep 2   # pm clear kills the old task late; launching inside that window loses the launch
  "${A[@]}" logcat -c
  "${A[@]}" shell "sync; echo 3 > /proc/sys/vm/drop_caches; for h in \$(seq 1 $HOGS); do timeout 6 sh -c 'while :; do :; done' & done; am start -n $P/io.github.limina1.tendrl.MainActivity >/dev/null 2>&1; sleep 16" >/dev/null 2>&1
  s=$(shot "run-$i"); pid=$("${A[@]}" shell pidof -s $P || true)
  [[ $s == app && -n $pid ]] || { stuck=$((stuck + 1)); s=STUCK; }
  echo "run $i: $s pid=$pid :: $(log)"
done
"${A[@]}" shell settings put system font_scale 1.3; sleep 8; s=$(shot recreated)
"${A[@]}" shell settings put system font_scale 1.0
[[ $s == app ]] || { stuck=$((stuck + 1)); s=STUCK; }
echo "activity recreated: $s :: $(log)"
echo "stuck: $stuck  (screenshots: $OUT)"; [[ $stuck -eq 0 ]]
