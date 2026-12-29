# Windows hardware acceleration (Stage 2B)

This page records the state of the Windows hardware H.264 work, so that anyone reading the
repository knows what exists, what does not, and what is needed to continue.

## 1. Status

Stage 2B is **done in code**. A Media Foundation backend (`v6cast_media::mf`) was measured on
real GPUs with `codec_check` (below) before it was wired into the programs, in this order:
hardware decode in the viewer, then hardware encode, then Windows capture (Desktop Duplication
and Windows Graphics Capture). The Windows host runs with a viewer on the same machine and on another network.

- **Decode: in use.** On Windows, `open_decoder` gives the viewer Microsoft's H.264 decoder with
  DXVA on the first real GPU in DXGI order (the GPU of the main display comes first; Microsoft's
  Basic Render Driver is never used). It is opened at the first SPS of 320x192 or larger; smaller
  streams, a GPU that refuses DXVA and any decoding error go to openh264, as on VA-API. Pictures
  are copied to system memory and drawn by the same wgpu renderer as before.
- **Encode: in the encoder selection, used by the Windows host.** On Windows, `open_encoder` opens the
  first hardware H.264 encoder MFT of the same GPU (the main display's), fed from Direct3D 11
  textures that the backend fills (system memory if the encoder refuses them), Main with CABAC
  by default and Baseline on request. A missing encoder, one that does not open and any encoding
  error go to openh264, as on VA-API. No minimum size: AMD's and NVIDIA's encoders passed down
  to 176x144. Other GPUs are not tried: NVIDIA's encoder did not start on a GTX 1060 that drives
  no display next to an AMD primary. `codec_check` runs this choice as its "automatic choice"
  case.
- **Capture: in use by the Windows host.** Measured with `codec_check` on Windows 10 (GTX 1060),
  and run in the host with a viewer on the same machine. `ScreenCapture` captures a monitor with
  DXGI Desktop Duplication, on a Direct3D 11 device of the GPU that drives it, and draws the
  pointer in itself; Windows draws nothing on the screen. A window, a rotated monitor and a
  monitor Desktop Duplication cannot open go to Windows Graphics Capture, which shows a yellow
  border on Windows 10 (Windows 11 lets the capture turn it off). Either way the BGRA texture is
  copied to memory and converted to I420 on the CPU, as on Linux, so the GPU that draws the
  monitor does not have to be the encoder's. The `host` program picks the source with
  `--source` (number or window title, see `--list-sources`); the primary monitor by default.
  Windows sends a frame for every screen update and every pointer move (over 200 a second while
  the mouse moves, on a 90 Hz monitor), so the host limits the capture to its frame rate: each
  new image is still copied on the GPU, but only the newest is read into memory and converted
  when a frame is due, about 64 a second for 60 fps.

Testers lined up: an AMD Radeon RX 9060 XT and an NVIDIA GeForce GTX 1060 6GB in one PC, and an
NVIDIA GeForce RTX 3060.

## 2. What works today

- **Windows decoding with DXVA** (Media Foundation), in the viewer, with openh264 as fallback.
- **Windows hardware encoding** (Media Foundation) chosen by `open_encoder`, with openh264 as
  fallback; checked with `codec_check`, used by the Windows host.
- **Windows capture** in the host: Desktop Duplication for a monitor, Windows Graphics Capture
  for a window, limited to the stream's frame rate; `codec_check` captures the primary monitor
  with both.
- **Linux with VA-API**, behind the opt-in `vaapi` feature of `v6cast-media`. Tested on an AMD
  GPU, in the container and live on Fedora (1080p60 to a viewer over the internet); Intel's
  driver is not tested. See the [media pipeline](media-pipeline.md).
- **Software H.264 with openh264** on all platforms, including Windows. It is built from the
  bundled source and is the automatic fallback whenever a hardware backend is missing or fails.
- The Windows build compiles and runs the unit tests in CI (`windows-latest`).

## 3. The Media Foundation backend

`v6cast_media::mf` (Windows only, the one module of the crate with `unsafe` code):

- **Inventory**: the DXGI adapters (name, PCI ids, driver version, VRAM, monitors) and the H.264
  encoder and decoder transforms (MFTs) of each adapter (`MFTEnum2` with the adapter LUID), plus
  Microsoft's software transforms.
- **`MfEncoder`**: a hardware encoder MFT of a chosen adapter (or Microsoft's software one),
  driven asynchronously, fed NV12 from system memory, from system memory with a Direct3D 11
  device manager, or from Direct3D 11 textures. CBR, low-latency mode, no B-frames, Main (CABAC
  asked) or Baseline, IDR on request (never two in a row, as on VA-API), bitrate change while
  running. The SPS/PPS are put in front of an IDR when the encoder leaves them out.
- **Timer period**: while a hardware encoder or a DXVA decoder is open the process asks Windows
  for a 1 ms timer period, kept while it has no visible window (Windows 11 may otherwise ignore
  the request for a console program or a minimized or covered app; Windows 10 always honours
  it). With the default 15.6 ms period, AMD's encoder (RX 9060 XT, Windows 11) took about 30 ms
  a frame instead of about 7 ms, so 1080p60 fell to 32 fps. The period is the whole process's,
  so in the viewer it also paces the window. Watching a 1080p60 stream through the DXVA decoder
  with the system's period, the pictures were shown with a 3 to 6 ms spread and a gap of 70 to
  95 ms every few seconds (2 to 3 ms and about 27 ms with 1 ms), and decoding took 6 to 12 ms a
  frame for stretches of several seconds instead of 4.5 ms. Decoding with openh264
  (`--software`) keeps the system's period: it keeps up (5 to 12 ms a frame, no frame lost) and
  its pictures show with the same gaps. `V6CAST_SYSTEM_TIMER=1` keeps the system's period, to
  compare.
- **`MfDecoder`**: Microsoft's H.264 decoder MFT, with DXVA on a chosen adapter or in software,
  low-latency mode, NV12 read back and cropped to the SPS size. The decoder finds where a picture
  ends in the byte stream itself: after a frame that ends in filler data (which AMD's encoder adds
  in CBR mode) it sometimes held the picture until the next frame came, which then dropped it, so
  a 60 fps stream from the RX 9060 XT showed about 45 to 50 fps. When a frame gives no picture
  the decoder is sent an access unit delimiter, which starts the next access unit and brings the
  picture out at once (all 7506 pictures of a 2-minute 1080p60 test, 16.7 ms apart). Waiting
  does not bring the picture, and draining the decoder ends the stream (it then drops P frames
  up to the next IDR).
- Not done: no direct NVENC/AMF/Quick Sync SDKs (Media Foundation reaches the same hardware
  through the vendors' MFTs). Capture is in `v6cast_media::capture` (its Windows part also uses
  `unsafe` code).

## 4. codec_check

`codec_check.exe` (built by CI as the `v6cast-codec-check-windows` artifact) measures every
encoder and decoder of the machine and writes `codec_check-<date>-<time>.log` in the current
directory. Each case runs in its own process, so a driver crash or hang fails only that case.
The log holds no user or computer name.

- System: Windows version and build, CPU, memory; every GPU with its driver version and the
  monitors it drives.
- Inventory: every H.264 encoder and decoder MFT, per GPU, with its input and output formats.
- Encoders, per hardware MFT: which input mode works and is fastest; then 720p, 1080p and
  1440p at 30 and 60 fps in Main and Baseline, each checked for: encode time against the frame
  time, frames held inside the encoder, bitrate against the target and after a change while
  running, periodic and requested IDRs (and never two in a row), profile and entropy coding
  (CABAC for Main), no B-frames, SPS on every IDR and the right SPS size, decoding by openh264
  and PSNR against the source. Edge cases: a new encoder at a new size, a 250 ms keyframe
  period, 1366x768, 320x192 and 176x144 (skip the last two with `--no-small`).
- The automatic choice: the encoder `open_encoder` picks, as the programs open it, through the
  same checks at 1080p30 Main (openh264's known limits count as information when no hardware
  encoder is chosen).
- Microsoft's software encoder and openh264, for comparison.
- Decoders (DXVA on each GPU, Microsoft's software decoder, openh264) on the streams made above,
  including across GPUs (AMD-encoded on NVIDIA and the reverse) and a resolution change: errors,
  pictures identical to openh264's, delay, decode time, and whether the GPU really decoded.
- When openh264 cannot decode an encoder's stream: the stream's SPS (with VUI), PPS, reference
  handling (frame_num steps, long-term references, memory management operations, list
  modifications), slices per frame and the NAL units of the first and the failing frames, with
  openh264's decoder state for each; the same stream through Microsoft's decoder (software and
  DXVA on the same GPU); and the stream itself, saved next to the log as
  `codec_check-<date>-<time>-<encoder>-<mode>.h264`, to be sent with it. When no input mode
  works, one more probe in Baseline (CAVLC) narrows it down.
- The lowest-quality frames of each encode (frame, PSNR, IDR or not, size), and for the
  Media Foundation decoders the part of the decode time spent copying pictures to system memory.
- Screen capture: the primary monitor for 3 s with Desktop Duplication, then with Windows
  Graphics Capture (its yellow border shows meanwhile on Windows 10): whether each starts,
  frames received, captured size against the monitor's mode, the time to copy each image from
  the GPU and convert it, frames converted against frames Windows delivered under the host's
  60 fps limit, the share of a CPU core the capture thread uses, and whether the picture is
  black. Move the mouse or play a video
  meanwhile; Windows sends a frame only when something changes. Only the monitor's device name
  (`\\.\DISPLAY1`) reaches the log, never a window title.
- Audio: the system's audio for 4 s, as the host takes it for a monitor (WASAPI loopback of the
  default output device), through the Opus encoder: whether it opens, seconds of audio received
  and the peak level, timestamps always moving forward, and Opus frames, bitrate and encode
  time. Then whether a window's own audio can be taken: process loopback of `codec_check`
  itself, which then plays a quiet 440 Hz beep for 1.5 s and checks that the beep comes back
  through the loopback (a stream that opens but brings silence fails). It is tried from Windows
  10 version 2004 (build 19041); Microsoft documents it from build 20348, but OBS Studio uses it
  from 19041 too. Keep some sound playing during the system audio part; a loopback sends nothing
  while the device is quiet. No device or application name reaches the log.
- A second DXGI entry for the same card, or a transform listed twice, is checked only once.
- A summary of every check (OK, WARN, FAIL, INFO) and a verdict per encoder, decoder, capture
  method and audio.

Run it from a folder you can write to, with no other GPU-heavy program open:

```
codec_check.exe           (full run, about 5 minutes)
codec_check.exe --quick   (1080p60 only, about a minute)
```

## 5. Why measure before wiring it in

- The Windows CI runner has no GPU. It can only prove that the code compiles and that the unit
  tests pass (and smoke-run `codec_check` on the software transforms). It cannot prove that a
  hardware encoder works or is fast.
- The Linux work showed that codec behaviour depends on the real driver. For example, the
  VA-API encoder rejects streams below 320x192 and keyframe periods shorter than 16 frames, and
  it needed fixes for the first decoder size and for repeated IDR frames. Those were found by
  measuring on real hardware. The Media Foundation backend was written without a GPU to run it
  on, so it was treated as unverified until `codec_check` logs from real machines checked it
  (section 7). A GPU that has not been through `codec_check` is still unverified.

## 6. Impact

- On Windows, the software path uses the CPU. It may need more CPU than a hardware path and may
  limit the frame rate or resolution at 1440p and Native.
- No performance is promised for Windows. The numbers measured so far are in section 7.

## 7. What has been tested on Windows

- Build and unit tests on the Windows CI runner.
- The `view` program on a real Windows machine (NVIDIA GeForce RTX 3060), watching a Fedora
  host over the internet, with software decoding.
- `codec_check` on three machines (December 2026):
  - DXVA decoding (Microsoft's decoder) on the AMD Radeon RX 9060 XT, the GTX 1060 and the
    RTX 3060: pictures identical to openh264's, resolution changes followed, no delay, p95 about
    6 ms (AMD) and 9 to 12 ms (NVIDIA) at 1080p60 including the copy to system memory.
  - NVIDIA's encoder MFT (RTX 3060; GTX 1060 as the primary GPU in a virtual machine): every
    check OK at 720p to 1440p, 30 and 60 fps, Main and Baseline, p95 2 to 7 ms per frame.
  - NVIDIA's encoder MFT on a GTX 1060 that drives no display, next to an AMD primary GPU: it
    does not start (`ActivateObject` fails with `0x8000FFFF`).
  - AMD's encoder MFT (RX 9060 XT): it encodes in real time (p95 8 to 14 ms per frame up to
    1440p60), and Microsoft's decoders, software and DXVA, decode every frame of its Main
    streams. openh264 decoded only 6 frames after each IDR: openh264 2.7 queues every
    non-Baseline picture for reordering, and with this stream (POC type 0) the openh264 crate's
    flush after each call leaks the queued pictures until openh264 runs out of them ("out of
    memory", state 0x4000). The software decoder now relabels Main-profile SPS as Baseline, which
    decodes the recorded streams frame by frame (v6cast streams have no B-slices). The
    comparisons against openh264 in the decoder section failed for the same reason.
- Screen capture with `codec_check` on Windows 10 (GTX 1060, a 1920x1000 monitor at 90 Hz):
  both methods start, deliver frames at the monitor's size and convert each in 4.4 ms (Desktop
  Duplication, GPU copy 0.5 ms) and 5.9 ms (Windows Graphics Capture, GPU copy 1.6 ms). Desktop
  Duplication delivered 218 frames a second while the mouse moved, hence the rate limit.
- Audio with `codec_check` on Windows 10 22H2 (a 4-core Xeon virtual machine, sound playing):
  the system loopback opened and delivered 4.01 s of audio in 4.0 s in 10 ms chunks, timestamps
  always moving forward; Opus sent 129 kbit/s for the 128 asked, in 369 us per 10 ms frame
  (under 4 % of one core). Window audio was not tried there (build 19045): `codec_check` then
  required build 20348.
- A second full `codec_check` in that virtual machine, with the GTX 1060 passed through as its
  only GPU (quick mode, the build of the host-audio change): NVIDIA's encoder MFT passed every
  check (1080p60 p95 8 to 9 ms, Main with CABAC and Baseline). DXVA decoding gave pictures
  identical to openh264's in p95 about 12 ms at 1080p60, of which about 8.4 ms is the copy of
  each picture from the GPU to system memory (the decode itself is about 1 ms; reading back
  from a passed-through GPU is slow); the `view` program makes the same copy. openh264 alone
  did not keep 1080p60 on that CPU (p95 17.9 ms), so the viewer relies on DXVA there. Capture
  converted a frame in 12.0 ms (Desktop Duplication) and 8.5 ms (Windows Graphics Capture),
  30 to 51 % of one core at 60 fps. Audio: 4.01 s in 4.0 s with sound playing, Opus 129 kbit/s
  in 322 us per frame.
- The `host` and `view` programs on one machine (RTX 3060): Desktop Duplication, NVIDIA's encoder
  MFT, DXVA decoding. Under the 60 fps limit the capture converted 60 of the 195 frames a second
  Windows delivered, in 4.2 ms each.
- The `view` program on Windows (RTX 3060) watching a Fedora host over the internet, with
  audio through WASAPI: the sound stayed 30 to 42 ms after the pictures. A keyframe took about
  36 ms to decode against 9 ms on average.

## 8. How to continue

The H.264 abstraction in `v6cast-media` chooses a backend from a `BackendPreference` in
`open_encoder` and `open_decoder`, and `FallbackEncoder` and `FallbackDecoder` switch to
software when a hardware backend fails. The Media Foundation decoder and the main GPU's
hardware encoder are in that choice (Windows `hardware_caps`), and the Windows host captures
with Desktop Duplication and Windows Graphics Capture.

What is left:

- running `codec_check` on more GPUs, Intel's in particular (none has been tested);
- if the copy through system memory shows in the measurements, feeding captured textures to
  the encoder on the GPU (only when the captured monitor and the encoder share a GPU).

The rules any change keeps:

- never two IDR frames in a row;
- automatic fallback to software when the hardware fails or is missing;
- small-size and short-period guards found by measurement, not guessed;
- no performance claim without a `codec_check` log or a live test on that hardware;
- the fallback is never turned off in tests to hide a missing backend. The Windows CI runner
  has no GPU, so hardware checks are manual, with `codec_check`.

## 9. Contributions

If you have a Windows machine with an NVIDIA, Intel or AMD GPU and want to help test, run
`codec_check` and open an issue with its log, or a pull request into `dev`. Measurements from real hardware are
the most useful contribution.
