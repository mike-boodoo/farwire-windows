#!/usr/bin/env python3
"""Send MIDI from a real plugin host: does farwire take the keyboard and pass it on?

Carla loads the farwire VST3 on JACK and sets it to Send MIDI. A JACK client here
stands in for a MIDI keyboard and plays a short phrase into it while Record is armed.
Ben, the `session` command-line producer, must receive the notes live.

Carla 2.5 loads only the first plug-in of a VST3 bundle (farwire, the effect), so this
runs the effect in Send MIDI mode; "farwire MIDI", the instrument in the same binary,
shares all of this code. run.sh checks separately that hosts list farwire MIDI as an
instrument with no audio input.

Needs: a running JACK server, the plugin installed at ~/.vst3/farwire.vst3, and the
FARWIRE_RELAY / FARWIRE_NAME / FARWIRE_JOIN environment set.
"""
import os
import sys
import time

import jack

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

BUNDLE = os.path.expanduser("~/.vst3/farwire.vst3")
# A4, C5, E5, A5: one note every quarter second, each held a fifth of a second.
PHRASE = [69, 72, 76, 81]

jc = jack.Client("farwire-keyboard")
keys = jc.midi_outports.register("keys")
rate = jc.samplerate
pending = []  # (frames from now, bytes)
clock = [0]


@jc.set_process_callback
def process(frames):
    keys.clear_buffer()
    due = [e for e in pending if e[0] < clock[0] + frames]
    for e in due:
        keys.write_midi_event(max(0, e[0] - clock[0]), e[1])
        pending.remove(e)
    clock[0] += frames


jc.activate()

host = CarlaHostDLL("/usr/lib/carla/libcarla_standalone2.so", False)
host.set_engine_option(ENGINE_OPTION_PATH_BINARIES, 0, "/usr/lib/carla")
host.set_engine_option(ENGINE_OPTION_PATH_RESOURCES, 0, "/usr/share/carla/resources")
host.set_engine_option(ENGINE_OPTION_PROCESS_MODE, ENGINE_PROCESS_MODE_MULTIPLE_CLIENTS, "")
host.set_engine_option(ENGINE_OPTION_TRANSPORT_MODE, ENGINE_TRANSPORT_MODE_INTERNAL, "")
if not host.engine_init("JACK", "carla-farwire-midi"):
    sys.exit("CARLA: engine failed: " + host.get_last_error())

if not host.add_plugin(BINARY_NATIVE, PLUGIN_VST3, BUNDLE, "MikeKeys", "", 0, None, PLUGIN_OPTIONS_NULL):
    sys.exit("CARLA: could not load farwire: " + host.get_last_error())
info = host.get_plugin_info(0)
print("CARLA: loaded %r (%s), %d audio in, %d audio out, %d MIDI in" % (
    info["name"], info["label"],
    host.get_audio_port_count_info(0)["ins"], host.get_audio_port_count_info(0)["outs"],
    host.get_midi_port_count_info(0)["ins"]))
params = {host.get_parameter_info(0, i)["name"]: i for i in range(host.get_parameter_count(0))}
# Hosts see the mode as 0..1 spread over Send, Send MIDI, Receive MIDI, Receive.
host.set_parameter_value(0, params["Mode"], 1.0 / 3.0)


def idle(seconds):
    end = time.time() + seconds
    while time.time() < end:
        host.engine_idle()
        time.sleep(0.02)


idle(1.0)
midi_in = [p.name for p in jc.get_ports(is_midi=True, is_input=True) if p.name.startswith("MikeKeys:")]
print("CARLA: wiring the keyboard ->", midi_in)
jc.connect(keys, midi_in[0])

idle(4.0)  # connect to the relay and join Ben's session
print("CARLA: arming Record and playing", PHRASE)
host.set_parameter_value(0, params["Record"], 1.0)
idle(1.0)
start = clock[0] + rate // 10
for i, note in enumerate(PHRASE):
    on = start + i * rate // 4
    pending.append((on, bytes([0x90, note, 100])))
    pending.append((on + rate // 5, bytes([0x80, note, 0])))
idle(2.0)
host.set_parameter_value(0, params["Record"], 0.0)
print("CARLA: Record off; the MIDI take ends")
idle(3.0)

host.engine_close()
jc.deactivate()
