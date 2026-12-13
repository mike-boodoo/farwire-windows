#!/usr/bin/env python3
"""End-to-end test of the built farwire VST3 inside Carla, a real plugin host.

Two instances of the plugin binary load in one Carla engine running on JACK:
  * MikeSend    (Send mode): fed a 440 Hz tone; records a take while the transport plays.
  * MikeReceive (Receive mode): plays Ben's channel live; its output is recorded here.
Ben is the `session` command-line producer, hosting the session and sending a 660 Hz tone.

Needs: a running JACK server, the plugin installed at ~/.vst3/farwire.vst3, and the
FARWIRE_RELAY / FARWIRE_NAME / FARWIRE_JOIN / FARWIRE_RECEIVE environment set.
Writes the received audio to OUT_DIR/carla_received.wav and prints a summary.
"""
import os
import sys
import time
import wave

import jack
import numpy as np

sys.path.insert(0, "/usr/share/carla")
from carla_backend import (  # noqa: E402
    BINARY_NATIVE,
    ENGINE_OPTION_PATH_BINARIES,
    ENGINE_OPTION_PATH_RESOURCES,
    ENGINE_OPTION_PROCESS_MODE,
    ENGINE_OPTION_TRANSPORT_MODE,
    ENGINE_PROCESS_MODE_MULTIPLE_CLIENTS,
    ENGINE_TRANSPORT_MODE_INTERNAL,
    PLUGIN_OPTIONS_NULL,
    PLUGIN_VST3,
    CarlaHostDLL,
)

OUT = sys.argv[1] if len(sys.argv) > 1 else "/tmp/e2e"
BUNDLE = os.path.expanduser("~/.vst3/farwire.vst3")
TONE_HZ = 440.0


def dominant_hz(x, rate):
    x = x - np.mean(x)
    spec = np.abs(np.fft.rfft(x * np.hanning(len(x))))
    return float(np.argmax(spec) * rate / len(x))


# ---- our JACK client: a 440 Hz source and a recorder ---------------------------
jc = jack.Client("farwire-probe")
tone_out = jc.outports.register("tone")
rec_in = jc.inports.register("rec")
rate = jc.samplerate
phase = [0]
recorded = []


@jc.set_process_callback
def process(frames):
    n = np.arange(phase[0], phase[0] + frames)
    tone_out.get_array()[:] = 0.5 * np.sin(2 * np.pi * TONE_HZ * n / rate)
    phase[0] += frames
    recorded.append(rec_in.get_array().copy())


jc.activate()

# ---- Carla with two farwire instances -------------------------------------------
host = CarlaHostDLL("/usr/lib/carla/libcarla_standalone2.so", False)
host.set_engine_option(ENGINE_OPTION_PATH_BINARIES, 0, "/usr/lib/carla")
host.set_engine_option(ENGINE_OPTION_PATH_RESOURCES, 0, "/usr/share/carla/resources")
host.set_engine_option(ENGINE_OPTION_PROCESS_MODE, ENGINE_PROCESS_MODE_MULTIPLE_CLIENTS, "")
host.set_engine_option(ENGINE_OPTION_TRANSPORT_MODE, ENGINE_TRANSPORT_MODE_INTERNAL, "")
if not host.engine_init("JACK", "carla-farwire"):
    sys.exit("CARLA: engine failed: " + host.get_last_error())
print("CARLA: engine running on JACK at", rate, "Hz")

for name in ("MikeSend", "MikeReceive"):
    if not host.add_plugin(BINARY_NATIVE, PLUGIN_VST3, BUNDLE, name, "", 0, None, PLUGIN_OPTIONS_NULL):
        sys.exit("CARLA: could not load farwire as " + name + ": " + host.get_last_error())
print("CARLA: loaded", host.get_current_plugin_count(), "farwire instances from", BUNDLE)


def params(pid):
    return {host.get_parameter_info(pid, i)["name"]: i for i in range(host.get_parameter_count(pid))}


send_p, recv_p = params(0), params(1)
print("CARLA: parameters:", ", ".join(send_p))
host.set_parameter_value(1, recv_p["Mode"], 1.0)  # MikeReceive -> Receive


def idle(seconds):
    end = time.time() + seconds
    while time.time() < end:
        host.engine_idle()
        time.sleep(0.02)


idle(1.0)
ports = [p.name for p in jc.get_ports(is_audio=True)]
send_in = [p for p in ports if p.startswith("MikeSend:input_")]
recv_out = [p for p in ports if p.startswith("MikeReceive:output_1")]
print("CARLA: wiring tone ->", send_in, "and", recv_out, "-> recorder")
for p in send_in:
    jc.connect(tone_out, p)
jc.connect(recv_out[0], rec_in)

# Let both instances connect and join, and Ben's tone start streaming.
idle(4.0)
print("CARLA: arming Record on MikeSend and starting the transport")
recorded.clear()
host.set_parameter_value(0, send_p["Record"], 1.0)
host.transport_play()
idle(4.0)
host.set_parameter_value(0, send_p["Record"], 0.0)
host.transport_pause()
print("CARLA: transport stopped; take ends")
idle(4.0)

host.engine_close()
jc.deactivate()

audio = np.concatenate(recorded) if recorded else np.zeros(1)
with wave.open(os.path.join(OUT, "carla_received.wav"), "wb") as w:
    w.setnchannels(1)
    w.setsampwidth(2)
    w.setframerate(rate)
    w.writeframes((np.clip(audio, -1, 1) * 32767).astype(np.int16).tobytes())
loud = np.abs(audio) > 1e-3
print(
    "CARLA: MikeReceive output: %.2fs with signal out of %.2fs, dominant %.1f Hz, rms %.4f"
    % (loud.sum() / rate, len(audio) / rate, dominant_hz(audio[loud] if loud.any() else audio, rate), float(np.sqrt(np.mean(audio**2))))
)
