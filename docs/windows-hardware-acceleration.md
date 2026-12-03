# Windows hardware acceleration (Stage 2B, in progress)

This page records the state of the Windows hardware H.264 work, so that anyone reading the
repository knows what exists, what does not, and what is needed to continue.

## 1. Status

Stage 2B is **in progress**. A Media Foundation backend exists in code (`v6cast_media::mf`) but
is **not used** by the host or the viewer yet: on Windows the software H.264 codec (openh264)
is still the one in use. The backend is first measured on real GPUs with `codec_check` (below);
it is wired into the programs only after those measurements, in this order: hardware decode in
the viewer, then hardware encode, then Windows capture (Windows Graphics Capture).

Testers lined up: an AMD Radeon RX 9060 XT and an NVIDIA GeForce GTX 1060 6GB in one PC, and an
NVIDIA GeForce RTX 3060.

## 2. What works today

- **Linux with VA-API** (AMD and Intel), behind the opt-in `vaapi` feature of `v6cast-media`.
  Tested in a container on an AMD GPU; see the [media pipeline](../README.md#media-pipeline).
- **Software H.264 with openh264** on all platforms, including Windows. It is built from the
  bundled source and is the automatic fallback whenever a hardware backend is missing or fails.
- The Windows build compiles and runs the unit tests in CI (`windows-latest`).

## 3. The Media Foundation backend (written, not yet measured)

`v6cast_media::mf` (Windows only, the one module of the crate with `unsafe` code):

- **Inventory**: the DXGI adapters (name, PCI ids, driver version, VRAM, monitors) and the H.264
  encoder and decoder transforms (MFTs) of each adapter (`MFTEnum2` with the adapter LUID), plus
  Microsoft's software transforms.
- **`MfEncoder`**: a hardware encoder MFT of a chosen adapter (or Microsoft's software one),
  driven asynchronously, fed NV12 from system memory, from system memory with a Direct3D 11
  device manager, or from Direct3D 11 textures. CBR, low-latency mode, no B-frames, Main (CABAC
  asked) or Baseline, IDR on request (never two in a row, as on VA-API), bitrate change while
  running. The SPS/PPS are put in front of an IDR when the encoder leaves them out.
- **`MfDecoder`**: Microsoft's H.264 decoder MFT, with DXVA on a chosen adapter or in software,
  low-latency mode, NV12 read back and cropped to the SPS size.
- Not done: no direct NVENC/AMF/Quick Sync SDKs (Media Foundation reaches the same hardware
  through the vendors' MFTs), no Windows capture yet, no use in `open_encoder`/`open_decoder`.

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
- Microsoft's software encoder and openh264, for comparison.
- Decoders (DXVA on each GPU, Microsoft's software decoder, openh264) on the streams made above,
  including across GPUs (AMD-encoded on NVIDIA and the reverse) and a resolution change: errors,
  pictures identical to openh264's, delay, decode time, and whether the GPU really decoded.
- A summary of every check (OK, WARN, FAIL, INFO) and a verdict per encoder and decoder.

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
  on, so it is treated as unverified until `codec_check` logs say otherwise.

## 6. Impact

- On Windows, the software path uses the CPU. It may need more CPU than a hardware path and may
  limit the frame rate or resolution at 1440p and Native.
- No performance is promised for Windows. No Windows numbers have been measured.

## 7. What has been tested on Windows

- Build and unit tests on the Windows CI runner.
- The `view` program on a real Windows machine (NVIDIA GeForce RTX 3060), watching a Fedora
  host over the internet, with software decoding.
- Not yet: the Media Foundation backend on any GPU (pending `codec_check` logs), live audio.

## 8. How to continue

The H.264 abstraction in `v6cast-media` already supports more backends:
`open_encoder` and `open_decoder` choose a backend from a `BackendPreference`, and
`FallbackEncoder` and `FallbackDecoder` switch to software when a hardware backend fails.
The Media Foundation backend plugs into that choice once `codec_check` shows which encoders,
input modes and sizes work.

What is needed:

- a Windows machine with the target GPU, or a tester who has one;
- the same acceptance rules as VA-API:
  - never two IDR frames in a row;
  - automatic fallback to software when the hardware fails or is missing;
  - the same small-size and short-period guards, found by measurement;
- an environment variable in the style of `V6CAST_REQUIRE_VAAPI` and `V6CAST_REQUIRE_GPU`, so
  that tests fail instead of skipping when the hardware is required;
- a CI job or a manual test that runs on the GPU.

What not to do without hardware:

- do not write a backend and mark it as working;
- do not claim performance numbers for Windows;
- do not turn the fallback off in tests to hide a missing backend.

## 9. Contributions

If you have a Windows machine with an NVIDIA, Intel or AMD GPU and want to help test or write
the backend, open an issue or a pull request into `dev`. Measurements from real hardware are
the most useful contribution.
