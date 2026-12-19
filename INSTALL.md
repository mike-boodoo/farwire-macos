# Installing farwire on macOS

For Windows and Linux, see [farwire-windows](https://github.com/mike-boodoo/farwire-windows).

## One double-click

1. Unzip the download (or clone this repo) somewhere with space, such as your Documents folder.
2. Double-click **Install farwire.command**. The first time, macOS may say it can't verify
   the developer: right-click the file, choose *Open*, then *Open* again (the script isn't
   signed).
3. From a source checkout, it downloads the latest release from GitHub, checks it, and
   copies it to:

       ~/Library/Audio/Plug-Ins/VST3/farwire.vst3
       ~/Library/Audio/Plug-Ins/CLAP/farwire.clap

   From a downloaded build (the zip from GitHub, which already contains `farwire.vst3`),
   it skips the build and just installs.
4. Open your DAW, rescan plug-ins, and add **farwire** as an effect on a track.

**Uninstall farwire.command**
removes it. From a source checkout, the relay server and command-line tool end up in the
`dist` folder; a downloaded build has them next to the installer.

From Terminal:

    ./install-macos.sh              # install the latest release for your user
    ./install-macos.sh --build      # build from this source instead (a -dev version: never offered updates)
    ./install-macos.sh --system     # install to /Library/Audio/Plug-Ins for every user (asks for your password)
    ./install-macos.sh --uninstall

## Updating

The plugin window shows farwire's version next to its name. When a newer release is out,
the window says so: click **Update to v…**, then restart your DAW (or remove farwire and add
it again) to run the new version. A copy installed for every user (`--system`) is updated
by running the installer from the new release instead. Releases are at
https://github.com/mike-boodoo/farwire-macos/releases.

## By hand

Copy the plugins into your user plug-in folders:

    ~/Library/Audio/Plug-Ins/VST3/farwire.vst3
    ~/Library/Audio/Plug-Ins/CLAP/farwire.clap

The build is signed ad hoc, not notarized, so macOS quarantines it after a
download. Clear that once (the installer does this for you):

    xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/farwire.vst3
    xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/CLAP/farwire.clap

Then rescan plug-ins in your DAW.

## Which DAWs

- VST3: Ableton Live, Cubase, Nuendo, Studio One, FL Studio, Reaper, Bitwig (all on macOS).
- CLAP: Bitwig, Reaper, Studio One, FL Studio and others with CLAP support.
- Not supported yet: Logic Pro and GarageBand (need Audio Unit) and Pro Tools (needs AAX).

## Running the relay

Producers on the same network don't need one: in the plugin window, under
Development environment, set **Who can join** to **My network**.

Producers in different places need a relay they can all reach. On a Debian or Ubuntu
server with a domain name pointing at it:

    curl -fsSLO https://raw.githubusercontent.com/mike-boodoo/farwire-macos/main/deploy/setup-relay.sh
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
4. Producer A: choose Send mode on the track you want to share and arm Record
   in the plugin. The track now streams live, playing or not. Press play in
   the DAW to record a take; stopping the DAW ends the take.
5. Producer B: on a new track, choose Receive mode and pick A's channel. B
   hears A live whenever A's Record is armed. When A disarms, A's finished
   takes play back in time with B's transport, from the same song position A
   recorded at.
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

Your signing key is created the first time farwire runs and lives in
`~/Library/Application Support/farwire/identity.key`. Keep it if you want your takes
to stay attributed to you across machines.
