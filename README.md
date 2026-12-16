# farwire

Shared DAW channels at a distance. One producer records on a channel they own,
and the others see it appear and hear it live in their own DAW. They can put
effects on it without touching the original. Every take and effect is signed
by the person who made it.

Channels can carry MIDI too. Play a keyboard into farwire in your DAW, and an
instrument in someone else's DAW plays it, live while you play and from the take
afterwards (see [Remote MIDI](#remote-midi-play-someone-elses-instrument)).

This repo builds a VST3 and CLAP plugin for Windows and Linux, plus the relay
server it connects through. DAWs on different computers meet at a relay they can all
reach: one on your network, or a small server (see
[Playing with other computers](#playing-with-other-computers)). macOS builds live in
[farwire-macos](https://github.com/mike-boodoo/farwire-macos), which runs the same
session code, so Mac, Windows and Linux producers can share a session.

## Layout

| Path | What it is |
|---|---|
| `core/` | Session CRDT, audio codec and effects, peer replica, TCP relay and client. No plugin dependencies. |
| `core/src/room.rs` | Rooms: ids, invite links, short codes, encryption. |
| `core/src/bin/relay.rs` | The relay server, including the short-code directory, TLS (`--tls`, `--cert`/`--key` or `--self-signed`) and `--check`. |
| `core/src/ws.rs` | Relay connections over WebSocket, for relays behind a web host's HTTPS (`wss://`). |
| `core/src/public.rs` | Public sessions and profiles: signed listings, the relay's directory, and its web pages (`/browse`). |
| `plugin/src/public.rs` | The plugin's side: browsing, keeping your profile and a public session listed. |
| `render.yaml` | farwire's public relay as a free Render web service (`deploy/render.Dockerfile`). |
| `core/src/tls.rs` | TLS for relay connections, split so one thread reads while another writes; which certificates to trust. |
| `deploy/` | Setting up a public relay: `setup-relay.sh` for a Debian or Ubuntu server, and a Dockerfile. |
| `core/src/feature.rs`, `core/src/bin/feature-server.rs` | The feature server, which picks the plugin's preloaded effect, and its client. |
| `core/src/reverb.rs` | The preloaded reverb. |
| `core/src/module.rs` | Signed WebAssembly modules: the bundle format, signature checks, and the sandboxed, metered host. |
| `modules/reverb/` | The reverb as a WebAssembly module (it compiles `core/src/reverb.rs` to wasm). |
| `plugin/src/module_key.rs` | The public key the plugin trusts to sign modules. |
| `plugin/src/feature.rs` | The plugin's side: polls the feature server, fades the chosen effect in and out on the audio thread. |
| `core/src/bin/demo.rs` | Two simulated producers over a local relay, writing WAV files. |
| `plugin/` | The VST3/CLAP plugin (nih-plug + egui). |
| `plugin/src/rt.rs` | Audio-thread code: no allocation, no locks. |
| `plugin/src/host.rs` | What a host does with farwire: starts an instance's threads and runs its blocks. The plugin and the dev server's virtual DAWs share it. |
| `plugin/src/engine.rs` | Network thread: relay connection, recording, live feed, rendering finished takes. |
| `plugin/src/editor.rs` | The plugin window. |
| `plugin/src/shared.rs` | State shared between threads, and the config saved with your project. |
| `xtask/` | Bundler that turns the library into `.vst3` and `.clap` bundles. |
| `devhost/` | `cargo dev`: the dev server on its own. The server itself is `plugin/src/devserver/`, which the plugin also runs inside the DAW (`plugin/src/devenv.rs`). |
| `core/src/bin/session.rs` | A command-line producer: hosts a session, saves takes as WAV, can send a test tone. |
| `hosttests/` | Tests of the built binaries in pluginval, Ardour and Carla. |
| `install-windows.ps1` | Builds (if needed) and installs the plugin; `-UserOnly`, `-Uninstall`. |
| `Install farwire.cmd`, `Uninstall farwire.cmd` | Double-click wrappers for Explorer. |
| `vendor/nih_plug_egui/` | nih-plug's egui editor crate (ISC licence) with the sRGB framebuffer made optional. |
| `vendor/nih_plug/` | nih-plug itself (ISC licence) with two fixes to CLAP state loading; see its `FARWIRE_PATCHES.md`. |
| `.github/workflows/build.yml` | CI: tests, builds and packages for Windows and Linux; builds, signs and publishes the reverb module. |
| `.github/workflows/feature.yml` | "Switch the effect": turns the reverb off or on in every connected plugin, run by hand. |

## Building

On Windows, double-click **Install farwire.cmd** (or run `install-windows.ps1`). It
installs Microsoft's C++ Build Tools and Rust if they're missing, builds, and installs.
See [INSTALL.md](INSTALL.md).

By hand, install Rust (https://rustup.rs), then from the repo root:

| OS | Command | Output |
|---|---|---|
| Windows | `cargo xtask bundle farwire-plugin --release` | `target/bundled/farwire.vst3`, `farwire.clap` |
| Linux | install `libx11-xcb-dev libxcursor-dev libgl1-mesa-dev libxcb-icccm4-dev libxcb-dri2-0-dev libxkbcommon-dev`, then `cargo xtask bundle farwire-plugin --release` | same |

The relay is `cargo build --release -p farwire --bin relay`. For macOS, use
[farwire-macos](https://github.com/mike-boodoo/farwire-macos).

Or push this repo to GitHub: the workflow builds Windows and Linux and
uploads a zip for each. Each zip holds the plugin, `farwire-relay`,
`farwire-session` and `farwire-feature-server`; the Windows zip also holds the
installer, which installs the plugin without building.

Installation and first-session steps are in [INSTALL.md](INSTALL.md).

## Versions and updates

**Every push to `main` is a release.** CI numbers it `<major>.<minor>.<build>`:
`<major>.<minor>` comes from `plugin/Cargo.toml` (0.1 today), and `<build>` is the build
workflow's run number, which only grows (0.1.57, then 0.1.58, …). `.github/version.sh` works
it out, the build passes it to the plugin as `FARWIRE_VERSION`, and the `release` job
publishes a GitHub release `v0.1.57` with the zips and a `latest.txt`:

    version 0.1.57
    notes <the merged pull request's title>
    windows-x86_64 <SHA-256 of the zip> https://github.com/…/v0.1.57/farwire-windows-x86_64.zip
    linux-x86_64 <SHA-256> https://github.com/…/v0.1.57/farwire-linux-x86_64.zip

To start 0.2.x, change the version in `plugin/Cargo.toml` to `0.2.0`. A pushed tag `vX.Y.Z`
is released as X.Y.Z. Pull requests and local builds are `0.1.1-dev` and aren't released.

**The plugin window shows its version** next to its name, and checks
`releases/latest/download/latest.txt` when it opens and every 6 hours. When there's a newer
release it says so, with what changed and an **Update to v…** button. Updating downloads
this platform's zip, checks its SHA-256 against `latest.txt`, and puts the new
`farwire.vst3` and `farwire.clap` where this copy was loaded from, and in the other format's
folder next to it if farwire is there too. The DAW keeps running the copy it has loaded;
the new version runs the next time the DAW loads farwire (restart the DAW, or remove and
re-add the plugin). Files in use are moved aside (`…old-farwire-<time>`) rather than
overwritten, and cleared the next time farwire starts; if anything fails, what was
replaced is put back. In Program Files, Windows asks for administrator permission once.
Dev builds show their version but aren't offered updates. `FARWIRE_UPDATE_URL` points the
check at another `latest.txt` (empty turns it off). Code: `plugin/src/update.rs`,
`core/src/update.rs`.

## Remote MIDI: play someone else's instrument

farwire has two MIDI modes next to the audio ones. The download holds two plug-ins:
**farwire**, an audio effect, and **farwire MIDI**, the same plug-in presented to the
DAW as an instrument, which starts in Send MIDI. Use farwire MIDI for MIDI. Many DAWs
(Ableton Live, FL Studio and others) give an audio effect no MIDI at all, so a keyboard
never reaches farwire there; an instrument on a MIDI track always gets it.

- **Send MIDI**: put **farwire MIDI** on a MIDI or instrument track that your keyboard
  plays, and arm that track in the DAW so the keyboard reaches it. The panel shows
  **MIDI from your DAW: N notes** as they arrive; if it stays at "No MIDI from your DAW
  yet" while you play, the DAW isn't passing your keyboard to farwire. Arm **Record**, and what you play goes into your own shared MIDI channel. Everyone in
  the session gets it live, and the take is kept when you disarm. The DAW doesn't need
  to be playing: arming is enough to play live, and the take lands at the song position
  where you armed. Your MIDI also passes through, so your own instrument keeps playing.
- **Receive MIDI**: put farwire on a track in front of an instrument, or wherever your
  DAW lets you route a plugin's MIDI output to one, and pick someone's MIDI channel.
  While they play, their notes come out of farwire's MIDI output after the jitter
  buffer, so your instrument plays live. Once they stop, their take plays from your
  timeline in time with your transport, like a MIDI clip. **MIDI thru** passes your
  own keyboard through as well.

Notes, velocity, sustain and other controllers, aftertouch, program changes and pitch
bend all travel. System messages (clock, SysEx) don't. Nothing is left hanging:
farwire sends note offs for anything it is still sounding when the player stops, when
you switch channels or modes, and when your transport stops, jumps or loops. A take
that ends with a key down gets a note off at its end.

The MIDI is sealed with the room key like the audio. Finished takes are published with
a hash the owner signs, so a forged note can't slip into someone's take. Live timing
keeps the player's spacing exactly. After each pause of a second or more, the delay is
reset to the jitter buffer, so it doesn't creep when two computers' clocks differ
slightly.

A plugin's MIDI output goes wherever your DAW sends it. Reaper and Bitwig can route it
to an instrument; not every DAW routes MIDI out of an effect plugin, so check yours.
Remote MIDI is tested through the plugin's own code, in the dev server's virtual
DAWs, and in Carla, where a JACK MIDI keyboard plays into Send MIDI and another
producer receives the notes live (`hosttests/carla_midi.py`). Nobody has played it in
a commercial DAW yet.

## The plugin window and its development environment

The plugin window starts with the **meeting**: the session's name and status, the
relay, the invite link and short code (each with a Copy button), everyone in the
session, and every channel in it, live ones in red. Below that is the
**development environment**, then your mode, channel and effects. Relay, name and
feature server settings sit under "Connection settings".

The first farwire instance a DAW loads starts a development environment inside the
DAW, shared by every instance in it:

- a relay on this computer, `127.0.0.1:7447` (or a free port), which keeps its
  sessions on disk so a saved project finds its session again;
- the **virtual mixer** on `http://127.0.0.1:7460/` (or the next free port): the
  dev server's mixer, with one **Virtual DAW**. That's a second producer whose DAW
  has farwire on four tracks: a tone it sends, a keyboard it sends, a track that
  plays you, and an instrument your MIDI plays.

A fresh instance (no relay or session saved in the project, and no `FARWIRE_JOIN`)
goes into "Dev session" on the local relay.
The first one starts it, and the others join. The Virtual DAW joins whatever session
your instances are in on the local relay. So with nothing else running, you're in a
session with another DAW that has the same plugin. Send from your DAW and its mixer
plays you; arm its tone or play its keyboard and you hear it in yours. Click the link
in the window to open the mixer.

**Playing the Virtual DAW's keyboard into your DAW.** Its Keys track is armed from the
start, so the mixer's keyboard (mouse, or A W S E D F… on your computer keyboard) plays
live into the session. Put farwire on a track in your DAW in **Receive MIDI**. In the
dev session it picks the Virtual DAW's keyboard by itself. The keys light up on a
keyboard in the plugin window, and farwire's **built-in synth** plays them on that
track, so you hear them even in a DAW that doesn't pass a plugin's MIDI output to an
instrument. Turn the synth off once farwire's MIDI output drives an instrument of your own.

**Identifiers in the mixer.** Each DAW in the mixer has a session bar with the
session's name and ID (`#c747ae0a`, the same ID the plugin shows next to the session
name), the invite link and code, the relay, everyone in the session with their
producer IDs, and the DAW's own ID. The plugin lists the same producer IDs under
People. To reconnect a DAW in the mixer to your plugin's session, copy the invite link
or code from the plugin window, paste it into **Connect**, and every farwire instance in
that DAW joins it. A DAW connected by hand stays in that session; **Follow my DAW**
lets the Virtual DAW go back to following your plugin.

A session on another relay is a real meeting, and the Virtual DAW stays out of it
unless you click **Add the virtual DAW to this session**. A project that already names a
relay or a session keeps it, even when that relay is on `127.0.0.1:7447`. `FARWIRE_DEV=0` in the DAW's environment turns the development
environment off.

**Typing in the window.** Many Windows DAWs (Ableton Live, Cubase, FL Studio) keep
keystrokes and pass them to a VST3 plugin through `IPlugView::onKeyDown`. nih-plug
refused them, so nothing could be typed. Now those keys go to whichever text box has
focus (`vendor/nih_plug_egui/src/keys.rs`), Ctrl+C, X and V included. When no text box
has focus, the host keeps them, so the space bar still starts the transport. CLAP has
no such call; there the window takes focus when a text box is clicked.

To see the window without a DAW:

    cargo run --release -p farwire-plugin --features standalone --example standalone -- --backend dummy

(on Linux this needs the ALSA and JACK development packages).

## Playing with other computers

DAWs meet at a **relay**: a small server that passes each session's encrypted traffic
between them and keeps its history for people who join later. Every invite link and
code carries the relay's address, so whoever has the link needs to be able to reach that
relay. The dev environment's relay listens on `127.0.0.1`, which only this computer can
reach, so out of the box only DAWs on this computer can join. The window says so, and the
development environment has a switch, **Who can join**:

- **This computer**: as before.
- **My network**: other computers on the same network (home, studio) connect to this
  computer directly, at its network address on port 7448 (`192.168.1.20:7448`). No server
  is needed. Invite links and codes carry that address from then on. Windows or macOS may
  ask whether to let your DAW accept connections; allow it on private networks.
- **Anyone (internet)**: the session moves to the **public relay**. Its history (session
  changes, finished takes, who's in it) is copied there first, then every instance in it,
  the Virtual DAW included, reconnects there and the short code is claimed there. Anyone
  with the new invite link or code can join, from anywhere. Choosing **This computer**
  again brings it back, with whatever happened meanwhile.

The public relay is farwire's own, **`wss://farwire-relay.onrender.com`**, unless you set
another for the whole computer (under Development environment, or in Connection settings,
saved in `settings.txt` next to your identity key). `FARWIRE_PUBLIC_RELAY` in the DAW's
environment overrides it (empty: no public relay), and a build can name another default
with `FARWIRE_PUBLIC_RELAY` at build time.

farwire's relay runs on Render's free plan (`render.yaml`, `deploy/render.Dockerfile`), so:
it sleeps after 15 minutes with nobody connected and takes up to a minute to wake (the
plugin waits); and a restart forgets what it kept, so a session nobody is connected to
can be lost when it sleeps. Instances still connected resend what they made. For sessions
that must last, give the service a paid plan with a disk mounted at `/data`, or run your
own relay (below). "Start a session" with no relay set uses the dev environment's relay (as the
switch says) or else the public relay.

**Relay addresses.** `host:7447` is a plain relay. `tls://host` is a relay with TLS on port
443 (`tls://host:8443` for another port); its invite links start with `farwires://`.
`wss://host` is a relay behind a web host's HTTPS, reached through a WebSocket (`relay --ws`);
its links start with `farwire+wss://`. Room
traffic is end-to-end encrypted with the room key either way. TLS also hides which
sessions you use, and gets through networks that only let web traffic out. A relay with a
self-signed certificate is trusted by pointing `FARWIRE_RELAY_CA` at a copy of it.

**Running a public relay.** On a Debian or Ubuntu server (a small VPS is plenty):

    curl -fsSLO https://raw.githubusercontent.com/mike-boodoo/farwire-windows/main/deploy/setup-relay.sh
    sudo bash setup-relay.sh --domain relay.example.com --email you@example.com

It builds the relay, runs it as a service, gets a Let's Encrypt certificate (renewals are
picked up without a restart), and prints the address to put in the plugin
(`tls://relay.example.com`). Without `--domain` you get a plain relay on port 7447. See
[deploy/README.md](deploy/README.md), which also covers Docker.

Live audio still goes through the relay. Direct connections between DAWs for lower
latency are the next step; the relay stays as the meeting point and history.

## Public sessions and profiles

A host can make a session **public**: tick **Public** in the Meeting card. Everyone in
the session then sees that it's public. The host's farwire lists it on the session's
relay, keeps the listing up to date as channels and takes come in, and takes it off when
**Public** is unticked. Anyone can then find it and **listen**: play every channel and
take in their own DAW, in Receive or Receive MIDI. They can't join, record, add effects
or change anything, and they don't appear in the session.

People make themselves known with a **profile**: under **Your public profile**, a name,
a few lines about yourself, and **Show me in the browser**. It's per computer, the same
in every project, and published on the public relay.

**Browsing.** **Browse public sessions** in the plugin window searches the public relay:
people, busiest first (most public sessions, then most collaborators), and sessions,
newest first, each with **Listen**. The same list is a web page on any relay reached over
the web: **https://farwire-relay.onrender.com/browse** for farwire's own, with a page for
each session (who's in it, its channels and takes, and its listen link) and each person
(their profile, who they've made sessions with, and their public sessions). The same is
JSON at `/api/browse?q=…`, `/api/sessions/<id>` and `/api/people/<id>`. A listen link
(`farwire+wss://host/view/<room>#<key>`) pasted into the Join box opens the session to
listen to.

**What's public, and what isn't.** A listing holds the session's name, who's in it (the
names they use in the session), its channels, and the room key. The key reads the
session but isn't an invite: it can't join or sign anything, and the session ignores
changes from anyone who isn't a member. The host signs the listing and includes the
session's first op, whose hash is the room id, so only a session's host can list it and
nobody can list someone else's. Profiles are signed with their owner's identity key.
Making a session private again takes it off the list, but anyone who already opened it
keeps the key and can still play what was in it, and what's added later; start a new
session for anything that must stay private. Members who aren't the host don't choose:
the badge tells them, and they can leave.

**Relay operators** can hide sessions and people from their relay's directory: `relay
--block ID` (a room id or a person's id, in hex), `blocked.txt` in the data directory
(reread every minute), or `FARWIRE_RELAY_BLOCK`. Limits: 200 public sessions per host,
20,000 per relay, 50,000 profiles; names up to 80 characters, profiles up to 400.

The directory lives with the relay, so on farwire's free Render relay it has the same
weakness as sessions: a restart forgets it. Hosts' DAWs list their public sessions again
every 10 minutes while open, and profiles are published again every 30 minutes, but a
session whose host is gone, and its takes, are lost. Give the relay a disk (below) to
keep past sessions browsable.

## Dev server: virtual DAWs

    cargo dev

starts a relay and a dev server, and opens a window (an app window in Edge or Chrome
when there is one, otherwise a browser tab) with two **virtual DAWs** already in one
session. Each virtual DAW stands in for one producer's computer running farwire in a
real DAW:

- its own identity: every farwire instance in it signs as the same person, as on a real machine;
- a virtual audio driver that renders blocks in real time at its own sample rate and
  block size (pick them per DAW, e.g. 48 kHz / 256 next to 44.1 kHz / 128);
- a transport (play, stop, rewind, go to, BPM);
- a mixer: tracks with a source (silence, tone, noise, click, or a WAV file on the
  timeline), a chain of farwire instances, fader, pan, mute, solo and meters, into a
  master bus you can **Listen** to in the browser.

farwire runs in them through `plugin/src/host.rs`, the same code the VST3/CLAP plugin
runs in a real DAW: the same network thread, audio-thread code and feature poller, at
the DAW's rate and block size. Click an instance to open its panel. It has what the
plugin window has: mode, record, monitor, jitter buffer, relay and name, starting or
joining a session (link or code), letting people in, picking the channel to play,
effects, takes and the feature server.

Add as many DAWs, tracks and instances as you like while it runs. **Everyone into one
session** puts every instance in the first DAW's session. Typical loop: arm **Record**
on Ana's Send instance and press **Play** in her DAW; Ben's Receive track plays it live.
Stop, and once the take arrives, play Ben's transport over the same spot to hear it
from his timeline.

MIDI works the same way. Each DAW has an on-screen keyboard that plays into a track
you choose (click the keys, or type A W S E D F T G Y H U J K, with Z and X for the
octave), and any track can have a built-in **Instrument**, a small synth that plays
whatever MIDI comes out of its inserts. The first DAW starts with a **Keys** track (Send
MIDI), and the others with a **Remote keys** track (Receive MIDI and an instrument).
Arm Ana's Send MIDI, play her keyboard, and Ben's instrument plays it: you see his keys
light up and hear it if you **Listen**. Disarm, and Ben's transport plays the take.

    cargo dev --daws 4                 four DAWs (the first sends audio and MIDI, the rest receive)
    cargo dev --rate 44100 --block 64  defaults for new DAWs
    cargo dev --relay host:7447        use a running relay instead of a built-in one
    cargo dev --relay-bind 0.0.0.0:7447  let real DAWs on other machines join too
    cargo dev --no-open --port 7460    just serve http://127.0.0.1:7460/

The server only answers this machine (`127.0.0.1`). It refuses requests addressed to
any other host name, and changes without its `X-Farwire-Dev` header, so other web
pages can't drive it.

## Tests

    cargo test --release --workspace

- `core/tests/e2e.rs`: ownership rules, forged and tampered ops, live then lossless takes, convergence under shuffled delivery.
- `core/tests/rooms.rs`: links and codes, joining by link, knocking and admission through a real relay, waiting changes, forged and stolen invite proofs, wrong genesis, nothing readable on the wire or in the relay's files, removal identical across 60 shuffled delivery orders.
- `core/tests/relay_net.rs`: relay addresses and `farwires://` and `farwire+wss://` links, a session over a TLS relay and over WebSockets (plain, and behind an HTTPS proxy like Render's), big frames crossing a TLS relay in both directions at once, a session moved to another relay with its whole history (changes, takes, members), and `--check` telling a relay from something else.
- `api.rs` also has `two_computers_through_a_public_relay`, which does nothing unless told its role: CI (`.github/workflows/public-relay.yml`) runs it on two machines at once, a Linux host and a Windows guest, meeting at the public relay on Render. The host starts a session and claims a code; the guest joins with it and is let in; the guest hears the host's guitar and keyboard live, then from the finished takes on its own timeline, and the host hears the guest.
- `plugin/tests/update.rs`: updating from a release served behind redirects, as GitHub does: both installed formats replaced and files in use moved aside then cleared; a download that doesn't match its checksum, or a release missing a format, changes nothing.
- `core/tests/public.rs`: only the host can make a session public or list it (a guest's signature, a tampered listing or another room's genesis are refused); profiles signed by someone else are refused; the directory searches, ranks people, refuses older copies, withdraws, survives a restart and honours `blocked.txt`; through a real relay, someone finds a public session, listens to its whole take, and can't change anything; the web pages escape what people typed and carry the listen link.
- `plugin/tests/public.rs`: through plugin instances: the host ticks Public and the listing appears, a guest sees the badge, a third instance opens it with the listen link and plays a take on its timeline without appearing or changing anything, unticking takes it down; a profile is shown and taken down.
- `plugin/tests/sharing.rs`: the dev session opened to the network (someone joins at this computer's network address), moved to a public TLS relay with its history (someone joins there and sees everything; the Virtual DAW and the short code follow), and brought back to this computer.
- `core/tests/plugin_support.rs`: block effects match whole-take renders, resampling, display names, two instances with one key, relay dedupe and restart, disconnect detection.
- `core/tests/feature.rs`: serving and swapping features over HTTP and by file, refused swaps, the reverb's tail, banner messages (set, clear, caps, by file), write and read tokens, HTTPS with a self-signed certificate, untrusted certificates and mixed schemes refused.
- `plugin/tests/feature.rs`: a feature server swapping the reverb in and out of running audio through the plugin's poller, keeping it when the server is unreachable, no allocation on the audio thread; banner messages following the server, kept during an outage, gone when no server is set; the plugin sending its token over HTTPS, and showing a refused token.
- `core/tests/midi.rs`: MIDI takes arrive live then as the signed, published event list; only voice messages travel; repeated live frames aren't doubled; a published list arriving before its end op is adopted; a forged list is refused; MIDI is sealed inside a room.
- `devhost` (`api.rs`): two virtual DAWs at 48 and 44.1 kHz put in one session by the dev server; the receiver hears the take live, then plays it from its own timeline. Ana's on-screen keyboard plays the instrument in Ben's DAW live, then from the take on Ben's transport. `synth.rs`: the instrument and its sustain pedal.
- `plugin/tests/midi.rs`: a keyboard at 48 kHz playing an instrument at 44.1 kHz through a real relay: live with the played spacing to the sample, the held note released when the player stops, the take placed on the receiver's timeline with a closing note off, no allocation on the audio thread. Also: notes released when the transport jumps or stops, MIDI thru, releasing notes when the mode changes, and resetting live timing after a pause.
- `plugin/tests/bridge.rs`: joining by code through the plugin's own commands (knock, let in, remove, leave), and two plugin instances (48 kHz sender, 44.1 kHz receiver) through a real relay, driven like a DAW. Checks that the audio thread never allocates, the live stream, B's effect added mid-take, attribution, timeline placement, filtered playback, jitter buffering and ring overflow.

## Remote features (preloaded effects)

The plugin ships with effects already loaded, and a **feature server** decides
which one runs on the plugin's output. Because the server only names a
preloaded effect and its settings, it can swap one in or out of every running
plugin at any moment, from wherever it runs (a dev box, a cloud environment),
without rebuilding or reloading the plugin. Today the catalog is `reverb` and
`none`.

Run the server where you develop (it starts out serving the reverb):

    cargo run --release -p farwire --bin feature-server -- 0.0.0.0:7450 --file feature.txt

It prints a **write token**; changes need it (set your own with `--token` or
`FARWIRE_FEATURE_TOKEN`). Put the server's address in the plugin's **Feature
server** box (`host:7450`), or set `FARWIRE_FEATURE_SERVER`. Within a second the
plugin shows `Feature: reverb (...) v0 from host:7450` and you hear the reverb.
Then swap:

    export FARWIRE_FEATURE_TOKEN=<the write token>
    feature-server push host:7450 feature=none
    feature-server push host:7450 feature=reverb mix=0.5 room=0.9
    curl -X POST -H "Authorization: Bearer $FARWIRE_FEATURE_TOKEN" --data-binary 'feature = none' http://host:7450/feature

or, from GitHub, open **Actions > Switch the effect > Run workflow** and pick
`none` to turn the reverb off in every connected plugin (or `reverb` to turn it
back on). It uses the same `FARWIRE_FEATURE_SERVER` variable and
`FARWIRE_FEATURE_TOKEN` secret as the deploy announcement below.

Or edit `feature.txt` (lines like `feature = reverb`, `mix = 0.4`). Settings you
leave out keep their values; unknown features are refused.

- The plugin asks once a second (`GET /feature`). Swaps fade over 50 ms.
- The effect's memory is allocated when the plugin starts, so a swap never allocates on the audio thread.
- If the server stops answering, the last feature keeps running; clearing the box turns it off.
- It only changes what this track plays. Send mode still records and shares the dry input.

### HTTPS and tokens

- **Write token.** Changing the feature or the messages always needs the write
  token (`Authorization: Bearer <token>`). Without `--token` the server makes a
  random one and prints it. Plugins never need it.
- **Read token (optional).** With `--read-token T`, reading needs `T` (or the
  write token) as well. Put it in the plugin's **Feature token** box or
  `FARWIRE_FEATURE_TOKEN`. Without it, anyone who can reach the server can read.
- **HTTPS with a real certificate.** `--cert fullchain.pem --key privkey.pem`
  (e.g. from Let's Encrypt). Plugins use `https://host:7450`, and the usual
  public certificate authorities are trusted. A reverse proxy or tunnel that
  terminates TLS works too: point plugins at its `https://` address (port 443 by default).
- **HTTPS for a dev box.** `--self-signed cert.pem [--name devbox.lan]` makes a
  certificate for `localhost`, `127.0.0.1` and each `--name`, and writes it to
  `cert.pem`. Copy that file to each machine that talks to the server and set
  `FARWIRE_FEATURE_CA=/path/to/cert.pem` (for the plugin and for `push`/`say`, or
  `--ca` on `push`/`say`, or `curl --cacert`).
- Over plain HTTP tokens travel in the clear, and the server warns when it listens
  on a non-local address without TLS. Use HTTPS, or a tunnel such as
  `ssh -L 7450:localhost:7450 devbox` and `127.0.0.1:7450`.
- The plugin shows `(secure)` after the address when it's talking HTTPS, and
  "refused the token" when the server wants a token it doesn't have.

### Banner messages

The same server can scroll messages across the top of the plugin window, like
a news ticker: deploy notices, a message of the day, session times. The
plugin picks up changes within a second, while it's open.

    feature-server say host:7450 "Build 143 deployed" "Session at 8pm"
    feature-server say host:7450                      # clears the banner
    curl -X POST -H "Authorization: Bearer $FARWIRE_FEATURE_TOKEN" --data-binary $'first\nsecond' http://host:7450/messages

or start the server with `--messages messages.txt` and edit that file (one
message per line). Up to 20 messages of up to 200 characters each.

CI announces every build this way: the `announce` job in
`.github/workflows/build.yml` runs after the Windows, Linux and module builds pass on `main` (and on
release tags) and posts "farwire for Windows build N deployed (sha)" plus the commit's subject
to the banner. To turn it on, add in the repository's Settings → Secrets and
variables → Actions:

- variable `FARWIRE_FEATURE_SERVER`: the server's address, reachable from GitHub's runners (e.g. `https://features.example.com:7450`)
- secret `FARWIRE_FEATURE_TOKEN`: its write token
- optional variable `FARWIRE_DEPLOY_FEATURE`: also swap the effect on each deploy, e.g. `feature=reverb mix=0.3`
- optional variable `FARWIRE_FEATURE_CA`: the server's certificate (PEM text), if it is self-signed
- optional secret `FARWIRE_MODULE_SIGNING_KEY`: also sign and publish the reverb module (next section)

If this repo and farwire-macos announce to the same feature server, give only one
of them `FARWIRE_MODULE_SIGNING_KEY`. Module versions are each repo's run number, and
plugins never go back to a lower version, so two repos publishing would fight.

Without `FARWIRE_FEATURE_SERVER` the job is skipped.

### Modules: code that changes in place

The preloaded reverb is compiled into the plugin, so changing its *code* would
mean a new download. A **module** isn't: it is WebAssembly the plugin downloads
from the feature server and runs on the audio thread, so a push to `main` changes
the DSP in every running plugin, mid-session, without a reinstall.

    feature-server keygen --out farwire-module.key          # once: a signing key pair
    feature-server publish host:7450 reverb.wasm --name reverb --version 2 --key-file farwire-module.key
    feature-server push host:7450 feature=module

Within a second each plugin playing `feature = module` downloads v2, checks it,
and crossfades from v1 to v2 over 50 ms. Its status line says
`module reverb v2 (signed)`. `feature = none` (or the *Switch the effect*
workflow) turns it off again.

**Why it is safe to run code from a server:**

- **Signed.** CI signs each module with an ed25519 key, and plugins only run modules signed by the public key built into them (`plugin/src/module_key.rs`, or `FARWIRE_MODULE_PUBLIC_KEY` at build time). Whoever controls the feature server still can't make plugins run their code. The signature covers the name, version and code, so an old module can't be replayed as new, and plugins never go back to a lower version.
- **Sandboxed.** A module imports nothing: no files, network, clock or system calls. All it can do is compute on the audio buffers it is handed. Its memory is capped at 64 MiB.
- **Metered.** Modules run in the [wasmi](https://github.com/wasmi-labs/wasmi) interpreter with fuel metering. A module that loops forever or takes too long is stopped after a fixed budget per sample. So is one that traps: the track plays dry, and the status line says `module ... stopped`. An interpreter needs no JIT, so it also runs under macOS's hardened runtime.
- **Real-time safe.** Downloading, checking, compiling, instantiating and a first test run happen on the poller thread. The audio thread receives a ready module through a lock-free ring, crossfades, and hands the old module back to be freed. A test proves that none of this allocates on the audio thread.

The interpreter costs CPU: the reverb takes about 2.5% of one core at 48 kHz,
against 0.2% built in. That is fine for one effect per track. A JIT would match
native speed but can be blocked in hardened DAWs.

**Writing one.** `modules/reverb` is the example. A module exports `memory`,
`fx_abi_version` (returns 1), `fx_init(sample_rate, max_block)`, `fx_buffer(channel)`,
`fx_set_param(id, value)` (0 mix, 1 room, 2 damp, 3 width) and `fx_process(frames)`,
which processes both buffers in place. See `core/src/module.rs` for the details.

    rustup target add wasm32-unknown-unknown
    cargo build --release --target wasm32-unknown-unknown --manifest-path modules/reverb/Cargo.toml

**In CI.** The `module` job builds `modules/reverb` and checks that it sounds
like the built-in reverb. The `announce` job then signs it with the
`FARWIRE_MODULE_SIGNING_KEY` secret and publishes it as version = the run number.
Set the variable `FARWIRE_DEPLOY_FEATURE` to `feature=module` to also switch
plugins to it on each deploy. The server keeps the published module in memory;
give it `--module-file modules.fwm` to keep it across restarts, and
`--module-key <public key>` to refuse unsigned uploads before they reach plugins.

## Sessions

Sessions work like meeting rooms:

- **Room id**: the hash of the host's signed "create room" message. It's 32
  bytes, needs no registry, and can't be faked.
- **Invite link**: `farwire://relay:7447/<room id>#<secret>`. The secret, after
  `#`, never reaches a server. From it come the room key, which encrypts all
  session traffic, and the invite key, which lets a link holder admit
  themselves.
- **Short code**: `482-913-0571`, an alias the relay keeps for 30 days. It
  carries no secret, so joining by code means knocking. The host presses
  "Let in", which records the admission and seals the room key to the
  newcomer's identity.
- **Rules every replica enforces**: only members' changes count. A
  non-member's changes wait until they're admitted. When the host removes
  someone, their changes made after that stop counting, on every replica, in
  any delivery order.

## Testing it the way a DAW loads it

`hosttests/run.sh` (Linux, after `cargo xtask bundle farwire-plugin --release`)
loads the built plugin binaries in real hosts. CI runs it on every push.

1. **pluginval**, strictness 10, on `farwire.vst3` (both farwire and farwire MIDI): loading, the editor (also while
   audio runs), processing, state save and restore, automation, parameter thread
   safety, bus layouts and fuzzing.
2. **Ardour's own VST3 scanner** recognises and instantiates both: farwire (Fx, Tools,
   Network; stereo in and out) and farwire MIDI (Instrument, Tools, Network; no audio
   in, stereo out, MIDI in).
3. **Carla** loads two instances of the plugin binary on a JACK fake sound card,
   joined to a session that `session` (a command-line producer) hosts through a relay.
   One instance records a 440 Hz take that arrives sample-identical. The other plays
   the command-line producer's 660 Hz tone live.
4. **Carla with a MIDI keyboard**: a JACK client plays four notes into farwire in Send
   MIDI. The command-line producer reports each note live, then the finished take.
   Carla 2.5 loads only the first plug-in in a VST3 bundle, so this runs farwire in
   Send MIDI rather than farwire MIDI; they are one binary with the same code.
5. **The plugin window**, opened inside Carla on a virtual display, screenshotted.

Not covered here: the Windows build (CI builds it; nobody has
opened them in a DAW yet), Audio Unit and AAX hosts, and running inside a full
Ardour session. Ardour's headless scripting can't load VST3 plugins.

### Headless setup

When a project has no session saved, the plugin reads `FARWIRE_RELAY`,
`FARWIRE_NAME`, `FARWIRE_JOIN` (an invite link or code) and `FARWIRE_RECEIVE`
(the name of a channel to play in Receive mode). This is for render servers
and automated tests. A session saved in the project always wins.

## How it runs inside the DAW

    DAW audio thread ──rt.rs──▶ ring ──▶ network thread (engine.rs) ──TCP──▶ relay ──▶ other producers
          ▲                                     │
          └──── live ring / finished-take timeline ◀┘

- **Send mode:** while Record is armed and the DAW is playing, the track is
  summed to mono and handed to the network thread. That thread streams it live,
  then sends the lossless take with a signed hash when you stop. The track's
  own audio passes through untouched.
- **Receive mode:** while the chosen channel's owner is recording, you hear
  them live through a jitter buffer. Finished takes are rendered with the
  shared effects, converted to your sample rate, and played at the song
  position they were recorded at when your transport runs.
- **Send MIDI:** while Record is armed, the MIDI coming into the plugin is timestamped
  against the start of the take and handed to the network thread, which sends it out
  every couple of milliseconds. The take's complete event list is published when you
  disarm. MIDI passes through.
- **Receive MIDI:** live events arrive through their own ring. The audio thread plays
  them out of the plugin's MIDI output at the player's spacing, a jitter buffer later.
  Finished takes are converted to your sample rate and played from your timeline. The
  audio thread keeps track of every note it has sounding, so it can release them.
- **Saved with the project:** relay, room, names, mode and channel choices.
  Your signing key is stored once per machine, not in the project.

## Limits

- No Audio Unit (Logic) or AAX (Pro Tools) build.
- Mono: recording sums to mono, and Receive plays mono on all outputs.
- MIDI channels need everyone in the session on a version with remote MIDI. Older
  versions ignore MIDI channels; they don't break.
- Receive MIDI plays one MIDI channel per farwire instance. For two players, use two
  instances.
- Live audio is 8-bit mu-law over TCP, through the relay. It is a placeholder for
  Opus over direct connections between DAWs; finished takes are always lossless.
- Sharing the dev session moves the instances in this DAW. Another DAW on the same
  computer in the same session stays on the local relay until you move it too.
- No transport sync between DAWs. Takes land at the song position they were
  recorded at, so both projects need the same tempo and start.
- Three built-in effects (low-pass, high-pass, gain). Third-party plugins on
  the shared chain would need the owner to stream processed audio back.
- Removing someone doesn't change the room key yet, so a removed person who
  keeps listening on the relay can still decrypt later traffic. Their changes
  are refused, but rotating the key is still to do.
- Short-code lookups are only slowed down (250 ms each), not rate-limited per address.
- Public sessions: a public session's key can't be taken back (see above); publishing
  isn't rate-limited per address beyond the size limits; the directory is only as lasting
  as the relay's storage; and there's no reporting or moderation beyond the relay
  operator's block list.
- Changing an effect re-renders that channel's finished takes on the network
  thread. That is fine for takes minutes long, but not for hour-long ones.

## Known issues from host testing

- The window needs OpenGL. farwire checks first: without an sRGB framebuffer it
  opens without one (colours a little lighter), and with no usable OpenGL it
  opens no custom window, so the DAW shows its generic parameter panel. Before
  this check, such displays crashed the host.
- When a window closes, the window library can log a harmless drawing error.
- Live playback can drift slightly against the receiver's sound card clock;
  the jitter buffer catches up by skipping samples. Drift correction is still to do.

## Licensing

nih-plug's VST3 binding (`vst3-sys`) is GPLv3, so a distributed VST3 build
must be GPLv3. The CLAP build does not carry that requirement. To keep farwire
under another license, ship CLAP only by disabling nih-plug's `vst3` feature
and removing `nih_export_vst3!`.

## Known validator results

`clap-validator` 0.4.1: 29 passed, 4 failed, 1 warning. The failures are in
state save/reload, and nih-plug's own `gain` example fails the same four
checks. They come from the framework, not farwire. Everything that runs
farwire's own code passes: processing at varying block sizes and sample rates,
parameter and transport fuzzing, reset/reactivate, and layouts.
