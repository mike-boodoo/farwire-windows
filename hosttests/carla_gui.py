#!/usr/bin/env python3
"""Opens farwire's own window inside Carla and screenshots it.

Run under an X display with OpenGL (for example `xvfb-run -s "+extension GLX"`), with
JACK running and the FARWIRE_* environment set as for carla_e2e.py. Loads a Send
instance (records a short take) and a Receive instance (plays FARWIRE_RECEIVE), opens
both windows and saves OUT_DIR/window_send.png and OUT_DIR/window_receive.png.
"""
import os
import subprocess
import sys
import time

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

jc = jack.Client("farwire-gui-probe")
tone_out = jc.outports.register("tone")
phase = [0]


@jc.set_process_callback
def process(frames):
    n = np.arange(phase[0], phase[0] + frames)
    # A plucked-ish tone so the waveform view has shape.
    env = np.exp(-((n % 24000) / 48000.0) * 6)
    tone_out.get_array()[:] = 0.6 * env * np.sin(2 * np.pi * 220 * n / 48000.0)
    phase[0] += frames


jc.activate()

host = CarlaHostDLL("/usr/lib/carla/libcarla_standalone2.so", False)
host.set_engine_option(ENGINE_OPTION_PATH_BINARIES, 0, "/usr/lib/carla")
host.set_engine_option(ENGINE_OPTION_PATH_RESOURCES, 0, "/usr/share/carla/resources")
host.set_engine_option(ENGINE_OPTION_PROCESS_MODE, ENGINE_PROCESS_MODE_MULTIPLE_CLIENTS, "")
host.set_engine_option(ENGINE_OPTION_TRANSPORT_MODE, ENGINE_TRANSPORT_MODE_INTERNAL, "")
if not host.engine_init("JACK", "carla-farwire-gui"):
    sys.exit("CARLA: engine failed: " + host.get_last_error())
for name in ("MikeSend", "MikeReceive"):
    if not host.add_plugin(BINARY_NATIVE, PLUGIN_VST3, BUNDLE, name, "", 0, None, PLUGIN_OPTIONS_NULL):
        sys.exit("CARLA: could not load " + name + ": " + host.get_last_error())


def params(pid):
    return {host.get_parameter_info(pid, i)["name"]: i for i in range(host.get_parameter_count(pid))}


send_p, recv_p = params(0), params(1)
host.set_parameter_value(1, recv_p["Mode"], 1.0)


def idle(seconds):
    end = time.time() + seconds
    while time.time() < end:
        host.engine_idle()
        time.sleep(0.02)


idle(1.0)
for p in [p.name for p in jc.get_ports(is_audio=True) if p.name.startswith("MikeSend:input_")]:
    jc.connect(tone_out, p)
idle(4.0)

# Record a 3-second take so the Send window has something to show.
host.set_parameter_value(0, send_p["Record"], 1.0)
host.transport_play()
idle(3.0)
host.set_parameter_value(0, send_p["Record"], 0.0)
host.transport_pause()
idle(2.0)


def shoot(pid, path):
    host.show_custom_ui(pid, True)
    idle(3.0)
    ids = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "."], capture_output=True, text=True).stdout.split()
    target = None
    for wid in ids:
        geo = subprocess.run(["xdotool", "getwindowgeometry", wid], capture_output=True, text=True).stdout
        if "480x680" in geo:
            target = wid
    cmd = ["import", "-window", target if target else "root", path]
    subprocess.run(cmd, check=False)
    print("CARLA: window for plugin", pid, "->", path, "(window id %s)" % target)
    host.show_custom_ui(pid, False)
    idle(1.0)


shoot(0, os.path.join(OUT, "window_send.png"))
shoot(1, os.path.join(OUT, "window_receive.png"))
host.engine_close()
jc.deactivate()
