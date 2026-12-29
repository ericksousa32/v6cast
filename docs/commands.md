# Command reference

Every command-line program of v6cast, with its options and examples for Linux and Windows. The
[host and view guide](test-programs.md) explains what each one prints and how to read it; this page is the quick reference.

| Program | What it does | Linux | Windows |
|---|---|---|---|
| `v6cast` | The graphical application: watches a host, shares a monitor or a window | Yes | Yes |
| `host` | Shares a monitor or a window with viewers | Yes (Wayland, `pipewire` feature) | Yes |
| `view` | Shows a host's stream in a window | Yes | Yes |
| `codec_check` | Measures the H.264 encoders, decoders, screen capture and audio capture of the machine; writes a log | openh264 only | Everything (Media Foundation, DXVA, capture, audio) |
| `capture_portal` | Captures a few seconds through the portal and writes them to files (no network) | Yes | No |
| `host_pipeline` | Runs the host's capture, pacing and encoding to a file (no network) | Yes | No |

## Getting the programs

| | Linux | Windows |
|---|---|---|
| Download (no Rust needed) | Artifact `v6cast-linux` of the latest CI run (GitHub, Actions tab), then `tar -xzf v6cast-linux.tar.gz` (`v6cast`, `host`, `view`). Needs glibc 2.39+ (Fedora 40+) | Artifacts `v6cast-app-windows`, `v6cast-host-windows`, `v6cast-view-windows` and `v6cast-codec-check-windows` of the latest CI run |
| Install for the menu and the icon | `./install.sh` in the unpacked tarball (see [the application](application.md#installing-on-linux)) | - |
| Build in the dev container | `dev/build-manual-tests.sh` (writes `target/manual/host`, `view`, `capture_portal`, `host_pipeline`) | - |
| Build with cargo | `cargo build --release -p v6cast-runtime --features vaapi,pipewire --example host --example view` | `cargo build --release -p v6cast-runtime --example host --example view` |
| Build the application | `cargo build --release -p v6cast-ui --features vaapi,pipewire` | `cargo build --release -p v6cast-ui` |
| Build `codec_check` | `cargo build --release -p v6cast-media --example codec_check` | `cargo build --release -p v6cast-media --example codec_check` |
| First run of a downloaded program | - | `Unblock-File .\host.exe` (and the same for `v6cast.exe`, `view.exe`, `codec_check.exe`), so SmartScreen does not stop it |

Programs built with cargo are in `target/release/examples/`; the application is `target/release/v6cast`.

## Quick start

| Step | Linux (bash) | Windows (PowerShell) |
|---|---|---|
| 1. Set the group token, the same on every machine (16 to 255 bytes) | `export V6CAST_TOKEN='a long secret shared with the group'` | `$env:V6CAST_TOKEN = 'a long secret shared with the group'` |
| 2. Open the host's UDP port (host only, once) | `sudo firewall-cmd --permanent --add-port=47600/udp`<br>`sudo firewall-cmd --reload` | As Administrator:<br>`New-NetFirewallRule -DisplayName "v6cast (UDP 47600)" -Direction Inbound -Protocol UDP -LocalPort 47600 -Profile Private -Action Allow` |
| 3. Start the host | `./host` | `.\host.exe` |
| 4. Check the viewer's window and GPU (no network) | `./view --test-pattern` | `.\view.exe --test-pattern` |
| 5. Connect a viewer to the address the host printed | `./view '[2001:db8::1]:47600'` | `.\view.exe '[2001:db8::1]:47600'` |

The token can also be passed with `--token`, but the environment variable keeps it out of the
shell history. It stays set only in that terminal. The viewer needs no firewall rule: it opens
the connection. For a test on one machine, connect to `'[::1]:47600'`.

## `v6cast`

```
v6cast
```

The graphical application. It has no options. It starts in the system's language (Portuguese
for a `pt` locale, English otherwise); the `EN`/`PT` button at the bottom of the left rail
switches it. It watches a host from the Watch screen: paste the invite, or type the address
and token. It shares from the Share screen: pick a monitor or a window in the sidebar (on
Linux the desktop's dialog asks which one), the quality, frame rate, audio and token, then
Start sharing; the invite shows before the start, so it can be sent ahead. Its port is always 47600 (`host --port` takes
another).

Keys while watching:

| Key | Action |
|---|---|
| `F11` (or a double click) | Full screen on or off |
| `Esc` | Leaves full screen |
| `M` | Mutes or unmutes the audio |

The controls over the picture hide after three seconds without a mouse move. Volume, mute and
whether the statistics show are remembered.

The gear next to the user's name opens the [settings](application.md#settings): **Use hardware
acceleration** turns the GPU's encoder and decoder off (openh264 on the processor is used).

With **Remember in Recent** ticked on the form, the host's invite is kept, encrypted, in the
[Recent](application.md#recent) list of the sidebar, to connect again with one click.

Its choices are saved in `~/.config/v6cast/config.toml` (Linux) or `%APPDATA%\v6cast\config.toml`
(Windows); see [the application](application.md#saved-choices-and-the-invite) for the invite format.

## `host`

```text
host [--port N] [--token T] [--name NAME] [--monitor|--window] [--source NUMBER|TITLE]
     [--list-sources] [--preset 720p|1080p|1440p|native] [--fps 30|60] [--software]
     [--bitrate MBIT] [--baseline] [--keyframe-interval SECONDS] [--fixed-profile]
     [--no-audio|--system-audio|--audio-app NAME] [--graphics-capture] [--udp-buffer KB]
```

### Options

| Option | What it does | Default | Linux | Windows |
|---|---|---|---|---|
| `--port N` | UDP port viewers connect to (1 to 65535) | `47600` | Yes | Yes |
| `--token T` | Group token; otherwise read from `V6CAST_TOKEN` | - | Yes | Yes |
| `--name NAME` | Name the viewers see | `v6cast host` | Yes | Yes |
| `--monitor` | Share a monitor | Yes | The portal dialog lists monitors | The primary monitor, or the one `--source` names |
| `--window` | Share a window | - | The portal dialog lists windows | Needs `--source` (Windows has no picker) |
| `--list-sources` | Prints the numbered monitors and windows, then exits | - | No (the portal asks) | Yes |
| `--source NUMBER\|TITLE` | Picks a monitor or window by its number in `--list-sources`, or by part of a window's title | Primary monitor | No (the portal asks) | Yes |
| `--preset P` | Picture size: `720p`, `1080p`, `1440p`, or `native` (the capture size, up to 2.5K) | `1080p` | Yes | Yes |
| `--fps F` | Frame rate: `30` or `60` | `60` | Yes | Yes |
| `--software` | Encodes with openh264 only, no hardware encoder | Hardware when available | Yes | Yes |
| `--bitrate MBIT` | Fixes the bitrate in Mbit/s (0.1 to 200) | Adapts to the viewers | Yes | Yes |
| `--baseline` | H.264 Constrained Baseline instead of Main (CABAC) on a hardware encoder, for a viewer that cannot decode Main | Main | Yes | Yes |
| `--keyframe-interval S` | Seconds between periodic keyframes (1 to 10) | `2` | Yes | Yes |
| `--fixed-profile` | Keeps the preset and frame rate when the encoder cannot keep up | Lowers the frame rate, then the preset, one step at a time, and raises them back once the encoder has room | Yes | Yes |
| `--no-audio` | Sends no audio | Audio on | Yes | Yes |
| `--system-audio` | Sends the whole system's audio for a window too | A monitor: the system's audio; a window: its application's | Yes | Yes |
| `--audio-app NAME` | The application whose audio goes with a shared window (its PipeWire application name, id or binary, e.g. `firefox`); its streams are looked up when the host starts | - (a window is sent without audio) | Yes | No (Windows finds the window's application itself; Windows 10 version 2004 or later) |
| `--udp-buffer KB` | UDP socket buffers to ask for, in KB (0 keeps the system's), to compare | `4096` | Yes | Yes |
| `--graphics-capture` | Captures a monitor with Windows Graphics Capture instead of Desktop Duplication, to compare the two (Windows 10 draws a yellow border around the monitor) | Desktop Duplication | No | Yes |
| `--help` | Prints the usage | - | Yes | Yes |

On Windows a hardware encoder runs with a 1 ms timer period; `V6CAST_SYSTEM_TIMER=1` keeps the
system's period, to compare (see [Windows hardware acceleration](windows-hardware-acceleration.md#3-the-media-foundation-backend)).

### Commands while it runs

Type a line in the host's terminal and press Enter:

| Command | What it does |
|---|---|
| `720p 30`, `1080p 60`, `1440p 60`, `native 30` | Changes the preset and frame rate for every viewer (the bitrate goes back to automatic) |
| `bitrate 15` | Fixes the bitrate at 15 Mbit/s |
| `bitrate auto` | Lets the bitrate adapt to the viewers again |
| `k` | Sends a keyframe now |
| `q`, Ctrl+C or end of input | Stops the host; viewers are told it closed |

### Examples

| Goal | Linux | Windows |
|---|---|---|
| Share the primary monitor, 1080p 60 fps | `./host` | `.\host.exe` |
| See what can be shared | - (the portal dialog shows it) | `.\host.exe --list-sources` |
| Share the second entry of the list | - | `.\host.exe --source 2` |
| Share a window | `./host --window` | `.\host.exe --source "firefox"` |
| A window at 720p 30 fps | `./host --window --preset 720p --fps 30` | `.\host.exe --source "firefox" --preset 720p --fps 30` |
| Another port, with the token on the command line | `./host --port 47700 --token 'a long secret shared with the group'` | `.\host.exe --port 47700 --token "a long secret shared with the group"` |
| Fixed 15 Mbit/s | `./host --bitrate 15` | `.\host.exe --bitrate 15` |
| Software encoding (to compare with the hardware) | `./host --software --preset 720p --fps 30` | `.\host.exe --software --preset 720p --fps 30` |
| A viewer that cannot decode Main | `./host --baseline` | `.\host.exe --baseline` |
| Keyframe every second | `./host --keyframe-interval 1` | `.\host.exe --keyframe-interval 1` |
| Software encoding at 1080p 60, never lowered or raised | `./host --software --fixed-profile` | `.\host.exe --software --fixed-profile` |
| Full resolution of the screen | `./host --preset native` | `.\host.exe --preset native` |
| A window with its application's audio | `./host --window --audio-app firefox` | `.\host.exe --source "firefox"` (Windows 10 version 2004 or later) |
| A window with the whole system's audio | `./host --window --system-audio` | `.\host.exe --source "firefox" --system-audio` |
| No audio | `./host --no-audio` | `.\host.exe --no-audio` |

## `view`

```text
view ADDRESS [--token T] [--name NAME] [--software] [--mute|--no-audio] [--udp-buffer KB]
view --test-pattern
```

### Options

| Option | What it does | Default |
|---|---|---|
| `ADDRESS` | The host's address as it printed it: `'[2001:db8::1]:47600'`, or `2001:db8::1` for port 47600 | - |
| `--token T` | Group token; otherwise read from `V6CAST_TOKEN` | - |
| `--name NAME` | Name the host sees | The login name (`USER` or `USERNAME`) |
| `--software` | Decodes with openh264 only | GPU when available (VA-API on Linux, Media Foundation with DXVA on Windows) |
| `--test-pattern` | Opens the window with a moving test pattern, no network: checks the window and the GPU | - |
| `--mute` | Starts with the host's audio muted (`M` unmutes it) | Audio on, except with a host on the same machine |
| `--no-audio` | Does not play the host's audio or open the sound device | Audio on |
| `--udp-buffer KB` | UDP socket buffers to ask for, in KB (0 keeps the system's), to compare | `4096` |
| `--help` | Prints the usage | - |

On Windows the DXVA decoder runs with a 1 ms timer period, which also paces the window;
openh264 keeps the system's. `V6CAST_SYSTEM_TIMER=1` keeps the system's period, to compare (see
[Windows hardware acceleration](windows-hardware-acceleration.md#3-the-media-foundation-backend)).

When it joins, the viewer prints what audio the host sends (`audio: Opus 128 kbit/s, 2 channels,
10 ms frames`) or why it sends none, then `audio plays through PipeWire` (or `WASAPI`), or why it
cannot be played. A host on the same machine (its address is `[::1]` or one of this machine's)
starts the audio muted: the host's capture of the system's audio would send the viewer's sound
back, an echo that grows.

Every 5 seconds, with the pace, the viewer prints the audio counters and how far the sound lags
the pictures shown: `sound after picture: +45 ms ±3 (+40 to +52)` (mean, spread, range; negative
when the sound comes first). It counts the audio delay and the sound device's latency, as the
device reports it, but not the display's delay, so the real lag is a refresh or two less. It is
printed while sound plays (also muted); a silent host sends no audio, so the line is then absent.

### Keys in the window

| Key | What it does |
|---|---|
| `F11` or `F` | Toggles full screen |
| `Esc` | Leaves full screen, or quits |
| `1`, `2`, `3`, `4` | Asks the host for 720p, 1080p, 1440p or native (the host decides) |
| `R` | Asks the host for the other frame rate (30 or 60) |
| `M` | Mutes or unmutes the audio |

### Examples

| Goal | Linux | Windows |
|---|---|---|
| Check the window and the GPU | `./view --test-pattern` | `.\view.exe --test-pattern` |
| Connect to a host | `./view '[2001:db8::1]:47600'` | `.\view.exe '[2001:db8::1]:47600'` |
| Connect on the default port | `./view 2001:db8::1` | `.\view.exe 2001:db8::1` |
| Start with the audio muted | `./view '[2001:db8::1]:47600' --mute` | `.\view.exe '[2001:db8::1]:47600' --mute` |
| Without audio | `./view '[2001:db8::1]:47600' --no-audio` | `.\view.exe '[2001:db8::1]:47600' --no-audio` |
| With a name and the token on the command line | `./view '[2001:db8::1]:47600' --name alice --token 'a long secret shared with the group'` | `.\view.exe '[2001:db8::1]:47600' --name alice --token "a long secret shared with the group"` |
| Software decoding | `./view '[2001:db8::1]:47600' --software` | `.\view.exe '[2001:db8::1]:47600' --software` |
| Host on the same machine | `./view '[::1]:47600'` | `.\view.exe '[::1]:47600'` |

Keep the quotes around an address with brackets: without them, PowerShell and some shells read
the brackets themselves.

## `codec_check`

```text
codec_check [--quick] [--no-small] [--keep-streams]
```

| Option | What it does |
|---|---|
| (none) | The full pass: every encoder and decoder at several sizes and rates, then the screen and audio capture (Windows) |
| `--quick` | A short pass: 1080p60 only, about a minute |
| `--no-small` | Skips the 320x192 and 176x144 encoder cases |
| `--keep-streams` | Keeps the encoded test streams (in the temporary directory) |
| `--help` | Prints the usage |

It writes `codec_check-<date>-<time>.log` in the current directory, with no user or computer
name. Run it from a folder you can write to, with no other GPU-heavy program open. On Windows,
keep a video with sound playing during the capture and audio sections at the end: Windows sends a
frame only when the screen changes, and no audio while nothing plays.

| Goal | Linux | Windows |
|---|---|---|
| Short check | `./codec_check --quick` | `.\codec_check.exe --quick` |
| Full check | `./codec_check` | `.\codec_check.exe` |
| Full check without the small sizes | `./codec_check --no-small` | `.\codec_check.exe --no-small` |

## Linux-only test programs

Both open the portal dialog and need a Wayland session; build them with
`dev/build-manual-tests.sh`.

### `capture_portal`

```text
capture_portal [--monitor|--window] [--preset 720p|1080p|1440p|native] [--fps 30|60]
               [--seconds N] [--out DIR] [--no-cursor]
```

| Option | What it does | Default |
|---|---|---|
| `--monitor` / `--window` | What the portal offers | `--monitor` |
| `--preset P` | Scales the capture to the preset | `1080p` |
| `--fps F` | `30` or `60` | `60` |
| `--seconds N` | How long to capture | `5` |
| `--out DIR` | Where `first-frame.y4m` and `capture.h264` go | `v6cast-capture` |
| `--no-cursor` | Leaves the pointer out | Pointer drawn |

Examples: `target/manual/capture_portal`, then `mpv v6cast-capture/capture.h264`;
`target/manual/capture_portal --window --preset 720p --seconds 10`.

### `host_pipeline`

```text
host_pipeline [--monitor|--window] [--preset 720p|1080p|1440p|native] [--fps 30|60]
              [--seconds N] [--switch PRESET:FPS] [--software] [--out DIR]
```

| Option | What it does | Default |
|---|---|---|
| `--monitor` / `--window` | What the portal offers | `--monitor` |
| `--preset P`, `--fps F` | Starting preset and frame rate | `1080p`, `60` |
| `--seconds N` | How long to run | `10` |
| `--switch PRESET:FPS` | Changes the preset and frame rate half way through, for example `720p:30` | - |
| `--software` | Encodes with openh264 only | Hardware when available |
| `--out DIR` | Where `host.h264` goes | `v6cast-host` |

Examples: `target/manual/host_pipeline`, then `mpv v6cast-host/host.h264`;
`target/manual/host_pipeline --window --seconds 20 --switch 720p:30`.

## Network

| | Linux (firewalld) | Windows |
|---|---|---|
| Open the host's port | `sudo firewall-cmd --permanent --add-port=47600/udp`<br>`sudo firewall-cmd --reload` | `New-NetFirewallRule -DisplayName "v6cast (UDP 47600)" -Direction Inbound -Protocol UDP -LocalPort 47600 -Profile Private -Action Allow` (as Administrator) |
| Or allow only the program | - | `New-NetFirewallRule -DisplayName "v6cast host" -Direction Inbound -Program "C:\path\to\host.exe" -Protocol UDP -Profile Private -Action Allow` |
| Check | `sudo firewall-cmd --list-ports` | `Get-NetFirewallRule -DisplayName "v6cast*"` |
| See the machine's IPv6 addresses | `ip -6 addr show scope global` | `Get-NetIPAddress -AddressFamily IPv6` |
| Find a block rule Windows made for `host.exe` | - | `Get-NetFirewallRule -Direction Inbound \| Where-Object { $_.DisplayName -like "*host*" } \| Format-Table DisplayName, Enabled, Action, Profile` |
| Check the network profile (`Private` rules do not apply on `Public`) | - | `Get-NetConnectionProfile` |
| Test the host without the network | `./view '[::1]:47600'` on the host's machine | `.\view.exe '[::1]:47600'` on the host's machine |

v6cast connects over IPv6 only. Across the internet the router must also let the host's UDP
port in for IPv6: when a viewer on the host's machine connects and one on another network does
not, the router is the usual cause. See [Network setup](network-setup.md)
for these cases in detail.
