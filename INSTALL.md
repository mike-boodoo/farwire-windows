# Installing farwire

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

## Already-built plug-ins

Each download contains `farwire.vst3`, `farwire.clap` and `farwire-relay`.
Use VST3 or CLAP, whichever your DAW supports (installing both is fine).

## macOS

Copy the plugins into your user plug-in folders:

    ~/Library/Audio/Plug-Ins/VST3/farwire.vst3
    ~/Library/Audio/Plug-Ins/CLAP/farwire.clap

The build is signed ad hoc, not notarized, so macOS quarantines it after a
download. Clear that once:

    xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/farwire.vst3
    xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/CLAP/farwire.clap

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

## Running the relay

One machine both producers can reach runs the relay:

    farwire-relay 0.0.0.0:7447 --data ./farwire-rooms

`--data` keeps sessions across restarts. Open TCP port 7447 on that machine
(a small VPS works; at home, forward the port on your router).

The relay can't read sessions: everything is encrypted with a key only the
participants have. It sees who connects, when, and how much they send.
Nobody can pretend to be you: every change is signed with your own key.

## First session

Sessions work like meetings.

1. Both producers: put farwire on a track, open its window, and enter the
   relay address (`host:7447`) and your name.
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
6. Either producer can add Low-pass, High-pass or Gain to the shared channel.
   Everyone hears the same chain, and each effect shows who added it.

The host can remove people. A removed person's later changes stop counting and
they can't rejoin with the same identity. Everything in a session is
encrypted; the relay only passes along what it can't read.

The session is saved with your project, including the invite secret when you
started the session or joined with the link. Treat such a project file like
the invite link itself.

To hear your own channel with the shared effects, add a second farwire on
another track in Receive mode and pick your own channel.

Your signing key is created the first time farwire runs and lives in your
user settings folder (`farwire/identity.key`). Keep it if you want your takes
to stay attributed to you across machines.
