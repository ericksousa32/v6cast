# v6cast

[![CI](https://github.com/ericksousa32/v6cast/actions/workflows/ci.yml/badge.svg)](https://github.com/ericksousa32/v6cast/actions/workflows/ci.yml)

Share your screen, or one window, with a few people over a direct IPv6 connection. No relay
server, no account, no NAT traversal service: the stream goes from your computer to theirs.

Written in Rust, for Linux and Windows. The application is in English and Portuguese.

## What it does

- **Direct.** The host sends the video to each viewer over QUIC on IPv6 (IPv4 too, for a VPN or a
  local network). A group token that never goes on the wire says who may join.
- **Low latency.** H.264 on the GPU where there is one (VA-API on Linux, Media Foundation on
  Windows), with the software encoder, openh264, as the fallback. 720p, 1080p or 1440p at 30 or
  60 fps, and the bitrate follows the worst viewer's connection.
- **Sound too.** A monitor sends the system's audio; a window sends its own application's where
  the system allows it.
- **One window.** Pick what to share, copy the invite, send it. A viewer pastes the invite and
  watches, with the picture full screen if they like.

## Status

| Stage | Scope | State |
|---|---|---|
| 1 | Network engine: QUIC over IPv6, group-token authentication, IPv6 discovery, telemetry | Done, validated between a Fedora host and a Windows viewer over the internet |
| 2A | Linux media: capture, scaling, H.264, rendering, audio | Done, tested live on Fedora with an AMD GPU |
| 2B | Windows media: hardware H.264 and capture (NVIDIA, Intel, AMD) | Done in code; a Windows host across the internet is still to be tested ([details](docs/windows-hardware-acceleration.md)) |
| 3 | Runtime: host and viewer sessions, bitrate control, audio | Done |
| 4 | Graphical application | The `v6cast` application watches and shares, with settings, sounds and an icon |

Supported: Fedora Linux, and Windows as a host and as a viewer. What is not tested yet is in the
[known limits](docs/known-limits.md).

## Get v6cast

**Download a build.** Each CI run publishes its programs as artifacts (GitHub, Actions tab, the
latest run on `dev`), so no Rust toolchain is needed:

| | Linux | Windows |
|---|---|---|
| The application | `v6cast-linux` (a tarball: `v6cast`, `host`, `view`) | `v6cast-app-windows` (`v6cast.exe`) |
| Terminal programs | in the same tarball | `v6cast-host-windows`, `v6cast-view-windows` |

On Linux, unpack the tarball and install it for your user, with its menu entry and icon (needs
glibc 2.39 or newer, Fedora 40+):

```bash
tar -xzf v6cast-linux.tar.gz
./install.sh
```

On Windows, run `v6cast.exe`. If SmartScreen stops a downloaded file, `Unblock-File .\v6cast.exe`
in PowerShell lets it run.

**Or build it** with the steps under [Build and test](#build-and-test).

## Use it

1. **The host** opens **Share**, picks a monitor or a window (on Linux the desktop's dialog asks),
   chooses the quality, and presses **Start sharing**.
2. The invite appears (`v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789-Jkmn`). **Copy invite**
   and send it only to the people who should watch: anyone who has it can join.
3. **A viewer** opens **Watch**, pastes the invite, and connects.

The host's UDP port, 47600, must be open (see [Network setup](#network-setup)). A viewer needs no
rule: it opens the connection. The gear next to your name opens the settings, where hardware
acceleration can be turned off if the GPU's encoder or decoder misbehaves.

More: [the application](docs/application.md), and the [terminal programs](docs/test-programs.md)
(`host` and `view`) for more options and more numbers.

## Build and test

You need the Rust stable toolchain ([rustup](https://rustup.rs)), a C compiler, `cmake` (the
audio codec builds libopus) and `nasm` (the software video encoder needs it for its fast routines;
without it the build works but openh264 is about three times slower):

```bash
rustup component add rustfmt clippy
sudo dnf install cmake nasm        # Fedora; on Windows: winget install Kitware.CMake NASM.NASM
```

Then, from the repository root:

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo run --release -p v6cast-ui   # the application
```

On Linux, screen capture, audio and the GPU's decoder and encoder are opt-in features
(`--features vaapi,pipewire`) that need a few development packages. A Fedora container with
everything installed is in `dev/`. See [Development](docs/development.md) for the packages, the
container, what CI checks and the repository layout.

## Network setup

The host listens on **UDP 47600** (the `host` program's `--port` takes another). Open it in the
host's firewall:

```bash
# Fedora (firewalld)
sudo firewall-cmd --permanent --add-port=47600/udp
sudo firewall-cmd --reload
```

```powershell
# Windows, as administrator
New-NetFirewallRule -DisplayName "v6cast (UDP 47600)" -Direction Inbound -Protocol UDP -LocalPort 47600 -Profile Private -Action Allow
```

Across the internet the **router** must also let inbound UDP in for the host's IPv6 address: many
routers block it by default, and it is the usual reason a viewer on the host's machine connects
and one elsewhere does not. Where the viewer has no IPv6, both computers can join an IPv4 VPN
(Radmin VPN, Hamachi), or be on one local network, and the invite then carries the host's IPv4
address.

[Network setup](docs/network-setup.md) has the full steps, how to find the right address, and what
to check when a viewer cannot connect.

## Documentation

The [documentation index](docs/README.md) lists every page:

| | |
|---|---|
| [The application](docs/application.md) | Sharing, watching, sounds, settings, the invite, installing on Linux |
| [Network setup](docs/network-setup.md) | Firewalls, router, IPv4 over a VPN, troubleshooting |
| [The host and view programs](docs/test-programs.md) | The terminal programs and how to read what they print |
| [Command reference](docs/commands.md) | Every option of every program |
| [Architecture](docs/architecture.md) | Crates, transport, authentication, discovery, bitrate control |
| [Media pipeline](docs/media-pipeline.md) | Capture, H.264, audio, hardware encoding on Fedora |
| [Windows hardware acceleration](docs/windows-hardware-acceleration.md) | Media Foundation, DXVA and `codec_check` |
| [Known limits](docs/known-limits.md) | What does not work yet |
| [Development](docs/development.md) | Layout, workflow, tools, CI, the build container |

## Contributing

Work happens on `feat/*`, `fix/*` and `docs/*` branches, with pull requests into `dev` and
Conventional Commits. Measurements from real hardware are the most useful contribution: run
`codec_check` (see [Windows hardware acceleration](docs/windows-hardware-acceleration.md)) on a
GPU not tested yet and open an issue with its log.

## Licence

GPL-3.0-only (see [LICENSE](LICENSE)). The vendored code keeps its own licences, see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
