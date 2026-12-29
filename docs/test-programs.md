# The host and view programs

Two programs in `v6cast-runtime/examples` run a real session from a terminal, with more options
and more numbers than [the application](application.md) shows:

- `host` (Linux with Wayland, and Windows): shares a monitor or a window;
- `view` (Linux and Windows): shows a host's stream in a window.

Both read the group token from `--token` or, better (it then stays out of the shell history),
from the `V6CAST_TOKEN` environment variable. It must be the same secret on every machine, at
least 16 bytes long.

[Command reference](commands.md) lists every option and command of these programs (and of
`codec_check` and the Linux test programs), with examples for Linux and Windows.

## On the Fedora host

Get the programs without a Rust toolchain: download the `v6cast-linux` artifact of the latest
CI run (GitHub, Actions tab) and unpack it (`tar -xzf v6cast-linux.tar.gz`); they need
glibc 2.39 or newer (Fedora 40+). Or build them in the container: `dev/build-manual-tests.sh`
writes `target/manual/host` and `target/manual/view` (only podman is needed on the machine).
Open the UDP port (see [Network setup](network-setup.md)), and run in your Wayland session:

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
- the encoder's time per frame, for new frames and for repeats of a still screen: the upload
  (and, on Windows, the wait to write the input texture), the encoder itself and the hand-over.
  On Windows it also shows how long `Sleep(1)` lasts: about 1 ms while a hardware encoder runs
  (see [Windows hardware acceleration](windows-hardware-acceleration.md#3-the-media-foundation-backend));
- the audio: Opus packets sent per second, those left out because they were silent, the
  audio bitrate per viewer, packets dropped on a full queue and encoding errors;
- each viewer's round trip, loss and jitter.

Type a line to act on the stream: `720p 30`, `1080p 60`, `1440p 60` or `native 30` change the
preset and frame rate for everyone; `bitrate 15` fixes the bitrate at 15 Mbit/s and
`bitrate auto` lets it adapt again; `k` sends a keyframe; `q` (or Ctrl+C) stops.

Options: `--bitrate MBIT` starts with a fixed bitrate, `--baseline` codes Constrained Baseline
instead of Main on a hardware encoder (if a viewer cannot decode Main), `--keyframe-interval
SECONDS` sets the periodic IDR (2 s by default, 1 to 10 s), `--software` uses openh264 only.

**A slow encoder lowers the profile.** When the encoder keeps taking longer than a frame period
(openh264 at 1080p60 and above, or next to a heavy game), for 5 seconds when it is far behind and
20 when it is a little, the host first goes from 60 to 30 fps,
keeping the size, which halves the encoder's work and keeps text sharp. Only if the encoder
still does not keep up at 30 fps does it lower the preset one step at a time (native and 1440p
to 1080p, then 720p), so 1080p 30 comes before 720p 30. It prints each step with the encode
time and the command to go back now (`1080p 60`); at 720p 30 it only reports that the encoder
does not keep up. Once the encoder has room again it raises the steps back, one at a time, up
to the profile chosen, and prints each with the time a new frame took and the time predicted
for the step above; see [Media pipeline](media-pipeline.md) for when. Typing a profile makes it
the one to come back to. `--fixed-profile` keeps the preset and frame rate chosen: nothing is
lowered or raised.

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

## On a Windows host

Download `host.exe` from the `v6cast-host-windows` artifact of the latest CI run (GitHub,
Actions tab), or build it with `cargo build --release -p v6cast-runtime --example host`. Open
the UDP port in the Windows firewall (see [Network setup](network-setup.md)), then, in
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
and the processes it started) on Windows 11 and on Windows 10 version 2004 or later; on older
Windows 10, or where Windows refuses it, it is sent without audio (the host prints why) unless
`--system-audio` asks for the whole system's. `--no-audio` sends none.

The rest works as on Linux: the same lines every 5 seconds, the same commands.

## On the Windows viewer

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
each frame took to decode (mean, longest, longest keyframe) with the frame sizes and, on Windows,
how long `Sleep(1)` lasts (about 1 ms with the DXVA decoder, about 15 ms with openh264). A `decoder:`
line counts the frames given to the decoder, the pictures it gave back, the frames that gave no
picture in their own call (their picture comes with the next frame's and is dropped, so the frame
rate shown falls), the frames skipped after a decoding error, and the frames the decode queue had
no room for. When frames gave no picture, a second line counts the frames by shape (their NAL unit
types in order, `5x4` for four IDR slices, `n` after a unit that is not a reference) with how many of
each gave no picture. 60 fps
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
