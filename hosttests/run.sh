#!/usr/bin/env bash
# Tests the built plugin the way DAWs load it, on Linux (Ubuntu 24.04 packages).
#
#   hosttests/run.sh            # after: cargo xtask bundle farwire-plugin --release
#
# 1. pluginval (strictness 10) on farwire.vst3: loading, processing, state, editor, fuzzing.
# 2. Ardour's own VST3 scanner: does a real DAW recognise and instantiate both plug-ins,
#    farwire as an effect and farwire MIDI as an instrument with no audio input?
# 3. Carla, two instances of the plugin binary, through a relay to a command-line producer:
#    one sends a recorded take, the other plays the remote producer live.
# 4. Carla with a JACK MIDI keyboard: Send MIDI passes the notes to the producer live.
# 5. Carla again on a virtual display: opens both plugin windows and screenshots them.
#
# Installs what it needs with apt (jackd2, carla, ardour, xvfb, openbox, mesa) and pip (JACK-Client, numpy).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-/tmp/farwire-hosttests}"
BUNDLED="$ROOT/target/bundled"
RELAY_ADDR=127.0.0.1:7447
rm -rf "$OUT" && mkdir -p "$OUT"

sudo_if() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }
need() { command -v "$1" >/dev/null 2>&1; }
if ! need jackd || ! need carla-single || ! need ardour8-lua || ! need xvfb-run || ! need openbox || ! need glxinfo || ! need xdotool || ! need import; then
  sudo_if env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq jackd2 carla ardour xvfb openbox libgl1-mesa-dri mesa-utils xdotool imagemagick unzip curl
fi
python3 -c "import jack, numpy" 2>/dev/null || pip install --break-system-packages -q JACK-Client numpy

[ -d "$BUNDLED/farwire.vst3" ] || { echo "build first: cargo xtask bundle farwire-plugin --release"; exit 1; }
(cd "$ROOT" && cargo build --release -q -p farwire --bin relay --bin session)
mkdir -p ~/.vst3 && rm -rf ~/.vst3/farwire.vst3 && cp -r "$BUNDLED/farwire.vst3" ~/.vst3/

XVFB=(xvfb-run -a -s "-screen 0 1280x1024x24 +extension GLX")

echo "== 1. pluginval, strictness 10 =="
if [ ! -x "$OUT/pluginval" ]; then
  curl -sSL -o "$OUT/pv.zip" https://github.com/Tracktion/pluginval/releases/latest/download/pluginval_Linux.zip
  unzip -o -q "$OUT/pv.zip" -d "$OUT"
fi
"${XVFB[@]}" "$OUT/pluginval" --strictness-level 10 --validate "$BUNDLED/farwire.vst3" --timeout-ms 600000 > "$OUT/pluginval.log" 2>&1 \
  && echo "pass (log: $OUT/pluginval.log)" || { echo "FAIL (log: $OUT/pluginval.log)"; exit 1; }

echo "== 2. Ardour's VST3 scanner =="
LD_LIBRARY_PATH=/usr/lib/ardour8 /usr/lib/ardour8/ardour-vst3-scanner -f ~/.vst3/farwire.vst3 > "$OUT/ardour-scan.log" 2>&1 || true
{ grep -q "Found Plugin: farwire$" "$OUT/ardour-scan.log" && grep -q "Found Plugin: farwire MIDI$" "$OUT/ardour-scan.log"; } \
  || { echo "FAIL: Ardour didn't find both plug-ins (log: $OUT/ardour-scan.log)"; exit 1; }
CACHE=$(sed -n 's/.*Saved VST3 plugin cache to //p' "$OUT/ardour-scan.log")
grep -q 'name="farwire MIDI" [^>]*category="Instrument[^>]*n_inputs="0"' "$CACHE" \
  || { echo "FAIL: Ardour doesn't list farwire MIDI as an instrument without audio input:"; cat "$CACHE"; exit 1; }
echo "pass: Ardour found and instantiated farwire (effect) and farwire MIDI (instrument)"

pgrep -x jackd >/dev/null || { jackd -d dummy -r 48000 -p 256 > "$OUT/jackd.log" 2>&1 & sleep 2; }
start_session() { # $1 = out dir, rest = extra args
  local dir=$1; shift
  mkdir -p "$dir"
  "$ROOT/target/release/session" "$RELAY_ADDR" Ben "$dir" 120 "$@" > "$dir/session.log" 2>&1 &
  for _ in $(seq 1 100); do [ -s "$dir/invite.txt" ] && return; sleep 0.1; done
  echo "session did not start"; exit 1
}
"$ROOT/target/release/relay" "$RELAY_ADDR" > "$OUT/relay.log" 2>&1 &
RELAY_PID=$!
trap 'kill $RELAY_PID 2>/dev/null || true' EXIT
sleep 0.5

echo "== 3. Carla: two plugin instances, both directions =="
start_session "$OUT/e2e" --send-tone 660 8
FARWIRE_RELAY=$RELAY_ADDR FARWIRE_NAME=Mike FARWIRE_JOIN="$(cat "$OUT/e2e/invite.txt")" FARWIRE_RECEIVE="Ben: tone" \
  python3 "$ROOT/hosttests/carla_e2e.py" "$OUT/e2e" 2>&1 | grep "CARLA" | tee "$OUT/e2e/carla.log"
sleep 3
grep "take:" "$OUT/e2e/session.log" || { echo "FAIL: Ben never received Mike's take"; exit 1; }
grep -q "dominant 66[0-9]" "$OUT/e2e/carla.log" || { echo "FAIL: Carla didn't play Ben's tone"; exit 1; }
echo "pass"

echo "== 4. Carla: a MIDI keyboard into Send MIDI =="
start_session "$OUT/midi"
FARWIRE_RELAY=$RELAY_ADDR FARWIRE_NAME=Mike FARWIRE_JOIN="$(cat "$OUT/midi/invite.txt")" \
  python3 "$ROOT/hosttests/carla_midi.py" 2>&1 | grep "CARLA" | tee "$OUT/midi/carla.log"
sleep 3
cat "$OUT/midi/session.log"
grep -q "notes received, last 69" "$OUT/midi/session.log" || { echo "FAIL: Ben never heard Mike's first note live"; exit 1; }
grep -q "midi take: .* 4 notes" "$OUT/midi/session.log" || { echo "FAIL: Ben didn't get Mike's four-note MIDI take"; exit 1; }
echo "pass"

echo "== 5. Plugin windows inside Carla =="
start_session "$OUT/gui" --send-tone 330 40
cat > "$OUT/gui/run.sh" <<EOF
#!/bin/bash
openbox > /dev/null 2>&1 &
sleep 1
python3 "$ROOT/hosttests/carla_gui.py" "$OUT/gui"
EOF
chmod +x "$OUT/gui/run.sh"
FARWIRE_RELAY=$RELAY_ADDR FARWIRE_NAME=Mike FARWIRE_JOIN="$(cat "$OUT/gui/invite.txt")" FARWIRE_RECEIVE="Ben: tone" \
  "${XVFB[@]}" "$OUT/gui/run.sh" 2>&1 | grep "CARLA"
ls "$OUT/gui/"*.png
echo "all host tests passed; outputs in $OUT"
