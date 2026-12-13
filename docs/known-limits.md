# Known limits

- **A host impostor can test guesses of the token.** The client accepts any certificate, so a
  computer that answers at the host's address (or an active man-in-the-middle) gets the client's
  proof of the token. The proof does not carry the token, and the client refuses that computer,
  but it can test guesses against the proof offline. A generated token (about 116 random bits)
  cannot be guessed; a fixed token typed by hand should be long and random too.
- **The system's audio carries v6cast's own sounds.** The loopback of the output device
  takes everything the computer plays, so a host that shares the system's audio sends its own
  join, leave and start sounds to its viewers. A stream watched on that computer would go out
  too, so it is muted while the share runs. PipeWire's loopback cannot leave one program out;
  Windows' process loopback can, but then also drops audio of the communications category,
  such as the other side of a call.
- **Discovery polls every 5 seconds.** A change of address is published up to 5 seconds
  late.
- **No overlay fallback.** If IPv6 is not reachable end to end, v6cast does not connect.
  There is no relay or alternative transport.
- **The Windows host is tested on one machine only.** It works with a viewer on the same
  machine (Desktop Duplication, NVIDIA's encoder, DXVA decoding); a viewer on another network
  is still to be tested. Only the main GPU's encoder is used: NVIDIA's did not start on a GPU
  that drives no display. A captured window shows a yellow border on
  Windows 10. See [Windows hardware acceleration](windows-hardware-acceleration.md).
- **The application is not yet tested end to end.** Watching and sharing from the `v6cast`
  window are not yet tested by hand between two machines (the CI machines have no IPv6 between
  two programs). The Share screen has no fixed bitrate and no keyframe button (the `host`
  program has them). On Linux it sends the whole system's audio or none, for a window too: a
  window is not tied to its application there (`host --audio-app` names it by hand). On Windows
  a release build has no console, so an error at start (no GPU for the window) is not shown.
  Audio captured on a Windows host is not yet tested by hand. A Windows viewer needs no inbound
  firewall rule; a Windows host does.
- **The icon of a Wayland window comes from the menu entry.** A Wayland program cannot give its
  window an icon: the desktop takes it from `v6cast.desktop`, which `install.sh` installs (see
  [Installing on Linux](application.md#installing-on-linux)). Without the install the window
  shows a generic icon.
- **Software encoding is heavy.** openh264 is single-threaded for screen content: one core
  carries the whole encode, so a share on the processor shows a low total CPU use while that
  core is full. It needs its SIMD routines (`nasm` at build time, see
  [Development](development.md#install-the-tools)); without them a share falls to 720p 30.
  Turning hardware acceleration off in the settings uses it on purpose.
- **A lost frame stops the picture for up to half a second.** After a gap in the video the
  viewer shows nothing new until the next keyframe, which it asks for at once; the host sends
  keyframes no closer than 500 ms apart, so the picture can stand still for up to about half a
  second. It happens only when packets are lost: in a test of several minutes over the
  internet none were. Intra refresh (each frame refreshing a strip of the picture instead of
  whole keyframes) would let the picture recover by itself.
- **Keyframes are slow to decode on Windows.** On an RTX 3060 the viewer took about 36 ms for a
  keyframe against 9 ms on average (the decoder copies each picture back to system memory, see
  [Windows hardware acceleration](windows-hardware-acceleration.md)). At 60 fps one
  picture per keyframe then stays on screen two or three refreshes longer (the worst gap
  between pictures was 55 to 70 ms against 17 ms on average): a slight hitch every 2 s, the
  keyframe period, rarely visible. `--keyframe-interval 4` on the host makes it half as
  frequent.
- **A lowered profile stays lowered.** When the encoder cannot keep the frame rate, the host
  lowers the frame rate (then the preset) but does not raise it again when the encoder would
  have room; the host types the profile to go back.
