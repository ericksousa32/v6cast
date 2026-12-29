# The v6cast application

`v6cast` is the graphical application (crate `v6cast-ui`), for Linux and Windows. One window
holds a navigation rail (home, share, watch), a sidebar and the main area, in a dark theme. The
text is in English or Portuguese: it starts in the system's language and the `EN`/`PT` button at
the bottom of the rail switches it. The [`host` and `view` programs](test-programs.md) do the
same from a terminal, with more options.

To get it, see [Getting v6cast](../README.md#get-v6cast) in the README; this page says what it does.

## Sharing

The Share screen lists what can be shared in the sidebar: on Linux a monitor or a
window, and the desktop's sharing dialog asks which one at the start; on Windows every monitor
and window, primary monitor first, listed again every 2 seconds (new windows go to the end,
the others keep their place; a minimized window sends nothing until it is restored). A
monitor shows under its model name when it gives one (`AOC 24G2W1G4`; two of one model get
their display number after it), otherwise under its device name (`\\.\DISPLAY1`). Each row shows a small
still picture of the monitor or window, made on the listing thread with GDI (a copy of the
screen, or the window drawn by `PrintWindow`): no capture session, so no yellow border. The
picked source and the monitors get a new one each round, other windows every 6 seconds, within
150 ms a round. A minimized window, or one that draws all black (protected content, some
games), keeps the drawing. The pictures stay in memory.

The main area holds the quality (720p, 1080p, 1440p), the frame
rate (30 or 60 fps), the audio (on or off: when on, a monitor sends the whole system's sound
and a window its application's, or the system's where that cannot be taken apart, as on Linux
and on Windows 10 before version 2004; a window whose application plays nothing stays silent)
and the invite card: the token is a new one for each session, or a fixed one
(typed, or made and saved on this computer) so an invite can be used again. The invite is ready
before the start, masked (only `v6cast://` shows: neither the address nor the token), with Show
and Copy, so it can be sent ahead; it holds the address
viewers connect to (the stable global IPv6 address of the active interface). Next to Start
sharing is the UDP port to open, 47600. On Linux the preview shows only once sharing starts:
the desktop's dialog picks the source then.

On Windows the picked source is previewed before
the start with a real capture, small (720p box) and slow (10 pictures a second), opened 250 ms
after the pick settles and closed when the screen is left, the window is minimized or sharing
starts (the session's capture waits for it to close). It shows what viewers will get, cursor
included; for a window, Windows 10 draws its yellow border meanwhile. A capture that cannot open
is tried again after 2 seconds, with the drawing shown in between.

Start sharing opens the capture, the audio, the
encoder and the network in the background; an error (the dialog closed, the window gone, a
port in use) shows on the screen. While sharing, the header shows the time on air, Copy invite
and Stop, and the screen shows:

- a preview of what is sent, a few frames a second (only while the screen is on view);
- the profile and frame rate sent, the bitrate and its target, the encoder, and the audio (or
  why there is none, for example a window whose application plays no sound);
- the quality and frame rate, changed at once for every viewer; when the encoder cannot keep
  up and the host lowers them, a note says so with a button to go back. The quality also comes
  back by itself, a step at a time, once the encoder has room again, and the note goes when it
  is back where it was;
- in a panel on the right, the viewers with their round trip time, loss and signal bars, and
  the activity, newest first: who joined or left, who asked for another quality, what the
  encoder did, which source is now shared.

The source can be changed while sharing, from the sidebar: on Windows a click on another
monitor or window, on Linux a click opens the desktop's dialog again (the old source is sent
until the new one is picked; closing the dialog keeps it). The viewers stay connected and get
a new stream, as when a shared window is resized. Going from a window to a whole monitor asks
first, since the viewers then see everything on it. The audio follows the source: a new
capture is opened for the new monitor or window (kept as it is when it would be the same, as
from one monitor to another), and the viewers hear it without joining again.

Stop sharing tells the viewers and ends the session; closing the window does the same and waits
for it. When the capture ends by itself the session ends too and the screen says so: the shared
window closed (Windows Graphics Capture reports it; on Linux the PipeWire stream errors or
disconnects), or the desktop ended the portal session (for instance from its own sharing
indicator).

## Watching

The Watch screen takes the host's invite (or its address and token typed apart)
and the name the host will see. Connecting runs in the background; when it fails, the form says
why in the interface's language: a token the host refused, a host that did not answer (check
its firewall and router for its UDP port), an address that cannot be reached. The picture then
fills the main area, or the whole screen (`F11`, the button, or a double click; `Esc` leaves
it). The controls over the picture hide after three seconds without a mouse move, and the
pointer with them:

- the mute button (`M`), with a volume slider beside it while the pointer is on it;
- the statistics (hidden by default): the stream's size and frame rate, the frame rate shown,
  the round trip time, the bitrate, the decoder and the audio's output;
- full screen, and Leave.

When the host is on the same computer, the audio starts muted: the host would capture it and
send it back, an echo that grows. For the same reason the audio is muted while this computer
shares the system's audio, which carries v6cast's own sound, and comes back as it was when the
share stops; `M` turns it on anyway. If the session ends (the host stops, the connection drops),
the window returns to the form and says why.

## Recent

The sidebar of the home and watch screens lists the hosts this computer watched whose invite the
user chose to keep: **Remember in Recent**, under the name on the watch form, is off by default
and counts for one connection (it clears once connected). Sessions this computer shared are never
listed. Each row shows
the host's name and when it was last watched, newest first, ten at most. A click connects to it
again under the form's name; the cross that shows on a row under the pointer forgets it.

An invite of a fixed token keeps working from one session to the next. When the host refuses the
token (without a fixed token each session has a new one, which ends the old invite), the row
stays, marked **Invite expired**, without the invite, and no longer connects; a new invite of
the same host (same address, or same name) with the box ticked takes its place. A remembered
invite used again is brought up to date, its address included, with or without the box.

While this computer watches or shares, the sidebar of the home and watch screens folds away, so
the list neither shows on a shared screen nor beside the picture. A tab on the main area's left
edge brings it back and folds it again; on the watch screen the tab shows with the other
controls over the picture. The sidebar folds again at the next session. The share screen keeps
its sidebar, the sources.

The list never sits in `config.toml` as it is. Each entry (name, time and invite) is encrypted
with ChaCha20-Poly1305 under a 256-bit key kept apart, and written as hex under `[watch]`
`recent`:

- on Linux the key is `~/.local/share/v6cast/recent.key` (`$XDG_DATA_HOME` when set), readable by
  its owner only: a copy of `config.toml` alone (a backup, a file attached to a bug report)
  gives nothing away, though whoever can read all of the user's files reads both;
- on Windows the key is `%LOCALAPPDATA%\v6cast\recent.key`, protected by DPAPI: only this
  Windows account on this computer opens it.

The key is made with the first remembered invite. An entry that does not open (another key, a
changed file) is dropped. **Clear the list**, in the settings, empties the list and deletes the
key, so an older copy of `config.toml` no longer opens either.

## Sounds

Short sounds mark what happens in a session: one when this computer starts sharing;
one when someone joins (a viewer of this computer's share, this computer joining a host, or
another viewer joining the host being watched); one when someone leaves or the session ends
(Stop or Leave, a viewer leaving, another viewer of the same host leaving, the host stopping,
the window closed during a session, which waits up to 1.5 s for it). The host tells each viewer
how many watch, so viewers hear one another come and go: a host and a viewer must both be this
version or later (control protocol version 3); an older one is refused when it connects. The
sounds are Ogg Opus files in `v6cast-ui/assets/sounds`, built into the program and matched in
loudness (-23.7 LUFS). They play on the default output, which is opened while there is something
to play and closed a few seconds after; without an output (Linux without `pipewire`) they pass
in silence.

## Settings

The gear next to the user's name, under the sidebar, opens the settings over the
window; the close button, `Esc` or a click outside closes them. Under System, **Use hardware
acceleration** (on by default) encodes and decodes the video on the GPU when it can (VA-API on
Linux, Media Foundation on Windows), and on the processor otherwise. Turned off, both run on the
processor (openh264): a way out when the GPU's encoder or decoder misbehaves, at the cost of more
processor time (a host whose encoder cannot keep up lowers the quality by itself, and raises it
again when it can, as with any encoder). The choice is read when a share or a connection starts:
a session that runs keeps what it started with. The window itself is drawn on the GPU either way.
**Clear the list** empties the [Recent](#recent) list and deletes its key.

## Saved choices and the invite

The application remembers what the user picks (language, name, quality, frame rate, audio, the
fixed token if one is set, the viewer's volume, mute and statistics, hardware acceleration, the
[Recent](#recent) list, encrypted) in
`~/.config/v6cast/config.toml` on Linux (`$XDG_CONFIG_HOME` when set) and
`%APPDATA%\v6cast\config.toml` on Windows. A fixed token is stored there in plain text; on Linux
the file is readable by its owner only. A file that cannot be read is kept as
`config.toml.bad` and the defaults are used.

A host gives its viewers one **invite** line with its address, port and token:

```
v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789-Jkmn
```

Without a fixed token the host makes a new random token for each session (five groups of four
letters and digits, about 116 bits). Anyone with the invite can join, so it is sent only to the
people who will watch.

## Running and installing

```bash
cargo run --release -p v6cast-ui
```

The CI builds it as `v6cast-app-windows` (`v6cast.exe`) and inside the `v6cast-linux` tarball
(`v6cast`, with VA-API decoding and PipeWire audio). It needs a GPU the window can draw with
(Vulkan, Metal, DirectX 12 or OpenGL). Built with cargo on Linux, `--features vaapi,pipewire`
adds hardware decoding and the host's audio; without `pipewire` the picture plays silent.

### Installing on Linux

`./install.sh` in the unpacked tarball (or `packaging/linux/install.sh`
in a clone, after a release build) puts `v6cast` in `~/.local/bin` and in the application menu,
with its icon; `./install.sh --uninstall` removes them and keeps the settings. The desktop takes
the window's icon and its name in the task bar from that menu entry, matched by the window's
app id (`v6cast`): on Wayland a program has no other way to give its window an icon, so without
the install the desktop shows a generic one. `PREFIX=/usr/local` (with `sudo`) installs for every
user.

## Icon

The mark is a V and a slanted I, "VI" (six), in the theme's colours. Its sources are in
`v6cast-ui/assets/icon`: `generate.py` writes the SVGs, the PNG sizes and the Windows `.ico`
(it needs `resvg`), with a glyph drawn larger for 32 px and below so it still reads at 16 px. The
badge at the top of the rail draws the same mark with the painter. On Windows, the build scripts
of `v6cast-ui` and `v6cast-runtime` put the icon into `v6cast.exe` (with its name and version)
and into `host.exe` and `view.exe`, through the Windows SDK's `rc.exe` (MSVC) or `windres` (GNU);
the window loads it from there at the sizes of the display's scale. On X11 the window gets a
64 px picture.
