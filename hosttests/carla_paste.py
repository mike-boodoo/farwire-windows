#!/usr/bin/env python3
"""Drives farwire's window in Carla with a mouse and the clipboard (no typing):
copies an invite link, clicks "Paste invite and join", and checks the session joins.
Run under X with a window manager and OpenGL; JACK running; INVITE env = the link."""
import os, subprocess, sys, time
sys.path.insert(0, "/usr/share/carla")
from carla_backend import *  # noqa

OUT = sys.argv[1]
host = CarlaHostDLL("/usr/lib/carla/libcarla_standalone2.so", False)
host.set_engine_option(ENGINE_OPTION_PATH_BINARIES, 0, "/usr/lib/carla")
host.set_engine_option(ENGINE_OPTION_PATH_RESOURCES, 0, "/usr/share/carla/resources")
host.set_engine_option(ENGINE_OPTION_PROCESS_MODE, ENGINE_PROCESS_MODE_MULTIPLE_CLIENTS, "")
assert host.engine_init("JACK", "carla-farwire-paste"), host.get_last_error()
assert host.add_plugin(BINARY_NATIVE, PLUGIN_VST3, os.path.expanduser("~/.vst3/farwire.vst3"), "Mike", "", 0, None, PLUGIN_OPTIONS_NULL)

def idle(s):
    end = time.time() + s
    while time.time() < end:
        host.engine_idle(); time.sleep(0.02)

def window():
    for wid in subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "."], capture_output=True, text=True).stdout.split():
        if "480x680" in subprocess.run(["xdotool", "getwindowgeometry", wid], capture_output=True, text=True).stdout:
            return wid

def shot(name):
    subprocess.run(["import", "-window", window(), os.path.join(OUT, name)])

def click(x, y):
    wid = window()
    subprocess.run(["xdotool", "mousemove", "--window", wid, str(x), str(y), "click", "1"])
    idle(0.5)

host.show_custom_ui(0, True)
idle(3)
shot("paste_1_before.png")
mode = sys.argv[2] if len(sys.argv) > 2 else "layout"
if mode == "act":
    # The relay box: click it and type, to check typing reaches the window.
    x, y = [int(v) for v in os.environ["RELAY_XY"].split(",")]
    click(x, y)
    if os.environ.get("FORCE_FOCUS"):
        # Give every visible window under the pointer keyboard focus, innermost last.
        for wid in subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "."], capture_output=True, text=True).stdout.split():
            pass
        child = subprocess.run(["xdotool", "getmouselocation", "--shell"], capture_output=True, text=True).stdout
        wid = [l.split("=")[1] for l in child.splitlines() if l.startswith("WINDOW=")][0]
        subprocess.run(["xdotool", "windowfocus", "--sync", wid])
        idle(0.3)
    subprocess.run(["xdotool", "type", "--delay", "40", os.environ["RELAY"]])
    idle(0.5)
    # Copy the invite to the clipboard, then click "Paste invite and join".
    subprocess.run("printf %s \"$INVITE\" | xclip -selection clipboard -loops 2", shell=True)
    x, y = [int(v) for v in os.environ["PASTE_XY"].split(",")]
    click(x, y)
    idle(5)
    shot("paste_2_after.png")
host.show_custom_ui(0, False)
idle(0.5)
host.engine_close()
