# Third-party notices

v6cast is licensed under GPL-3.0-only (see [LICENSE](LICENSE)). It includes or links the
third-party software below. Each entry names the license that applies to that component;
the full license texts ship with the sources.

## Vendored source code

These two crates are copied into `vendor/` with a few marked patches (see
[vendor/README.md](vendor/README.md)). Their license files are kept in the vendor folders
and must ship with any binary or source distribution.

| Crate | Version | License | Copyright | License file |
|-------|---------|---------|-----------|--------------|
| cros-codecs | 0.0.6 | BSD-3-Clause | The ChromiumOS Authors | [vendor/cros-codecs/LICENSE](vendor/cros-codecs/LICENSE) |
| cros-libva | 0.0.12 | BSD-3-Clause | The ChromiumOS Authors | [vendor/cros-libva/LICENSE](vendor/cros-libva/LICENSE) |

## Direct dependencies of `v6cast-media`

| Crate | Version | License | Feature |
|-------|---------|---------|---------|
| openh264 | 0.9.10 | BSD-2-Clause | default (software H.264) |
| opus | 0.4.0 | MIT OR Apache-2.0 | default (audio) |
| pollster | 1.0.3 | MIT OR Apache-2.0 | default |
| thiserror | 2.0.21 | MIT OR Apache-2.0 | default |
| tracing | 0.1.44 | MIT | default |
| wgpu | 30.0.2 | MIT OR Apache-2.0 | default |
| windows | 0.62.2 | MIT OR Apache-2.0 | Windows only |
| windows-core | 0.62.2 | MIT OR Apache-2.0 | Windows only |
| cros-codecs | 0.0.6 | BSD-3-Clause | `vaapi` (vendored, see above) |
| gbm | 0.15.0 | MIT | `vaapi` |
| pipewire | 0.10.1 | MIT | `pipewire` |
| ashpd | 0.14.3 | MIT | `pipewire` |
| tokio | 1.54.1 | MIT | `pipewire` |

Where a crate offers a choice ("MIT OR Apache-2.0"), the notice above covers both options;
you may use either one.

Other crates in the dependency tree (transitive) are not listed one by one here. Their
licenses can be read with `cargo metadata` or `cargo tree`. The project's audit found that
all of them are permissive (MIT, Apache-2.0, BSD, ISC, Zlib, BSL-1.0, Unicode-3.0 or
Unlicense).

## Direct dependencies of `v6cast-ui`

| Crate | Version | License |
|-------|---------|---------|
| egui | 0.38.0 | MIT OR Apache-2.0 |
| egui-wgpu | 0.38.0 | MIT OR Apache-2.0 |
| egui-winit | 0.38.0 | MIT OR Apache-2.0 |
| pollster | 1.0.3 | MIT OR Apache-2.0 |
| sys-locale | 0.3.2 | MIT OR Apache-2.0 |
| wgpu | 30.0.2 | MIT OR Apache-2.0 |
| winit | 0.30.13 | Apache-2.0 |

On Windows the clipboard goes through `clipboard-win` and `error-code` (BSL-1.0).

## Fonts

The application embeds these fonts in its binary:

| Font | Files | License | Copyright |
|------|-------|---------|-----------|
| Inter 4.1 | `v6cast-ui/assets/fonts/Inter-Regular.ttf`, `Inter-SemiBold.ttf` | SIL Open Font License 1.1 ([text](v6cast-ui/assets/fonts/Inter-LICENSE.txt)) | The Inter Project Authors |
| Ubuntu Light, Hack, Noto Emoji, emoji-icon-font | through `epaint_default_fonts` 0.38.0 (egui's fallback and monospace fonts) | Ubuntu Font Licence 1.0, MIT and Bitstream Vera (Hack), SIL OFL 1.1, MIT; the texts ship in that crate's `fonts/` folder | their authors |

A binary distribution must include these license texts.

## libopus

The audio codec is libopus 1.6.1, built from the source bundled with `opusic-sys` 0.7.9
(BSD-3-Clause, both) during the build and linked statically: Copyright 2001-2023 Xiph.Org,
Skype Limited, Octasic, Jean-Marc Valin, Timothy B. Terriberry, CSIRO, Gregory Maxwell, Mark
Borgerding, Erik de Castro Lopo, Mozilla, Amazon. A binary distribution must include that
notice and the license text (`COPYING` in the libopus source). Opus is royalty-free; the
patent licences that cover it are described at https://opus-codec.org/license/.

## openh264 and patents

The software H.264 encoder is built from the openh264 source bundled with `openh264-sys2`
during the build; no prebuilt binary from Cisco is downloaded or linked. Cisco's patent
licence for H.264 covers only the prebuilt binary that Cisco distributes, so it does not
apply to this build. Anyone who distributes a binary that uses H.264 should check the patent
position for their own case.
