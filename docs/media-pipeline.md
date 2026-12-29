# Media pipeline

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
  `cros-libva` crates (see [`vendor/README.md`](../vendor/README.md) for the patches and the
  reasons).
- **Media Foundation** (`mf`, Windows): hardware H.264 encode on the main GPU and DXVA decode,
  see [Windows hardware acceleration](windows-hardware-acceleration.md).
- **Renderer** (`render`): a wgpu renderer that draws I420 frames centred, aspect ratio
  kept, on black.
- **Capture** (`capture`): on Linux (feature `pipewire`), a monitor or a window through the
  XDG Desktop Portal (ScreenCast) and PipeWire. On Windows, a monitor through DXGI Desktop
  Duplication (no border) and a window through Windows Graphics Capture (Windows 10 draws a
  yellow border around it; Windows 11 lets v6cast turn it off). On Windows 11 24H2 and later
  Windows Graphics Capture is asked for frames as often as every 1 ms: with Windows' default
  interval, a window playing a 60 fps video on a 75 Hz monitor came at about 37 frames a second.
  The capture paces frames to the stream's rate itself. Frames are delivered as
  scaled I420 with monotonic timestamps; frames the consumer cannot take are dropped and
  counted.
- **Audio** (`audio`; on Linux with the `pipewire` feature, on Windows through WASAPI): a
  monitor shares the system output (loopback of the default output device), which carries
  v6cast's own sounds and a stream it shows (`AudioCapture::includes_own_output`). A window
  shares only its application's audio when that can be found; otherwise the stream goes on without
  audio and no error is raised. On Windows the window's process and its child processes are
  captured with process loopback, which needs Windows 11 or Windows 10 version 2004 (build
  19041) or later. Microsoft documents it from build 20348, but OBS Studio uses it from 19041
  too, so Windows 10 22H2 is tried. The whole system's audio can be asked for instead, and
  `AudioCapture::start_auto` chooses by itself: a window's own audio, or the system's where it
  cannot be taken apart or Windows refuses process loopback (an application that plays nothing
  stays silent). Audio is encoded with Opus (`audio::opus`) in 10 ms frames, and played on the
  default output device (`audio::playback`: a PipeWire stream on Linux, WASAPI shared mode on
  Windows).

## Features

| Feature | What it adds | Build needs (Linux) |
|---------|--------------|---------------------|
| `vaapi` | VA-API H.264 encode and decode | `libva`, `libgbm`, `libdrm` development files, `clang`, `pkg-config` |
| `pipewire` | Portal screen/window capture, audio capture and playback | `libpipewire-0.3` (0.3.49 or newer) and `libspa-0.2` development files, `clang`, `pkg-config` |

On Debian and Ubuntu the packages are `libva-dev libgbm-dev libdrm-dev libclang-dev clang
pkg-config libpipewire-0.3-dev libspa-0.2-dev`. On Fedora, `libva-devel`, `mesa-libgbm-devel`,
`libdrm-devel`, `clang-devel`, `clang`, `pkgconf-pkg-config` and `pipewire-devel`.

## Software encoding (openh264)

openh264 is the fallback on every platform, and what runs when **Use hardware acceleration** is
turned off in the [settings](application.md#settings). It codes Constrained Baseline in screen
content mode, on one core: the picture is not split in slices, so more cores do not help (in a
test, four slices were no faster in this mode).

- **It needs its SIMD routines.** openh264 builds its assembly only when `nasm` is on the PATH
  at build time, and otherwise leaves it out without an error. It is then about three times
  slower (in a test with scrolling text, about 40 ms against 15 ms per 1080p frame). The build
  warns when `nasm` is missing, and the CI checks that the assembly was built. See
  [Development](development.md#install-the-tools) for how to install it.
- **A slow encoder lowers the profile.** When the encoder keeps taking longer than a frame
  period, the host goes from 60 to 30 fps first and lowers the preset only if that is not enough
  (1080p 60, 1080p 30, then 720p 30), as the [`host` program](test-programs.md) describes. The
  single busy core is why the processor's total use can look low while the encoder is at its
  limit. The time a frame takes is averaged over windows of 5 seconds, and the last six (30 s)
  decide, so that a peak in a game does not cost a minute at a lower quality:

  | Average encode, of the frame period | 60 to 30 fps after | Smaller preset (at 30 fps) after |
  |---|---|---|
  | over 200 % | 1 window | 1 window |
  | over 150 % | 2 windows of 6 | 1 window |
  | over 120 % | 4 windows of 6 | 2 windows of 6 |
  | over 105 % | 4 windows of 6 | 4 windows of 6 |

  A late frame is sent as soon as the encoder is free, so a little over the period few frames are
  lost (about 57 of 60 fps at 104 %), and up to twice the period no gap between frames is longer
  than at 30 fps. An encoder that stays over the period is lowered even so: it would keep a core,
  or the GPU's encoder, busy all the time, next to a game that needs it.
- **And raises it back.** The steps lowered come back one at a time, last first, up to the
  profile the host chose, once the encoder has room for the step above. The room is predicted
  from the frames with something new on screen (repeats of a still screen say nothing): a
  frame one step up takes its time now times the ratio of the pixels. openh264 follows that
  closely for a frame rate step (within 13 % in measurements) and less for a size step (up to
  45 % over), so a rate step needs the prediction within 75 % of the new frame period and a size
  step within 60 %; at most 10 % of the new frames may be predicted over the period (fast games
  have frames that cost several times the others). Four windows in a row must show
  room, at least a minute after the last change, and a raise lowered again within 3 minutes
  makes the next one wait four times longer (1, 4, then 10 minutes). The values come from a
  simulation of sessions, games included, on measured encode times; see `v6cast-runtime/src/encoder_load.rs`.

## Hardware encode on Fedora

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

## Manual capture test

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

## Host pipeline manual test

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
