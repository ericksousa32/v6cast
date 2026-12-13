# v6cast

Low-latency direct IPv6 screen sharing, written in Rust, for Linux and Windows.

v6cast sends the stream straight from one machine to another over IPv6, without a
relay server, a NAT traversal service or an account.

## Status

v6cast is being built in four stages (see the technical plan in the issue tracker):

| Stage | Scope | Status |
|-------|-------|--------|
| 1 | Network engine: wire format, QUIC over IPv6, group-token auth, IPv6 discovery, telemetry | Done; validated between a Fedora host and a Windows viewer on different networks over the internet (the host behind IPv4 CGNAT, direct IPv6) |
| 2A | Media pipeline on Linux: capture, scaling, H.264 encode/decode, rendering, conditional audio | Done; tested live on Fedora (portal and PipeWire capture at 1080p60, the VA-API encoder of an AMD GPU), streaming to a Windows viewer over the internet |
| 2B | Hardware H.264 and capture on Windows (NVIDIA, Intel, AMD) | Done in code: the Windows viewer decodes with the GPU (Media Foundation, DXVA) and the encoder selection picks the main GPU's Media Foundation encoder, both measured correct on AMD and NVIDIA with `codec_check`; Windows capture (Desktop Duplication for a monitor, Windows Graphics Capture for a window) works in `codec_check` and in the Windows host, tested with a viewer on the same machine. A Windows host across the internet is still to be tested. See [Windows hardware acceleration](docs/windows-hardware-acceleration.md) |
| 3 | Runtime: connects the network engine to the media pipeline | S0–S7 merged in dev (host pipeline, host and viewer sessions, host and view programs, bitrate control, audio); audio tested by hand from a Fedora host to a viewer on the same machine and to a Windows viewer over the internet; audio captured on a Windows host is still to be tested |
| 4 | Graphical interface | In progress: the `v6cast` application (navigation, English and Portuguese, saved choices) watches a host and shares a monitor or a window; source thumbnails on Windows and packaging come next |

Today the repository contains the network engine, the Linux media pipeline (see
[Media pipeline](#media-pipeline)), the host and viewer sessions of Stage 3 and two test programs
that use them, `host` and `view` (Linux and Windows): see
[Sharing a screen](#sharing-a-screen-test-programs). The graphical application, `v6cast`
(Stage 4), watches a host and shares a screen from its window: see [Application](#application). Audio (Stage 3, S7) plays on Linux and Windows viewers; audio captured on a Windows
host is not yet tested by hand.

## Supported platforms

- Fedora Linux
- Windows, as a viewer and as a host (CI builds and tests it; the `view` program was tested on a real Windows machine, watching a Fedora host over the internet; the `host` program was tested with a viewer on the same Windows machine)

## Architecture

The code is a Cargo workspace with five crates:

| Crate | Role | State |
|-------|------|-------|
| `v6cast-protocol` | Binary wire format: media datagram header, control messages, frame fragmentation and reassembly. No I/O, no async. | Implemented |
| `v6cast-net` | Network engine: QUIC (`quinn`) server and client over dual-stack IPv6 sockets, multi-viewer fan-out, IPv6 discovery, telemetry | Implemented |
| `v6cast-media` | Screen/window capture, scaling, H.264 codec, local rendering | Implemented on Linux (Stage 2A) and Windows (Stage 2B) |
| `v6cast-runtime` | Ties the network and media crates together, session management | Host video and audio pipelines, host session, bitrate control; viewer session (receive, keyframe recovery, decode, audio playback) |
| `v6cast-ui` | Graphical interface: the `v6cast` application (egui on wgpu) | Window, navigation, watching and sharing (Stage 4, in progress) |

### Transport

- **QUIC over UDP/IPv6, IPv4 too.** Sockets are dual-stack: IPv6, and IPv4 as IPv4-mapped
  addresses (`::ffff:192.0.2.7`, `v6cast_net::addr`), for a host on an IPv4 VPN or local network
  (see [IPv4](#ipv4-a-vpn-or-a-local-network)). On a system without IPv6 (turned off, or a
  container without it) they fall back to plain IPv4.
- **Media uses QUIC datagrams** (unreliable). A late fragment is dropped rather than
  delaying the queue. Each datagram stays within `IPV6_SAFE_DATAGRAM` (1150 bytes), and
  frames are split across datagrams with a 28-byte media header.
- **Control uses one reliable QUIC stream.** It carries the handshake, preset and frame-rate
  negotiation, keyframe requests and telemetry reports.
- **Fan-out:** one encoded stream is copied to every viewer. A slow viewer skips frames
  instead of holding up the others.

### Authentication

- Each server instance generates a self-signed TLS 1.3 certificate at startup. The client
  accepts any certificate: the group token, not the certificate, says who belongs.
- Peers authenticate with a shared **group token**, which never goes on the wire. Each side
  proves that it knows it with an HMAC-SHA256, keyed by the token's SHA-256, over a value
  that only the two ends of this TLS session can derive (a TLS 1.3 exporter). The client
  proves first, in the first control message (`Hello`); the server checks the proof in
  constant time and either answers with its own proof (`HelloAck`) or closes the connection
  at once with `AUTH_FAILED`. The client checks the server's proof before it trusts
  anything the server says, and closes the connection when it is wrong.
- A man-in-the-middle holds a different TLS session with each side, so neither proof is of
  use to it, and a computer that answers at the host's address without the token is refused.
- A client that sends nothing is closed after the authentication timeout (5 seconds by
  default).
- Peers of different protocol versions are told so: the ALPN identifier (`v6cast/2`) changes
  when the handshake does, and the control version is checked after the proof.

Read the [known limits](#known-limits): a computer that pretends to be the host gets the
client's proof, against which it could test guesses of the token.

### IPv6 discovery

The endpoint a viewer connects to is the stable global unicast address (GUA) of the
active interface. Selection rules:

- Link-local (`fe80::/10`), unique local (`fc00::/7`), loopback and multicast addresses
  are ignored.
- Stable addresses win over temporary (RFC 4941 privacy) addresses, and current addresses
  win over deprecated ones. A temporary address is used only when no stable one exists.
- `EndpointMonitor` polls the system every **5 seconds** and publishes the new endpoint
  when the address changes.

### Telemetry

Receivers measure RTT, packet loss, jitter and bandwidth, and report them on the control
stream.

### Bitrate

The host encodes one stream for every viewer, so the worst viewer's path sets its bitrate.
Once a second the host looks at each viewer's last report and QUIC round trip:

- **Loss** over 2%: the bitrate drops at once by a quarter (by half over 10% loss).
- **A queue**: the round trip well above the least seen on that path in two updates in a row
  drops it by a tenth. A single high round trip only holds it still: on Wi-Fi one spike is
  common and says little.
- After either, it never goes below the preset's minimum and does not rise again for
  10 seconds.
- **A clean path** (under 0.5% loss): the bitrate rises by a tenth every 5 seconds (every
  10 seconds with openh264, which needs an IDR per change), up to the preset's maximum.

This control never lowers the frame rate: it has priority over quality (only an encoder that
cannot keep up lowers it, see the `host` program). Ranges per preset (Mbit/s,
minimum / start / maximum): 720p30 1/3/5, 720p60 2/4/8, 1080p30 2/5/10, 1080p60 3/8/15,
1440p and Native 4/10/18 at 30 fps and 6/14/25 at 60 fps. A fixed bitrate set by the host turns
the adaptation off until the host lets it adapt again or changes the preset.

With a hardware encoder (VA-API or Media Foundation) the stream is H.264 Main with CABAC, which
codes the same picture in about 10% fewer bits than Constrained Baseline; openh264 only codes
Constrained Baseline.

## Build and test

### Install Rust

Install the stable toolchain with [rustup](https://rustup.rs). The minimal profile does not
include the formatter or the linter, so add them:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup component add rustfmt clippy
```

The network engine uses `ring`, which compiles C and assembly code. A C compiler
(for example `gcc` on Fedora or the MSVC build tools on Windows) must be available.
The audio codec builds libopus from source with CMake, so `cmake` must be installed too
(`sudo dnf install cmake` on Fedora; on Windows, the CMake that comes with the Visual Studio
build tools or `winget install Kitware.CMake`).

The software video encoder, openh264, is also built from source, and its SIMD routines need
`nasm` (`sudo dnf install nasm` on Fedora; on Windows `winget install NASM.NASM`, then add
`C:\Program Files\NASM` to the `PATH` or set `NASM` to the full path of `nasm.exe`). Without it
the build still succeeds, with a warning, but openh264 is about three times slower (in a test
with scrolling text, about 40 ms instead of 15 ms per 1080p frame), so a share on the processor
falls to 720p 30. Once nasm is installed, rebuild openh264 so it picks it up:

```bash
cargo clean -p openh264-sys2 -p v6cast-media
```

### Build, test and lint

Run these from the repository root:

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

The hardware features of `v6cast-media` are opt-in and Linux-only (see
[Media pipeline](#media-pipeline) for the system packages they need):

```bash
cargo clippy -p v6cast-media --all-targets --features vaapi,pipewire -- -D warnings
cargo test -p v6cast-media --features vaapi,pipewire
```

### What CI checks

The workflow in `.github/workflows/ci.yml` runs on pushes to `main`, `dev` and `feat/**`,
and on pull requests to `main` and `dev`. It runs on `ubuntu-latest` and `windows-latest`
and executes, in order:

1. `cargo fmt --all --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo test --workspace`
4. a check that openh264 was built with its nasm assembly (both jobs install nasm first)

On Windows it then builds the application and the `view` and `host` programs in release mode
and publishes them as the `v6cast-app-windows`, `v6cast-view-windows` and `v6cast-host-windows`
artifacts of the run, builds `codec_check`
(the Windows encoder and decoder check, see
[Windows hardware acceleration](docs/windows-hardware-acceleration.md#4-codec_check)) as `v6cast-codec-check-windows`, and smoke-runs it on the runner's software transforms, keeping
its log as `codec-check-ci-log` (that run cannot fail the build). Artifacts are kept 14 days.

A second job, `hardware-features`, runs only on `ubuntu-latest`. It installs the VA-API,
GBM, DRM, PipeWire and clang development packages and runs clippy and the tests of
`v6cast-media` with the `vaapi` and `pipewire` features. Tests that need `/dev/dri` skip
themselves on runners without it. It also builds the Linux application, and the `host` and `view`
programs with VA-API and PipeWire, and publishes them as `v6cast-linux`, a tarball that keeps
the executable bits, with the install script, the menu entry and the icons
(see [Application](#application)).

## Media pipeline

The `v6cast-media` crate (Linux and Windows) contains these modules:

- **Presets and scaler** (`scale`): 720p, 1080p, 1440p and Native (capped at 2.5K). The
  source is scaled into the preset's box with its aspect ratio kept, never up and never
  cropped. The maths uses integers only.
- **H.264 abstraction** (`codec`): one encoder and decoder interface with automatic
  backend choice. Hardware (VA-API on Linux, Media Foundation on Windows) is tried first; if
  it is missing or fails while running, the code switches to **openh264** (software,
  Constrained Baseline). Settings are low-latency: no B-frames, one reference frame, IDR every 2 s or on request.
- **VA-API** (`vaapi`, feature `vaapi`): hardware H.264 encode and decode on Linux (AMD
  tested; Intel through its own driver, not tested), built on the vendored `cros-codecs` and
  `cros-libva` crates (see [`vendor/README.md`](vendor/README.md) for the patches and the
  reasons).
- **Media Foundation** (`mf`, Windows): hardware H.264 encode on the main GPU and DXVA decode,
  see [Windows hardware acceleration](docs/windows-hardware-acceleration.md).
- **Renderer** (`render`): a wgpu renderer that draws I420 frames centred, aspect ratio
  kept, on black.
- **Capture** (`capture`): on Linux (feature `pipewire`), a monitor or a window through the
  XDG Desktop Portal (ScreenCast) and PipeWire. On Windows, a monitor through DXGI Desktop
  Duplication (no border) and a window through Windows Graphics Capture (Windows 10 draws a
  yellow border around it; Windows 11 lets v6cast turn it off). Frames are delivered as
  scaled I420 with monotonic timestamps; frames the consumer cannot take are dropped and
  counted.
- **Audio** (`audio`; on Linux with the `pipewire` feature, on Windows through WASAPI): a
  monitor shares the system output (loopback of the default output device), which carries
  v6cast's own sounds and a stream it shows (`AudioCapture::includes_own_output`). A window
  shares only its application's audio when that can be found; otherwise the stream goes on without
  audio and no error is raised. On Windows the window's process and its child processes are
  captured with process loopback, which needs Windows 11 or Windows 10 build 20348 or later
  (not Windows 10 22H2). The whole system's audio can be asked for instead, and
  `AudioCapture::start_auto` chooses by itself: a window's own audio, or the system's where it
  cannot be taken apart (an application that plays nothing stays silent). Audio is encoded
  with Opus (`audio::opus`) in 10 ms frames, and played on the default output device
  (`audio::playback`: a PipeWire stream on Linux, WASAPI shared mode on Windows).

Features:

| Feature | What it adds | Build needs (Linux) |
|---------|--------------|---------------------|
| `vaapi` | VA-API H.264 encode and decode | `libva`, `libgbm`, `libdrm` development files, `clang`, `pkg-config` |
| `pipewire` | Portal screen/window capture, audio capture and playback | `libpipewire-0.3` (0.3.49 or newer) and `libspa-0.2` development files, `clang`, `pkg-config` |

On Debian and Ubuntu the packages are `libva-dev libgbm-dev libdrm-dev libclang-dev clang
pkg-config libpipewire-0.3-dev libspa-0.2-dev`. On Fedora, `libva-devel`, `mesa-libgbm-devel`,
`libdrm-devel`, `clang-devel`, `clang`, `pkgconf-pkg-config` and `pipewire-devel`.

### Hardware encode on Fedora

Stock Fedora Mesa does not provide H.264 VA-API, so without it the host falls back to
openh264, which cannot keep 1080p at 60 fps (the `host` program says so). To use the hardware
encoder on an AMD GPU, enable RPM Fusion (free) and **install**
`mesa-va-drivers-freeworld`. Do not `dnf swap` it for `mesa-va-drivers`: on Fedora 45 that
package no longer exists on its own (the VA-API driver is part of `mesa-dri-drivers`), and the
swap fails with a `mesa-libGL` / `mesa-dri-drivers` conflict. The freeworld driver installs in
`/usr/lib64/dri-freeworld/`, which libva searches by itself; no reboot is needed.

```bash
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
sudo dnf install mesa-va-drivers-freeworld
vainfo | grep -i h264   # should list VAEntrypointEncSlice
```

The freeworld package must match the Fedora Mesa version; right after a Mesa update RPM Fusion
can lag a few days. The build container already includes it.

An Intel GPU does not use Mesa for VA-API: it needs Intel's `intel-media-driver` (iHD), which is
in RPM Fusion **nonfree**. v6cast has not been tested on Intel. An NVIDIA GPU has no VA-API
encoder, so the host uses openh264 there.

```bash
sudo dnf install https://mirrors.rpmfusion.org/nonfree/fedora/rpmfusion-nonfree-release-$(rpm -E %fedora).noarch.rpm
sudo dnf install intel-media-driver
```

### Manual capture test

Automated tests cannot pick a screen, so there is a manual program,
`v6cast-media/examples/capture_portal.rs`. Build it in the container:

```bash
dev/build-manual-tests.sh
```

This writes `target/manual/capture_portal`, `host_pipeline`, `host` and `view`, built with VA-API
and PipeWire. Run the first on the host, in your Wayland session
(it needs only `libpipewire-0.3`, `libstdc++` and glibc, which a normal desktop has):

```bash
target/manual/capture_portal --window --preset 720p --seconds 10
```

The portal shows its own picker. The program writes `first-frame.y4m` and `capture.h264` to
`v6cast-capture/` (or `--out`), and prints the frame rate, dropped frames and whether the
timestamps were strictly increasing. Play the files with `mpv`.

### Host pipeline manual test

`v6cast-runtime/examples/host_pipeline.rs` runs the host video path with real capture: portal
capture, a fixed-rate pacer, the encoder and the system clock. It sends nothing over the
network. `dev/build-manual-tests.sh` builds it together with the capture test. Run it on the
host, in your Wayland session:

```bash
target/manual/host_pipeline                                   # monitor, 1080p60, 10 s
target/manual/host_pipeline --window --seconds 20 --switch 720p:30
```

Options:

- `--monitor` or `--window` (default `--monitor`);
- `--preset 720p|1080p|1440p|native` (default `1080p`) and `--fps 30|60` (default `60`);
- `--seconds N` (default `10`);
- `--switch PRESET:FPS` changes the preset and frame rate halfway through;
- `--software` uses openh264 only;
- `--out DIR` (default `v6cast-host`) receives `host.h264`, playable with `mpv`.

Every second it prints the frames sent, how many were repeats of a still screen, the
keyframes and the bitrate. On a still window the frame rate should stay at the target (with
repeats), a keyframe should arrive about every 2 seconds, and the switch should print a new
stream line.

Known limits:

- On a still screen the preset change only takes effect when the screen next changes,
  because compositors send no frames until then.
- A live change of the capture size on PipeWire has not been validated on a real session yet.

### Status

- Done in code and tested in the container: presets, scaler, codec abstraction, VA-API
  encode and decode, renderer, capture and audio planning.
- Tested live: capture on a Fedora Wayland session through the portal and PipeWire, and the
  VA-API encoder of an AMD GPU through the host, at 1080p60 to a viewer over the internet.
  Windows, NVIDIA, Intel and AMD hardware on Windows is Stage 2B; see
  [Windows hardware acceleration](docs/windows-hardware-acceleration.md).

## Isolated build environment

`dev/Containerfile` builds a Fedora 45 image with the Rust toolchain, the media
libraries (PipeWire, VA-API, ALSA, Vulkan) and the VA-API H.264 driver from RPM Fusion.
Nothing is installed on the host. The image is built with rootless podman.

Build the image (`dev/run.sh` also builds it on first use):

```bash
podman build -t localhost/v6cast-dev:latest -f dev/Containerfile dev
```

Run a command in it:

```bash
dev/run.sh cargo test --workspace
dev/run.sh cargo clippy --workspace --all-targets -- -D warnings
dev/run.sh vainfo
```

`dev/run.sh` mounts the repository at `/work`, passes `/dev/dri` through, and keeps the
cargo registry and build output in named volumes (`v6cast-cargo-home`, `v6cast-target`).
The host's `target/` is not used. It runs without `--privileged` and without sudo.

What the container covers:

- building, unit tests and integration tests;
- VA-API H.264 through `/dev/dri` (`vainfo` lists the H.264 encode entrypoints on an AMD GPU).

What it does not cover:

- PipeWire and XDG portal screen capture need the host's Wayland session. Run the
  compiled binary on the host for manual capture tests.

## Application

`v6cast` is the graphical application (crate `v6cast-ui`), for Linux and Windows. One window
holds a navigation rail (home, share, watch), a sidebar and the main area, in a dark theme. The
text is in English or Portuguese: it starts in the system's language and the `EN`/`PT` button at
the bottom of the rail switches it. The `host` and `view` programs below do the same from a
terminal, with more options.

**Sharing.** The Share screen lists what can be shared in the sidebar: on Linux a monitor or a
window, and the desktop's sharing dialog asks which one at the start; on Windows every monitor
and window, primary monitor first, listed again every 2 seconds (new windows go to the end,
the others keep their place; a minimized window sends nothing until it is restored). A
monitor shows under its model name when it gives one (`AOC 24G2W1G4`; two of one model get
their display number after it), otherwise under its device name (`\\.\DISPLAY1`). Each row shows a small
still picture of the monitor or window, made on the listing thread with GDI (a copy of the
screen, or the window drawn by `PrintWindow`): no capture session, so no yellow border. The
picked source and the monitors get a new one each round, other windows every 6 seconds, within
150 ms a round. A minimized window, or one that draws all black (protected content, some
games), keeps the drawing. The pictures stay in memory. The main area holds the quality (720p, 1080p, 1440p), the frame
rate (30 or 60 fps), the audio (on or off: when on, a monitor sends the whole system's sound
and a window its application's, or the system's where that cannot be taken apart, as on Linux
and on Windows 10 before build 20348; a window whose application plays nothing stays silent)
and the invite card: the token is a new one for each session, or a fixed one
(typed, or made and saved on this computer) so an invite can be used again. The invite is ready
before the start, masked (only `v6cast://` shows: neither the address nor the token), with Show
and Copy, so it can be sent ahead; it holds the address
viewers connect to (the stable global IPv6 address of the active interface). Next to Start
sharing is the UDP port to open, 47600. On Linux the preview shows only once sharing starts:
the desktop's dialog picks the source then. On Windows the picked source is previewed before
the start with a real capture, small (720p box) and slow (10 pictures a second), opened 250 ms
after the pick settles and closed when the screen is left, the window is minimized or sharing
starts (the session's capture waits for it to close). It shows what viewers will get, cursor
included; for a window, Windows 10 draws its yellow border meanwhile. A capture that cannot open
is tried again after 2 seconds, with the drawing shown in between. Start sharing opens the capture, the audio, the
encoder and the network in the background; an error (the dialog closed, the window gone, a
port in use) shows on the screen. While sharing, the header shows the time on air, Copy invite
and Stop, and the screen shows:

- a preview of what is sent, a few frames a second (only while the screen is on view);
- the profile and frame rate sent, the bitrate and its target, the encoder, and the audio (or
  why there is none, for example a window whose application plays no sound);
- the quality and frame rate, changed at once for every viewer; when the encoder cannot keep
  up and the host lowers them, a note says so with a button to go back;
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

**Watching.** The Watch screen takes the host's invite (or its address and token typed apart)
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

**Sounds.** Short sounds mark what happens in a session: one when this computer starts sharing;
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

**Settings.** The gear next to the user's name, under the sidebar, opens the settings over the
window; the close button, `Esc` or a click outside closes them. Under System, **Use hardware
acceleration** (on by default) encodes and decodes the video on the GPU when it can (VA-API on
Linux, Media Foundation on Windows), and on the processor otherwise. Turned off, both run on the
processor (openh264): a way out when the GPU's encoder or decoder misbehaves, at the cost of more
processor time (a host whose encoder cannot keep up lowers the quality by itself, as with any
encoder). The choice is read when a share or a connection starts: a session that runs keeps what
it started with. The window itself is drawn on the GPU either way.

The application remembers what the user picks (language, name, quality, frame rate, audio, the
fixed token if one is set, the viewer's volume, mute and statistics, hardware acceleration) in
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

```bash
cargo run --release -p v6cast-ui
```

The CI builds it as `v6cast-app-windows` (`v6cast.exe`) and inside the `v6cast-linux` tarball
(`v6cast`, with VA-API decoding and PipeWire audio). It needs a GPU the window can draw with
(Vulkan, Metal, DirectX 12 or OpenGL). Built with cargo on Linux, `--features vaapi,pipewire`
adds hardware decoding and the host's audio; without `pipewire` the picture plays silent.

**Installing on Linux.** `./install.sh` in the unpacked tarball (or `packaging/linux/install.sh`
in a clone, after a release build) puts `v6cast` in `~/.local/bin` and in the application menu,
with its icon; `./install.sh --uninstall` removes them and keeps the settings. The desktop takes
the window's icon and its name in the task bar from that menu entry, matched by the window's
app id (`v6cast`): on Wayland a program has no other way to give its window an icon, so without
the install the desktop shows a generic one. `PREFIX=/usr/local` (with `sudo`) installs for every
user.

**Icon.** The mark is a V and a slanted I, "VI" (six), in the theme's colours. Its sources are in
`v6cast-ui/assets/icon`: `generate.py` writes the SVGs, the PNG sizes and the Windows `.ico`
(it needs `resvg`), with a glyph drawn larger for 32 px and below so it still reads at 16 px. The
badge at the top of the rail draws the same mark with the painter. On Windows, the build scripts
of `v6cast-ui` and `v6cast-runtime` put the icon into `v6cast.exe` (with its name and version)
and into `host.exe` and `view.exe`, through the Windows SDK's `rc.exe` (MSVC) or `windres` (GNU);
the window loads it from there at the sizes of the display's scale. On X11 the window gets a
64 px picture.

## Sharing a screen (test programs)

Two programs in `v6cast-runtime/examples` run a real session until the interface exists:

- `host` (Linux with Wayland, and Windows): shares a monitor or a window;
- `view` (Linux and Windows): shows a host's stream in a window.

Both read the group token from `--token` or, better (it then stays out of the shell history),
from the `V6CAST_TOKEN` environment variable. It must be the same secret on every machine, at
least 16 bytes long.

[Command reference](docs/commands.md) lists every option and command of these programs (and of
`codec_check` and the Linux test programs), with examples for Linux and Windows.

### On the Fedora host

Get the programs without a Rust toolchain: download the `v6cast-linux` artifact of the latest
CI run (GitHub, Actions tab) and unpack it (`tar -xzf v6cast-linux.tar.gz`); they need
glibc 2.39 or newer (Fedora 40+). Or build them in the container: `dev/build-manual-tests.sh`
writes `target/manual/host` and `target/manual/view` (only podman is needed on the machine).
Open the UDP port (see [Network setup](#network-setup)), and run in your Wayland session:

```bash
export V6CAST_TOKEN='a long secret shared with the group'
./host --port 47600                     # monitor, 1080p60
./host --window --preset 720p --fps 30  # one window
```

The portal asks what to share. The program then prints the address to give the viewers,
`[2001:db8::1]:47600` for example, every viewer that joins or leaves, every bitrate change
of the adaptive control, and every 5 seconds:

- the frames sent per second against the target, the encoder (`VA-API`, `Media
  Foundation` or `software (openh264)`), the bitrate sent and its target (`auto` or `fixed`);
- the capture pace: frames captured per second, those replaced before a tick could send
  them, frames sent twice (a still screen) and late ticks (the encoder did not keep up);
- what the capture delivers (`portal + PipeWire` on Linux, `Desktop Duplication` or `Windows
  Graphics Capture` on Windows): buffers per second, their kind (`MemFd`, `DmaBuf`...), the
  frame rate negotiated with the compositor (Linux), how many are converted per second
  (on Windows, about 64 for 60 fps: Windows delivers far more, see below), and how long the
  conversion to I420 takes (mean and longest; on Windows it includes the copy from the GPU,
  shown on its own).
  Fewer buffers than the screen draws means the compositor sends fewer; a conversion near
  16 ms or more means v6cast cannot keep 60 fps;
- the audio: Opus packets sent per second, those left out because they were silent, the
  audio bitrate per viewer, packets dropped on a full queue and encoding errors;
- each viewer's round trip, loss and jitter.

Type a line to act on the stream: `720p 30`, `1080p 60`, `1440p 60` or `native 30` change the
preset and frame rate for everyone; `bitrate 15` fixes the bitrate at 15 Mbit/s and
`bitrate auto` lets it adapt again; `k` sends a keyframe; `q` (or Ctrl+C) stops.

Options: `--bitrate MBIT` starts with a fixed bitrate, `--baseline` codes Constrained Baseline
instead of Main on a hardware encoder (if a viewer cannot decode Main), `--keyframe-interval
SECONDS` sets the periodic IDR (2 s by default, 1 to 10 s), `--software` uses openh264 only.

**A slow encoder lowers the profile.** When the encoder takes longer than a frame period on
average over 5 seconds (openh264 at 1080p60 and above), the host first goes from 60 to 30 fps,
keeping the size, which halves the encoder's work and keeps text sharp. Only if the encoder
still does not keep up at 30 fps does it lower the preset one step at a time (native and 1440p
to 1080p, then 720p), so 1080p 30 comes before 720p 30. It prints each step with the encode
time and the command to go back (`1080p 60`); it never raises the profile again by itself, and
at 720p 30 it only reports that the encoder does not keep up. `--fixed-profile` keeps the preset
and frame rate chosen.

**Audio.** The host sends audio with the video, encoded with Opus at 128 kbit/s in 10 ms frames;
the video's bitrate ceiling is lowered by as much. A monitor sends the whole system's audio
(what the default output device plays). A window sends only its application's audio, and on
Linux the portal does not say which application owns the window: name it with
`--audio-app firefox` (its PipeWire application name, id or binary). Its streams are looked up
once, when the host starts, so start its sound first. Without `--audio-app`, or when the
application plays nothing, the window is sent without audio and the host says why;
`--system-audio` sends the whole system's audio instead, and `--no-audio` sends none. Every
viewer is told what audio comes, or why none does, when it joins, and plays it (see the viewer
below).

The host and the viewers must come from the same version: the control protocol changed with the
audio (version 2) and with proofs of the token instead of the token (version 4, ALPN
`v6cast/2`). A viewer of another build is refused, and the window says that the versions differ.

**Smooth motion needs the host's screen at 60 Hz** (or 120 Hz) when sending 60 fps. At 75 Hz,
for example, the compositor draws 75 frames a second and v6cast sends 60, so one frame in five
is skipped and fast motion stutters; the capture line shows it as about 15 frames replaced a
second. v6cast sends 30 or 60 fps only.

### On a Windows host

Download `host.exe` from the `v6cast-host-windows` artifact of the latest CI run (GitHub,
Actions tab), or build it with `cargo build --release -p v6cast-runtime --example host`. Open
the UDP port in the Windows firewall (see [Network setup](#network-setup)), then, in
PowerShell:

```powershell
$env:V6CAST_TOKEN = 'a long secret shared with the group'
.\host.exe --port 47600                        # the primary monitor, 1080p60
.\host.exe --list-sources                      # numbered monitors and windows
.\host.exe --source 2                          # the second entry of the list
.\host.exe --source "firefox" --preset 720p    # the window whose title contains "firefox"
```

Windows has no sharing dialog like the Linux portal: without `--source` the host shares the
primary monitor. A monitor is captured with Desktop Duplication, which draws nothing on the
screen; a window with Windows Graphics Capture, around which Windows 10 draws a yellow border
(Windows 11 lets v6cast turn it off). A rotated monitor, or one Desktop Duplication cannot
open, falls back to Windows Graphics Capture, and the host says so. The picture is black while
Windows shows a UAC prompt or the lock screen, and for video protected against copying; a
minimized window sends nothing until it is restored. A shared window that closes, or that its
application hides for more than 1.5 seconds (closed to the tray; File Explorer keeps closed
windows, cloaked), ends the sharing. Windows
sends a frame for every screen
update and pointer move, often over 200 a second; the host reads and converts only the newest
image when a frame is due, so the capture costs CPU for the frames it sends. The host encodes
with the main GPU's Media Foundation encoder, or openh264 if there is none.

A monitor sends the whole system's audio. A window sends its own application's audio (its process
and the processes it started) on Windows 11 and on Windows 10 build 20348 or later; on
Windows 10 22H2 and older it is sent without audio unless `--system-audio` asks for the whole
system's. `--no-audio` sends none.

The rest works as on Linux: the same lines every 5 seconds, the same commands.

### On the Windows viewer

Download `view.exe` from the `v6cast-view-windows` artifact of the latest CI run (GitHub,
Actions tab), or build it with `cargo build --release -p v6cast-runtime --example view`. Then,
in PowerShell:

```powershell
$env:V6CAST_TOKEN = 'a long secret shared with the group'
.\view.exe --test-pattern            # first: checks the window and the GPU, no network
.\view.exe '[2001:db8::1]:47600'     # the address the host printed
```

A viewer needs no inbound firewall rule: it opens the connection. On Linux, `./view ADDRESS`
works the same way.

On Windows the viewer decodes with the GPU through Media Foundation (DXVA on the GPU of the main
display, or the first real GPU); the terminal prints which one before connecting, and the title
shows `Media Foundation` while it is in use. Streams below 320x192, a GPU that refuses DXVA or a
decoding error switch it to openh264 (the title then shows `software (openh264)`); `--software`
uses openh264 from the start.

In the window: `F11` or `F` toggles full screen, `Esc` leaves full screen or quits, `1` to `4`
ask the host for 720p, 1080p, 1440p or native and `R` for the other frame rate (the host
decides: it sees the request and can type it). The title shows the stream size, the frames
shown per second, the round trip, the bitrate and the decoder; the terminal adds the losses
and keyframe requests every 5 seconds, and the pace: the interval between pictures as they
arrive and as they are shown (mean, spread, worst), the display's refresh rate, and how long
each frame took to decode (mean, longest, longest keyframe) with the frame sizes. 60 fps
cannot show evenly on a 144 Hz display (each picture stays 2 or 3 refreshes); a variable
refresh rate (G-SYNC, FreeSync) or 120 Hz fixes that.

The viewer plays the host's audio on the default output device, 40 ms behind to absorb the
network's jitter, so it comes after the pictures, which are shown as soon as they are decoded.
`M` mutes and unmutes it, `--mute` starts muted, and `--no-audio` does not open the
sound device. When the host runs on the same machine, the viewer starts muted: the host's capture
of the system's audio would take the viewer's sound and send it back, an echo that grows. Unmute
with `M` when the host shares a window's own audio, or with headphones on a machine whose host
captures the speakers only. Every 5 seconds the terminal adds the audio: frames played,
concealed (lost), skipped, late, the times it ran dry (also when the host's sound pauses: a
silent host sends next to nothing), the audio buffered and the playback rate correction, in parts per
million, that keeps the delay steady although the two sound cards' clocks differ. A second line
gives how far the sound lags the pictures (`sound after picture: +45 ms ±3 (+40 to +52)`),
measured at each new picture shown: the host stamps sound and pictures on one clock, and the sound
device reports how long its samples take to be heard. The display's own delay (a refresh or two
between drawing a picture and seeing it) is not counted, so the real lag is that much smaller.
Broadcast guidelines put sound lagging the picture by up to about 60 ms as unnoticeable, and over
125 ms as noticeable.

To check the sync end to end, play an audio–video sync test video on the host (a flash with a beep
every second; search for "audio video sync test") and watch it in the viewer: the flash and the
beep should seem to come together, and the line above should stay well under 100 ms. For a
number that covers everything (the host's capture, the network, the display), film the viewer's
screen and speaker with a phone in slow motion and count the frames between a flash and its beep
(at 240 fps a frame is about 4 ms).

What to check on a first test: the picture appears within a second or two of connecting; the
frame rate in the title stays at the host's (30 or 60); a preset change on the host shows a
new `stream:` line on both sides and the picture goes on; closing the host ends the viewer
with `HostClosed`.

## Network setup

v6cast does not pick a port for you. The server is started with a bind address such as
`[::]:PORT`, where `PORT` is a UDP port you choose. Use the same port in the firewall rules
below. The commands are examples; check them against your own setup before running them.

### Fedora (firewalld)

Open the UDP port in the zone that your network uses:

```bash
sudo firewall-cmd --get-default-zone
sudo firewall-cmd --permanent --add-port=PORT/udp
sudo firewall-cmd --reload
sudo firewall-cmd --list-ports
```

firewalld applies the rule to IPv4 and IPv6 traffic in the zone, so no IPv6-specific
option is needed. Check that the zone is the one your active connection uses
(`firewall-cmd --get-active-zones`).

### Windows Defender Firewall

Run PowerShell as administrator. Allow the v6cast program, or the UDP port:

```powershell
New-NetFirewallRule -DisplayName "v6cast (UDP PORT)" -Direction Inbound `
  -Protocol UDP -LocalPort PORT -Profile Private -Action Allow

# Or allow one program (the path is an example; use where you saved host.exe):
New-NetFirewallRule -DisplayName "v6cast host" -Direction Inbound `
  -Program "C:\path\to\host.exe" -Protocol UDP -Profile Private -Action Allow
```

Use the `Private` profile for home networks. Only use `Public` if you understand the risk.

If a viewer still cannot connect (it reports that the host did not answer):

- **A block rule for `host.exe`.** The first time `host.exe` listens, Windows asks whether to
  allow it. Closing or cancelling that prompt creates an inbound rule that blocks the program,
  and a block rule wins over any allow rule. List the rules and remove a `Block` one named
  `host.exe` (as administrator):

  ```powershell
  Get-NetFirewallRule -Direction Inbound | Where-Object { $_.DisplayName -like "*host*" -or $_.DisplayName -like "v6cast*" } | Format-Table DisplayName, Enabled, Action, Profile
  Remove-NetFirewallRule -DisplayName "host.exe"
  ```

- **The network is marked Public.** A rule with `-Profile Private` does not apply then. Check
  with `Get-NetConnectionProfile` (`NetworkCategory`), and either mark the network private
  (`Set-NetConnectionProfile -InterfaceAlias "Ethernet" -NetworkCategory Private`, with the
  alias that command showed) or create the rule with `-Profile Any`.
- **A test on the host itself.** `view.exe '[::1]:47600'` on the host's machine checks the host
  and the token without the network. If that works and a remote viewer does not, look at the
  router (below).
- **Ping is not a test.** Windows answers no IPv6 ping by default, and a router may let ping
  through while it blocks UDP. To make ping answer, allow ICMPv6 echo (as administrator):
  `New-NetFirewallRule -DisplayName "v6cast ping (ICMPv6 echo)" -Direction Inbound -Protocol ICMPv6 -IcmpType 128 -Profile Any -Action Allow`.

### Router (IPv6 inbound)

Viewers reach the host only if the router forwards inbound UDP to the host's global IPv6
address. Many routers block inbound IPv6 by default. In the router's firewall settings:

1. Find the host's global address, which `v6cast` publishes (or `ip -6 addr` on Linux,
   `ipconfig` on Windows, look for the address that is not `fe80::` or `fd…`/`fc…`).
2. Add an inbound rule that allows UDP `PORT` to that address.

The menu names depend on the router ("IPv6 firewall", "IPv6 security", "IPv6 pinhole",
"allow inbound IPv6 connections"), so follow its own documentation. Some routers supplied by an
internet provider offer no such setting; the provider can open it, or the modem can be put in
bridge mode behind a router of your own. This is the usual cause when a viewer on the same
machine connects and one on another network does not. A viewer needs nothing of this: it opens
the connection.

### IPv4 (a VPN or a local network)

Over the internet v6cast connects over IPv6: IPv4 goes through the router's NAT, often the
provider's CGNAT too, and does not reach a host without port forwarding. Where the viewer's
network has no IPv6, both computers can join an IPv4 VPN that puts them on one network (Radmin
VPN, Hamachi), or be on the same local network, and the invite carries the host's IPv4 address
on it:

```text
v6cast://26.1.2.3:47600#Abcd-2345-Efgh-6789-Jkmn
```

The host listens on IPv4 as well, on the same port. The invite holds the public IPv6 address by
default; the **Address** list on the invite card picks another of this computer's addresses
instead, each named by its network adapter (the VPN's adapter for Radmin or Hamachi). The choice
is kept for the next sessions while that address is there, and falls back to the public IPv6
address when it is gone. A host typed by hand takes `26.1.2.3` or `26.1.2.3:47600`. The firewall
rules above cover IPv4 too (Windows, firewalld). A VPN that hands out IPv6 addresses (Tailscale,
ZeroTier) works as well: its address shows in the list as a private IPv6 address.

## Known limits

- **A host impostor can test guesses of the token.** The client accepts any certificate, so a
  computer that answers at the host's address (or an active man-in-the-middle) gets the client's
  proof of the token. The proof does not carry the token, and the client refuses that computer,
  but it can test guesses against the proof offline. A generated token (about 116 random bits)
  cannot be guessed; a fixed token typed by hand should be long and random too.
- **The system's audio carries v6cast's own sounds.** The loopback of the output device
  takes everything the computer plays, so a host that shares the system's audio sends its own
  join, leave and start sounds to its viewers. A stream watched on that computer would go out
  too, so it is muted while the share runs. PipeWire's loopback cannot leave one program out;
  Windows' process loopback can, but then also drops audio of the communications category,
  such as the other side of a call.
- **Discovery polls every 5 seconds.** A change of address is published up to 5 seconds
  late.
- **No overlay fallback.** If IPv6 is not reachable end to end, v6cast does not connect.
  There is no relay or alternative transport.
- **The Windows host is tested on one machine only.** It works with a viewer on the same
  machine (Desktop Duplication, NVIDIA's encoder, DXVA decoding); a viewer on another network
  is still to be tested. Only the main GPU's encoder is used: NVIDIA's did not start on a GPU
  that drives no display. A captured window shows a yellow border on
  Windows 10. See [Windows hardware acceleration](docs/windows-hardware-acceleration.md).
- **The application is not yet tested end to end.** Watching and sharing from the `v6cast`
  window are not yet tested by hand between two machines (the CI machines have no IPv6 between
  two programs). The Share screen's thumbnails are drawings, not pictures of the sources yet;
  it has no fixed bitrate and no keyframe button (the `host` program has them). On Linux it
  sends the whole system's audio or none, for a window too: a window is not tied to its
  application there (`host --audio-app` names it by hand). On Windows a release build has no console, so an error at start (no GPU for the window) is not
  shown. Audio captured on a Windows host is not yet tested by hand. A Windows viewer needs
  no inbound firewall rule; a Windows host does.
- **A lost frame stops the picture for up to half a second.** After a gap in the video the
  viewer shows nothing new until the next keyframe, which it asks for at once; the host sends
  keyframes no closer than 500 ms apart, so the picture can stand still for up to about half a
  second. It happens only when packets are lost: in a test of several minutes over the
  internet none were. Intra refresh (each frame refreshing a strip of the picture instead of
  whole keyframes) would let the picture recover by itself.
- **Keyframes are slow to decode on Windows.** On an RTX 3060 the viewer took about 36 ms for a
  keyframe against 9 ms on average (the decoder copies each picture back to system memory, see
  [Windows hardware acceleration](docs/windows-hardware-acceleration.md)). At 60 fps one
  picture per keyframe then stays on screen two or three refreshes longer (the worst gap
  between pictures was 55 to 70 ms against 17 ms on average): a slight hitch every 2 s, the
  keyframe period, rarely visible. `--keyframe-interval 4` on the host makes it half as
  frequent.
- **A lowered profile stays lowered.** When the encoder cannot keep the frame rate, the host
  lowers the frame rate (then the preset) but does not raise it again when the encoder would
  have room; the host types the profile to go back.

## Development

The workspace uses Conventional Commits. Work happens on `feat/*` branches (and `fix/*`,
`docs/*`, `chore/*`), with pull requests into `dev`. CI runs on pushes to `feat/**` and on every
pull request.

## Licence

See [LICENSE](LICENSE). Third-party components, including the vendored crates and their
license files, are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
