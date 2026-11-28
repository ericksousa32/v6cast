# Windows hardware acceleration (Stage 2B, deferred)

This page records the state of the Windows hardware H.264 work, so that anyone reading the
repository knows what exists, what does not, and what is needed to continue.

## 1. Status

Stage 2B is **deferred**. It is not required for v6cast to run: on Windows, the software
H.264 encoder (openh264) is used, as it is on every platform.

## 2. What works today

- **Linux with VA-API** (AMD and Intel), behind the opt-in `vaapi` feature of `v6cast-media`.
  Tested in a container on an AMD GPU; see the [media pipeline](../README.md#media-pipeline).
- **Software H.264 with openh264** on all platforms, including Windows. It is built from the
  bundled source and is the automatic fallback whenever a hardware backend is missing or fails.
- The Windows build compiles and runs the unit tests in CI (`windows-latest`).

## 3. What does not exist

- No hardware encoder or decoder on Windows: no NVIDIA (NVENC/NVDEC), Intel (Quick Sync),
  AMD (AMF) or generic Media Foundation backend.
- Nothing for Windows hardware has been written or tested, so there is no code path to enable.
- Windows screen and window capture (Windows Graphics Capture) is also not implemented; it is
  part of Stage 2B.

## 4. Why it is deferred

- The maintainer has no Windows machine with an NVIDIA or Intel GPU to test on.
- The Windows CI runner has no GPU. It can only prove that the code compiles and that the unit
  tests pass. It cannot prove that a hardware encoder works or is fast.
- The Linux work showed that codec behaviour depends on the real driver. For example, the
  VA-API encoder rejects streams below 320x192 and keyframe periods shorter than 16 frames, and
  it needed fixes for the first decoder size and for repeated IDR frames. Those were found by
  measuring on real hardware. A Windows backend written without hardware would be a guess.

## 5. Impact

- On Windows, the software path uses the CPU. It may need more CPU than a hardware path and may
  limit the frame rate or resolution at 1440p and Native.
- No performance is promised for Windows. No Windows numbers have been measured.

## 6. What has been tested on Windows

- Build and unit tests on the Windows CI runner, nothing more.
- Pending (see Issue #1): a real Fedora-to-Windows test over IPv6, and live audio.

## 7. How to resume

The H.264 abstraction in `v6cast-media` already supports more backends:
`open_encoder` and `open_decoder` choose a backend from a `BackendPreference`, and
`FallbackEncoder` and `FallbackDecoder` switch to software when a hardware backend fails.
A new backend plugs into that choice.

Candidates: NVENC/NVDEC, Quick Sync, AMF, or a generic Media Foundation backend.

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

## 8. Contributions

If you have a Windows machine with an NVIDIA, Intel or AMD GPU and want to help test or write
the backend, open an issue or a pull request into `dev`. Measurements from real hardware are
the most useful contribution.
