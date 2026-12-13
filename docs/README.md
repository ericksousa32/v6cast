# v6cast documentation

The [README](../README.md) gives the overview, how to build and test, and the network setup.
These pages go deeper.

## Using v6cast

| Page | What is in it |
|---|---|
| [The application](application.md) | Sharing, watching, sounds, settings, saved choices, the invite, installing on Linux, the icon |
| [Network setup](network-setup.md) | Firewall rules for Fedora and Windows, the router's IPv6 rule, IPv4 over a VPN, and what to check when a viewer cannot connect |
| [The host and view programs](test-programs.md) | The terminal programs: what they print, how to read it, a Fedora host, a Windows host, a Windows viewer |
| [Command reference](commands.md) | Every option and command of every program, with Linux and Windows examples |
| [Known limits](known-limits.md) | What does not work yet, and what has not been tested |

## How it works

| Page | What is in it |
|---|---|
| [Architecture](architecture.md) | The crates, the transport, authentication, IPv6 discovery, telemetry and the bitrate control |
| [Media pipeline](media-pipeline.md) | Capture, scaling, H.264 (hardware and openh264), the renderer, audio, and the manual capture tests |
| [Windows hardware acceleration](windows-hardware-acceleration.md) | Media Foundation and DXVA, `codec_check`, and what has been measured on real GPUs |

## Working on v6cast

| Page | What is in it |
|---|---|
| [Development](development.md) | The repository layout, the workflow, the tools to install, build, test and lint, what CI checks, the build container |
| [`vendor/README.md`](../vendor/README.md) | The patches to the vendored VA-API crates, and why |
| [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) | Licences of the vendored code |
