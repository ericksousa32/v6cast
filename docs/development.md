# Development

How to build, test and change v6cast. For the code's layout see [Architecture](architecture.md);
the programs to try it with are in the [command reference](commands.md).

## Repository layout

| Path | What it holds |
|---|---|
| `v6cast-protocol`, `v6cast-net`, `v6cast-media`, `v6cast-runtime`, `v6cast-ui` | The five crates of the workspace (see [Architecture](architecture.md)) |
| `v6cast-runtime/examples`, `v6cast-media/examples` | The `host`, `view`, `codec_check` and Linux test programs |
| `v6cast-ui/assets` | Fonts, sound effects and the [icon](application.md#icon) with its generator |
| `packaging/linux` | `install.sh` and the menu entry for Linux |
| `dev` | The build container (`Containerfile`, `run.sh`, `build-manual-tests.sh`) |
| `vendor` | Patched copies of `cros-codecs` and `cros-libva` for VA-API ([why](../vendor/README.md)) |
| `docs` | This documentation |
| `.github/workflows/ci.yml` | The CI |

## Workflow

The workspace uses Conventional Commits (`feat:`, `fix:`, `docs:`, `build:`...). Work happens on
`feat/*` branches (and `fix/*`, `docs/*`, `chore/*`), with pull requests into `dev`. CI runs on
pushes to `feat/**` and on every pull request. Docs are written in English.

## Install the tools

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

## Build, test and lint

Run these from the repository root:

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

The hardware features of `v6cast-media` are opt-in and Linux-only (see
[Media pipeline](media-pipeline.md#features) for the system packages they need):

```bash
cargo clippy -p v6cast-media --all-targets --features vaapi,pipewire -- -D warnings
cargo test -p v6cast-media --features vaapi,pipewire
```

## What CI checks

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
[Windows hardware acceleration](windows-hardware-acceleration.md#4-codec_check)) as `v6cast-codec-check-windows`, and smoke-runs it on the runner's software transforms, keeping
its log as `codec-check-ci-log` (that run cannot fail the build). Artifacts are kept 14 days.

A second job, `hardware-features`, runs only on `ubuntu-latest`. It installs the VA-API,
GBM, DRM, PipeWire and clang development packages and runs clippy and the tests of
`v6cast-media` with the `vaapi` and `pipewire` features. Tests that need `/dev/dri` skip
themselves on runners without it. It also builds the Linux application, and the `host` and `view`
programs with VA-API and PipeWire, and publishes them as `v6cast-linux`, a tarball that keeps
the executable bits, with the install script, the menu entry and the icons
(see [Installing on Linux](application.md#installing-on-linux)).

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
