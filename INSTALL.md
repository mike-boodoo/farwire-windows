# Installing farwire

For macOS, see [farwire-macos](https://github.com/mike-boodoo/farwire-macos).

## Windows: one double-click

1. Unzip the download somewhere with space, such as your Documents folder.
2. Double-click **Install farwire.cmd**. If Windows says it "protected your PC", choose
   *More info* > *Run anyway* (the script isn't signed).
3. The first run installs Microsoft's C++ Build Tools and Rust if they're missing. That's
   a few GB, Windows asks for permission, and it can take 15 to 30 minutes. Then it builds
   farwire and copies it to:

       C:\Program Files\Common Files\VST3\farwire.vst3
       C:\Program Files\Common Files\CLAP\farwire.clap

   If you decline administrator permission, it installs to your user plug-in folders instead
   (`%LOCALAPPDATA%\Programs\Common\VST3` and `\CLAP`).
4. Open your DAW, rescan plug-ins, and add **farwire** as an effect on a track.

Later runs only rebuild and reinstall, in a minute or two. **Uninstall farwire.cmd** removes
it. The relay server and command-line tool end up in the `dist` folder.

## Updating

The plugin window shows farwire's version next to its name. When a newer release is out,
the window says so: click **Update to v…**, then restart your DAW (or remove farwire and add
it again) to run the new version. On Windows, if farwire is in Program Files, Windows asks
for administrator permission once. Releases are at
https://github.com/mike-boodoo/farwire-windows/releases if you'd rather download one.

## Already-built plug-ins

Each download contains `farwire.vst3`, `farwire.clap`, `farwire-relay`,
`farwire-session` and `farwire-feature-server`.
Use VST3 or CLAP, whichever your DAW supports (installing both is fine).

The Windows download also contains **Install farwire.cmd**. Double-click it: it finds the
plug-ins next to it and installs them without building (no C++ Build Tools or Rust needed).
Or copy them by hand:

## Windows

    C:\Program Files\Common Files\VST3\farwire.vst3
    C:\Program Files\Common Files\CLAP\farwire.clap

## Linux

    ~/.vst3/farwire.vst3
    ~/.clap/farwire.clap

Then rescan plug-ins in your DAW.

## Which DAWs

- VST3: Ableton Live, Cubase, Nuendo, Studio One, FL Studio, Reaper, Bitwig.
- CLAP: Bitwig, Reaper, Studio One, FL Studio and others with CLAP support.
- Not supported yet: Logic Pro (needs Audio Unit) and Pro Tools (needs AAX).

Your DAW lists two plug-ins: **farwire** (an effect, for audio) and **farwire MIDI**
(an instrument, for sending or receiving MIDI). For MIDI, put farwire MIDI on a MIDI
track: many DAWs give no MIDI to an effect.

## Running the relay

Producers on the same network don't need one: in the plugin window, under
Development environment, set **Who can join** to **My network**.

Producers in different places need a relay they can all reach. On a Debian or Ubuntu
server with a domain name pointing at it:

    curl -fsSLO https://raw.githubusercontent.com/mike-boodoo/farwire-windows/main/deploy/setup-relay.sh
    sudo bash setup-relay.sh --domain relay.example.com --email you@example.com

Then put `tls://relay.example.com` in the plugin as the **public relay** and set **Who can
join** to **Anyone**. See [deploy/README.md](deploy/README.md) for the details, a plain
relay without a domain, and Docker.

Or run it by hand on any machine everyone can reach:

    farwire-relay 0.0.0.0:7447 --data ./farwire-rooms

`--data` keeps sessions across restarts. Open TCP port 7447 on that machine
(at home, forward the port on your router). `farwire-relay --check host:7447` (or
`--check tls://relay.example.com`) tells you whether a relay answers.

The relay can't read sessions: everything is encrypted with a key only the
participants have. It sees who connects, when, and how much they send.
Nobody can pretend to be you: every change is signed with your own key.

## First session

Sessions work like meetings.

1. Both producers: put farwire on a track, open its window, and enter the
   relay address (`host:7447`, or `tls://host`) and your name.
2. The host: under "Start a session", give it a name and press Start. You get:
   - an **invite link** (`farwire://…`): whoever opens it joins straight away;
   - a **code** like `482-913-0571`: whoever types it waits until you press
     "Let in".
3. The other producer: paste the link or the code under "Join a session".
4. Producer A: choose Send mode on the track you want to share, arm Record in
   the plugin, and press play in the DAW. Stopping the DAW ends the take.
5. Producer B: on a new track, choose Receive mode and pick A's channel. B
   hears A live while A records. After the take ends it plays back in time
   with B's transport, from the same song position A recorded at.
6. For MIDI instead: Producer A puts **farwire MIDI** on a MIDI track their
   keyboard plays, arms that track in the DAW, and arms Record in farwire.
   The window shows "MIDI from your DAW" counting notes as A plays. Producer B
   puts farwire on a track, picks **Receive MIDI** and A's MIDI channel, and
   hears A on farwire's built-in synth (or routes farwire's MIDI output to an
   instrument).
7. Either producer can add Low-pass, High-pass or Gain to the shared channel.
   Everyone hears the same chain, and each effect shows who added it.

The host can remove people. A removed person's later changes stop counting and
they can't rejoin with the same identity. Everything in a session is
encrypted; the relay only passes along what it can't read.

The session is saved with your project, including the invite secret when you
started the session or joined with the link. Treat such a project file like
the invite link itself.

To let anyone listen, the host ticks **Public** in the Meeting card. The session
then shows up under **Browse public sessions** in everyone's plugin window, and at
https://farwire-relay.onrender.com/browse for sessions on farwire's public relay.
People who open it can listen but can't join or change anything. Under **Your
public profile**, tick **Show me in the browser** so people browsing know who you are.

To hear your own channel with the shared effects, add a second farwire on
another track in Receive mode and pick your own channel.

Your signing key is created the first time farwire runs and lives in your
user settings folder (`farwire/identity.key`). Keep it if you want your takes
to stay attributed to you across machines.
