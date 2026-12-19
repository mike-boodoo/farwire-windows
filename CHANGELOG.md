# Changelog

## Unreleased

- **Dropout stats in the public relay test.** Once both computers hear each other, the two-computer test now streams for 20 seconds and reports, for each side, how cleanly the live audio arrived: gaps (ran dry), skips (caught up), the virtual audio driver's missed deadlines (the machine stalling, not the network), the jitter buffer, and how long the relay takes to answer. It's in the log and as a table on the workflow run's summary page.
- **No stuck note when playback stops just after a note.** If a received note played in the same audio block that the transport stopped, the release note off went out at the start of the block, before the note, and the note stayed on. Releases now come after anything already sent in that block. The longer relay test found it.
- **Live audio without clicks, at a fixed delay.** Receive's live stream now stays exactly the jitter buffer behind and never drifts further: when a little too much is waiting it plays up to 1% faster, dropping samples evenly, until it's back; when a lot is waiting (a burst after a stall) it jumps to the live edge with a 4 ms crossfade. When the stream runs dry it fades out (continuing the waveform for the fade if the audio ended abruptly) and fades back in when it resumes. Before, each of these was a hard cut, heard as a click. It only looks at how much audio is waiting, so it works the same through a relay or peer-to-peer (`plugin/src/liveplay.rs`).
- **Live audio stays live.** When a received live stream falls behind (a burst after a network stall, or the sender's clock running fast), farwire now drops the late audio and jumps to what's playing now once more than the jitter buffer and half again is waiting (before: three times the jitter buffer). The DAW records the track as it plays, so late audio was being recorded late. The Receive view counts how often it skipped.
- **Relay web addresses work.** A relay can be given as its web address, the way Render shows it: `https://farwire-relay.onrender.com` now means `wss://farwire-relay.onrender.com` (and `http://` means `ws://`). Before, it was rejected with a confusing port error. Pasted into **Join**, a web address now says to put it under Connection settings instead.
- **The installer installs the latest release.** Run from a source checkout, **Install farwire.cmd** now downloads the latest release from GitHub, checks its SHA-256 and installs it, so the plugin has a release version and updates itself. Before, it built the plugin locally as a `-dev` version, which is never offered updates. `-Build` still builds from source.
- **An update prompt.** When a newer release is out, the plugin window shows a highlighted box under its name with the new version, the one you have, and the release notes. **Update now** installs it; **Later** shrinks the box to a one-line reminder until the next version comes out.
- **Input lights in the plugin window.** Next to your name: **in** (audio from the DAW), **out** (audio back to the DAW) and **MIDI in**. Each light's tooltip says what's missing when it's off, including Ableton Live's routing: an effect on an audio track gets no MIDI unless a MIDI track sends it there with **MIDI To**, and a track plays its input only while armed or with Monitor set to In.
- **Version 0.2.** Releases from `main` are now numbered `0.2.<build>`. When the update check can't reach the releases (no network, or GitHub's 404 while the repository is private), the line under the plugin's name shows this build's version instead of the error. Hover over it to see the reason; **Check again** tries again.
- **Versions, releases and updates from the plugin window.** Every push to `main` is now a release, numbered `0.1.<build>` (`.github/version.sh`), published on GitHub with the zips and a `latest.txt`. The plugin window shows its version next to its name, checks for a newer release when it opens and every 6 hours, and offers **Update to v…**. Updating downloads the zip, checks its SHA-256, and replaces the installed `farwire.vst3` and `farwire.clap` (with one administrator prompt for Program Files on Windows); the DAW runs the new version the next time it loads farwire. The version is also what the plugin reports to the DAW.
- **Tested across two computers through the public relay.** A new CI workflow (`public-relay.yml`) has a Linux machine start a session on `wss://farwire-relay.onrender.com` and a Windows machine join it with a code. The guest hears the host's guitar and keyboard live and from the finished takes, and the host hears the guest.
- **Play with people on other computers.** The development environment has a **Who can join** switch. **My network** opens the dev relay to other computers on your network, at this computer's address on port 7448, with no server needed. **Anyone (internet)** moves the session to a **public relay**: its history is copied there, every instance (the Virtual DAW included) follows, and the short code is claimed there. **This computer** brings it back. The public relay is set once per computer (`settings.txt`, or `FARWIRE_PUBLIC_RELAY`). The meeting card now says when only this computer can join a session.
- **TLS relays.** Relay addresses can be `tls://host[:port]` (port 443 by default); their links start with `farwires://`. `farwire-relay --tls 0.0.0.0:443 --cert fullchain.pem --key privkey.pem` serves TLS next to plain TCP, and reloads renewed certificates without restarting. `--self-signed NAME` makes and keeps a certificate, which DAWs trust through `FARWIRE_RELAY_CA`. Also new: `--no-plain`, `--max-per-ip N` (64 by default), and `--check RELAY`.
- **A public relay that works out of the box:** `wss://farwire-relay.onrender.com`, farwire's own relay on Render's free plan, is the built-in public relay, so **Anyone (internet)** needs no setup. Relays can now run behind a web host's HTTPS: `relay --ws 0.0.0.0:$PORT --trust-forwarded`, reached as `wss://host` (links `farwire+wss://`). `render.yaml` and `deploy/render.Dockerfile` deploy it. A sleeping free relay is given up to 90 seconds to wake.
- **Setting up a public relay:** `deploy/setup-relay.sh` builds and runs the relay as a service on a Debian or Ubuntu server, with a Let's Encrypt certificate when given a domain. There's also `deploy/Dockerfile`. See `deploy/README.md`.
- Core: `net::Relay` (one relay serving several listeners), `net::copy_room` (move a session to another relay with its history), `net::RelayAddr`, `Client::ping`, and `tls::trust_relay_certificate`.

- **Hear and see the Virtual DAW's keyboard in your DAW.** Receive MIDI now plays the notes on a **built-in synth** into its own track (on by default; turn it off once farwire's MIDI output drives an instrument). It also lights the keys being played on a keyboard in the plugin window. Before this, a DAW that doesn't route a plugin's MIDI output gave no sign of the notes at all. The Virtual DAW's Keys track starts armed, and in the dev session a Receive or Receive MIDI instance with no channel picks the Virtual DAW's. New parameter: "Built-in synth".
- **Session IDs in the virtual mixer.** Each DAW shows its session's name, ID, invite link, code, relay and people with their producer IDs, plus its own ID. The plugin window lists producer IDs too. Paste the invite link or code from your plugin into **Connect** to put a mixer DAW in that session; **Follow my DAW** hands it back to the dev environment. New routes: `POST /api/daws/:d/join` and `/follow`.
- **The plugin window shows the meeting, and starts a development environment.** The window now opens with the session: name, status, relay, invite link and code with Copy buttons, everyone in it, and its channels. The first instance in a DAW starts a relay on this computer and the virtual mixer on `http://127.0.0.1:7460/`, with a Virtual DAW. An instance with no session joins "Dev session" on that relay, and the Virtual DAW joins your session there, so a fresh project is already in a session with another DAW running the same plugin. The window has a link that opens the mixer. Sessions on other relays are left alone unless you add the Virtual DAW by hand. `FARWIRE_DEV=0` turns it off. The dev server moved into the plugin crate (`plugin/src/devserver/`); `cargo dev` still runs it on its own.
- **Fix: typing in the plugin window on Windows.** Hosts that pass keystrokes to VST3 plugins through `IPlugView::onKeyDown` (Ableton Live, Cubase, FL Studio and others) got "not implemented" from nih-plug, so text boxes never received a key. Those keys now reach the focused text box, Ctrl+C, X and V included; the host keeps them when no text box has focus.
- Fix: a take armed while joining a session could start in the session being left and be lost, or make a channel that never reached the new session. Now it waits until the instance is in the new session, and a take in progress carries over to it.
- `cargo run -p farwire-plugin --features standalone --example standalone` opens the plugin's window without a DAW.
- Fix: adding the MIDI modes had moved **Receive** from the end of the Mode parameter to second place. DAWs save and automate a mode as a value from 0 to 1, so a saved project or automation lane that said Receive would have come back as Receive MIDI. The order is now Send, Send MIDI, Receive MIDI, Receive: Send and Receive keep the values they always had.

- **Remote MIDI: play someone else's instrument.** Two new modes. **Send MIDI** streams the MIDI coming into farwire (your keyboard) into your own shared MIDI channel while Record is armed. You don't need to press play, and it passes through to your own instrument. **Receive MIDI** plays someone's MIDI channel out of farwire's MIDI output to an instrument in your DAW: live while they play, a jitter buffer later and with their exact spacing, then from their finished take on your timeline. Notes, velocity, sustain and controllers, aftertouch, program changes and pitch bend travel. Held notes are released when the player stops, when you change channel or mode, and when your transport stops, jumps or loops. Takes are published as an event list with a signed hash, and everything is sealed with the room key. Sessions with older versions keep working; those versions just don't see MIDI channels. New `core/src/midi.rs`, `Body::CreateMidiChannel`, and the `Frame::Midi` and `Frame::MidiBlob` frames.
- Dev server: an on-screen keyboard per DAW (mouse or computer keyboard, octave and sustain), a built-in **Instrument** on any track, Send MIDI and Receive MIDI inserts, and a piano roll of MIDI takes. Starter DAWs come with a keyboard track and a remote instrument track.
- Fix: arming Record before an instance had finished joining a session crashed its network thread (it tried to make a channel before it was allowed to). Now the take starts as soon as the instance is in.

- **Fix: the plug-in window no longer crashes a host that has no accelerated OpenGL** on macOS (such as a virtual machine). farwire now checks for the OpenGL pixel format its window needs first. When there isn't one, it opens no custom window and the host shows its own parameter panel, as on Linux. Shared with farwire-macos, where pluginval found it on GitHub's macOS runner.
- **Dev server: virtual DAWs.** `cargo dev` opens a window with virtual DAWs, each one producer's computer. Each has its own identity, sample rate and block size, a real-time virtual audio driver, a transport, and a mixer: tracks with sources, farwire insert chains, faders, pan, mute, solo, meters and a master bus you can listen to in the browser. Add any number of DAWs, tracks and farwire instances while it runs. Each instance has a panel with what the plugin window has. The instances run through the new `plugin/src/host.rs`, which the VST3/CLAP plugin now uses too, so they behave as they do in a real DAW. See the README's "Dev server" section.
- CI no longer builds macOS; macOS builds are in [farwire-macos](https://github.com/mike-boodoo/farwire-macos).
- Brought level with farwire-macos: **Install farwire.cmd** now installs a downloaded build without building (it finds `farwire.vst3` and `farwire.clap` next to it and unblocks the downloaded files). The Windows zip now includes the installer. Every zip now includes `farwire-session` as well. The CI banner says "farwire for Windows build N". The README explains that only one of the two repos should hold `FARWIRE_MODULE_SIGNING_KEY`.
- **Modules: code that changes in place.** `feature = module` plays a signed WebAssembly module from the feature server instead of a preloaded effect. A push to `main` builds the reverb as a module (`modules/reverb`), signs it, and publishes it. Every running plugin then crossfades to the new code within a second, without a reinstall. Modules are signed with ed25519 and checked against a key built into the plugin. They are sandboxed (no imports, 64 MiB of memory) and metered (a module that loops or traps is stopped, and the track plays dry). Loading never allocates on the audio thread. New: `feature-server keygen` and `publish`, the `/module` endpoints, `--module-file` and `--module-key`.
- A **Switch the effect** workflow (Actions tab, run by hand) turns the reverb off or on in every connected plugin, and can post a banner message.
- Remote features: a feature server picks which *preloaded* effect runs on the plugin's
  output, and can swap it in or out at any moment. The first preloaded effect is a
  stereo reverb. Point the new "Feature server" box (or `FARWIRE_FEATURE_SERVER`) at
  `farwire-feature-server`, then swap with `farwire-feature-server push`, curl, or by
  editing a watched file. Swaps fade over 50 ms and never allocate on the audio thread;
  if the server goes away, the last feature keeps running.
- Banner messages: the feature server can scroll messages across the top of the plugin
  window, like a news ticker, and change them while the plugin is open
  (`farwire-feature-server say`, `POST /messages`, or `--messages FILE`). A CI/CD step can
  announce deploys there.
- The feature server speaks HTTPS (`--cert`/`--key`, or `--self-signed` for a dev box)
  and requires a write token for every change; it can also require a read token. The
  plugin has a "Feature token" box and accepts `https://` addresses; `push` and `say`
  take `--token` and `--ca`, or `FARWIRE_FEATURE_TOKEN` and `FARWIRE_FEATURE_CA`.
- CI announces each build on `main` (and each release tag) in the plugin's banner, once
  the `FARWIRE_FEATURE_SERVER` variable and `FARWIRE_FEATURE_TOKEN` secret are set.
- CLAP: loading a saved state now tells the host to re-read the parameter values,
  so automation lanes and the host's parameter view no longer go stale after a project
  or preset loads.
- CLAP: corrupt or random saved state is refused instead of crashing the host. Before,
  a bogus length in the state made the plugin try to allocate it and abort.
- Both fixes are in farwire's copy of nih-plug (`vendor/nih_plug`); clap-validator now
  passes every state check.

## 0.1.1

- Typing in the plugin window on Windows: the window now takes keyboard focus when you
  click a text box. Before, many Windows DAWs kept the keystrokes, so you couldn't type
  a relay, name, session name or invite.
- "Paste invite and join" button: copy an invite link or code, click once, and you're in,
  with no typing needed. "Paste" button next to Relay.
- The Join box finds a farwire link inside pasted message text ("join me: farwire://...").
- The host's Copy button for the short code now copies a joinable link
  (`farwire://relay:7447/c/482-913-0571`); before, its text was rejected by the Join box.
- Your name starts as your computer's user name.
- The Relay box shows the relay a joined link set.

## 0.1.0

- First release: shared, owner-attributed channels; meeting-style sessions with invite
  links, short codes and a waiting room; end-to-end encryption; VST3 and CLAP.
