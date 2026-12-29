# Architecture

The code is a Cargo workspace with five crates:

| Crate | Role | State |
|-------|------|-------|
| `v6cast-protocol` | Binary wire format: media datagram header, control messages, frame fragmentation and reassembly. No I/O, no async. | Implemented |
| `v6cast-net` | Network engine: QUIC (`quinn`) server and client over dual-stack IPv6 sockets, multi-viewer fan-out, IPv6 discovery, telemetry | Implemented |
| `v6cast-media` | Screen/window capture, scaling, H.264 codec, local rendering | Implemented on Linux (Stage 2A) and Windows (Stage 2B); see the [media pipeline](media-pipeline.md) |
| `v6cast-runtime` | Ties the network and media crates together, session management | Host video and audio pipelines, host session, bitrate control; viewer session (receive, keyframe recovery, decode, audio playback) |
| `v6cast-ui` | Graphical interface: the `v6cast` application (egui on wgpu) | Window, navigation, watching and sharing, settings, sounds; see [the application](application.md) |

## Transport

- **QUIC over UDP/IPv6, IPv4 too.** Sockets are dual-stack: IPv6, and IPv4 as IPv4-mapped
  addresses (`::ffff:192.0.2.7`, `v6cast_net::addr`), for a host on an IPv4 VPN or local network
  (see [IPv4](network-setup.md#ipv4-a-vpn-or-a-local-network)). On a system without IPv6 (turned off, or a
  container without it) they fall back to plain IPv4.
- **Media uses QUIC datagrams** (unreliable). A late fragment is dropped rather than
  delaying the queue. Each datagram stays within `IPV6_SAFE_DATAGRAM` (1150 bytes), and
  frames are split across datagrams with a 28-byte media header.
- **4 MB UDP socket buffers.** Both ends ask the system for 4 MB per direction, so a keyframe
  that arrives as a burst of datagrams over a fast path (the same machine, a local network)
  fits. With Windows' default buffer, a viewer on the host's own machine lost up to a third
  of its packets, lost the keyframes it asked for and stalled for seconds. Linux caps the
  request at `net.core.rmem_max` / `wmem_max`.
- **Control uses one reliable QUIC stream.** It carries the handshake, preset and frame-rate
  negotiation, keyframe requests and telemetry reports.
- **Fan-out:** one encoded stream is copied to every viewer. A slow viewer skips frames
  instead of holding up the others.

## Authentication

- Each server instance generates a self-signed TLS 1.3 certificate at startup. The client
  accepts any certificate: the group token, not the certificate, says who belongs.
- Peers authenticate with a shared **group token**, which never goes on the wire. Each side
  proves that it knows it with an HMAC-SHA256, keyed by the token's SHA-256, over a value
  that only the two ends of this TLS session can derive (a TLS 1.3 exporter). The client
  proves first, in the first control message (`Hello`); the server checks the proof in
  constant time and either answers with its own proof (`HelloAck`) or closes the connection
  at once with `AUTH_FAILED`. The client checks the server's proof before it trusts
  anything the server says, and closes the connection when it is wrong.
- A man-in-the-middle holds a different TLS session with each side, so neither proof is of
  use to it, and a computer that answers at the host's address without the token is refused.
- A client that sends nothing is closed after the authentication timeout (5 seconds by
  default).
- Peers of different protocol versions are told so: the ALPN identifier (`v6cast/2`) changes
  when the handshake does, and the control version is checked after the proof.

Read the [known limits](known-limits.md): a computer that pretends to be the host gets the
client's proof, against which it could test guesses of the token.

## IPv6 discovery

The endpoint a viewer connects to is the stable global unicast address (GUA) of the
active interface. Selection rules:

- Link-local (`fe80::/10`), unique local (`fc00::/7`), loopback and multicast addresses
  are ignored.
- Stable addresses win over temporary (RFC 4941 privacy) addresses, and current addresses
  win over deprecated ones. A temporary address is used only when no stable one exists.
- `EndpointMonitor` polls the system every **5 seconds** and publishes the new endpoint
  when the address changes.

## Telemetry

Receivers measure RTT, packet loss, jitter and bandwidth, and report them on the control
stream.

## Bitrate

The host encodes one stream for every viewer, so the worst viewer's path sets its bitrate.
Once a second the host looks at each viewer's last report and QUIC round trip:

- **Loss** over 2%: the bitrate drops at once by a quarter (by half over 10% loss).
- **A queue**: the round trip well above the least seen on that path in two updates in a row
  drops it by a tenth. A single high round trip only holds it still: on Wi-Fi one spike is
  common and says little.
- After either, it never goes below the preset's minimum and does not rise again for
  10 seconds.
- **A clean path** (under 0.5% loss): the bitrate rises by a tenth every 5 seconds (every
  10 seconds with openh264, which needs an IDR per change), up to the preset's maximum.

This control never lowers the frame rate: it has priority over quality (only an encoder that
cannot keep up lowers it, and raises it back once it has room, see the `host` program). Ranges per preset (Mbit/s,
minimum / start / maximum): 720p30 1/3/5, 720p60 2/4/8, 1080p30 2/5/10, 1080p60 3/8/15,
1440p and Native 4/10/18 at 30 fps and 6/14/25 at 60 fps. A fixed bitrate set by the host turns
the adaptation off until the host lets it adapt again or changes the preset.

With a hardware encoder (VA-API or Media Foundation) the stream is H.264 Main with CABAC, which
codes the same picture in about 10% fewer bits than Constrained Baseline; openh264 only codes
Constrained Baseline.
