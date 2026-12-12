//! The host session end to end: QUIC on `[::1]` (on `127.0.0.1` where the
//! system has no IPv6), a synthetic source on the system clock, a fake
//! encoder (and openh264 where the bytes matter), and viewers written here
//! from `v6cast-net` parts (the real viewer is S4).
//!
//! Tests start with `if !ipv6_or_skip() { return; }`; with
//! `V6CAST_REQUIRE_IPV6=1` (CI) a missing IPv6 loopback fails them instead.

use std::io::Write;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use v6cast_media::codec::h264::{sps_payloads, sps_resolution};
use v6cast_media::codec::{open_decoder, BackendPreference, EncoderConfig};
use v6cast_media::{
    Backend, CodecError, EncodedFrame, FrameRate, Preset, Resolution, VideoDecoder, VideoEncoder,
    YuvFrame,
};
use v6cast_net::fanout::SinkError;
use v6cast_net::{Client, ClientConfig, DatagramSink, GroupToken, NetError, Session};
use v6cast_protocol::{
    AudioConfig, AudioOff, Codec, ControlMessage, Frame, KeyframeRequest, MediaKind, PresetRequest,
    Push, Reassembler, StreamConfig, TelemetryReport,
};
use v6cast_runtime::host_session::PRESET_EVENT_INTERVAL;
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AudioInput, AudioSetup, AutoEncoders, EncoderFactory, HostAudio, HostConfig, HostEvent,
    HostSession, HostVideo, LeaveReason, ScriptedAudio, Segment, SessionSettings, SharedClock,
    SinkWrapper, SyntheticSource, SystemClock,
};

const TOKEN: &str = "a group token for the tests";
/// Longest wait for anything on loopback before a test fails.
const STEP: Duration = Duration::from_secs(5);

/// Whether the tests can run: on `[::1]`, or where the system has no IPv6
/// on `127.0.0.1` through the host's dual-stack socket (see [`loopback`]).
/// With `V6CAST_REQUIRE_IPV6=1` (CI) a missing IPv6 loopback fails instead.
fn ipv6_or_skip() -> bool {
    if has_ipv6() {
        return true;
    }
    let message = "IPv6 loopback ([::1]) is not available";
    if std::env::var_os("V6CAST_REQUIRE_IPV6").is_some_and(|v| v != "0") {
        panic!("{message} and V6CAST_REQUIRE_IPV6 is set");
    }
    let ok = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).is_ok();
    let _ = writeln!(
        std::io::stderr(),
        "{message}: {}",
        if ok {
            "the test runs on 127.0.0.1"
        } else {
            "SKIPPED, the test did not run"
        }
    );
    ok
}

fn has_ipv6() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        std::net::UdpSocket::bind(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            0,
            0,
            0,
        )))
        .is_ok()
    })
}

/// `[::1]`, or `127.0.0.1` (mapped) where the system has no IPv6.
fn loopback(port: u16) -> SocketAddrV6 {
    let ip = if has_ipv6() {
        Ipv6Addr::LOCALHOST
    } else {
        std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped()
    };
    SocketAddrV6::new(ip, port, 0, 0)
}

fn r(w: u32, h: u32) -> Resolution {
    Resolution::new(w, h)
}

// ---------------------------------------------------------------------------
// A fake encoder whose frames say their size and number.
// ---------------------------------------------------------------------------

struct Fake {
    config: EncoderConfig,
    wants_idr: bool,
    count: u32,
}

/// Frame payload: width, height (u16 BE), frame number (u32 BE), filler.
fn fake_payload(size: Resolution, count: u32, keyframe: bool) -> Vec<u8> {
    let mut data = Vec::with_capacity(3000);
    data.extend_from_slice(&(size.width as u16).to_be_bytes());
    data.extend_from_slice(&(size.height as u16).to_be_bytes());
    data.extend_from_slice(&count.to_be_bytes());
    data.resize(if keyframe { 3000 } else { 300 }, 0xab);
    data
}

fn payload_size(data: &[u8]) -> Resolution {
    r(
        u32::from(u16::from_be_bytes([data[0], data[1]])),
        u32::from(u16::from_be_bytes([data[2], data[3]])),
    )
}

impl VideoEncoder for Fake {
    fn backend(&self) -> Backend {
        Backend::Software
    }
    fn config(&self) -> &EncoderConfig {
        &self.config
    }
    fn encode(&mut self, frame: &YuvFrame, ts: u64) -> Result<Option<EncodedFrame>, CodecError> {
        assert_eq!(frame.resolution(), self.config.resolution);
        let keyframe = std::mem::take(&mut self.wants_idr);
        self.count += 1;
        Ok(Some(EncodedFrame {
            data: fake_payload(self.config.resolution, self.count, keyframe),
            keyframe,
            timestamp_us: ts,
        }))
    }
    fn request_keyframe(&mut self) {
        self.wants_idr = true;
    }
    fn set_bitrate(&mut self, _bps: u32) -> Result<(), CodecError> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Fakes;

impl EncoderFactory for Fakes {
    fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        Ok(Box::new(Fake {
            config: config.clone(),
            wants_idr: true,
            count: 0,
        }))
    }
}

// ---------------------------------------------------------------------------
// Host and viewers
// ---------------------------------------------------------------------------

struct HostSetup {
    preset: Preset,
    rate: FrameRate,
    script: Vec<Segment>,
    factory: Box<dyn EncoderFactory>,
    settings: SessionSettings,
    audio: AudioSetup,
}

impl HostSetup {
    /// 640x368 moving at 30 fps, Native at 30 fps, fake encoder.
    fn new() -> Self {
        Self {
            preset: Preset::Native,
            rate: FrameRate::Fps30,
            script: vec![Segment::moving(Duration::ZERO, r(640, 368), 30)],
            factory: Box::new(Fakes),
            settings: SessionSettings::default(),
            audio: AudioSetup::Off(AudioOff::Disabled),
        }
    }

    fn start(self) -> HostSession {
        let clock: SharedClock = Arc::new(SystemClock);
        let mut config = HostConfig::new(0, GroupToken::new(TOKEN).unwrap(), "test host");
        config.bind = loopback(0);
        config.preset = self.preset;
        config.frame_rate = self.rate;
        let epoch = clock.epoch_now();
        let video = HostVideo::new(&config, epoch, self.factory, clock.now());
        let source = SyntheticSource::new(
            Arc::clone(&clock),
            epoch,
            self.script,
            output_for(self.preset),
        );
        HostSession::start_with_audio(
            &config,
            self.settings,
            video,
            Box::new(source),
            clock,
            self.audio,
        )
        .expect("host session starts")
    }
}

/// What a test viewer got.
#[derive(Debug)]
enum Got {
    Config(StreamConfig),
    /// A video frame.
    Frame(Frame),
    Audio(Frame),
}

/// A viewer made of `v6cast-net` parts, driven from the test's own runtime.
struct Viewer {
    session: Session,
    reassembler: Reassembler,
    /// The host's `AudioConfig`, kept when it comes (before the
    /// `StreamConfig`).
    audio: Option<AudioConfig>,
    /// Whether the `StreamConfig` came before the `AudioConfig`.
    audio_late: bool,
    /// Every `Audience` count received, in order.
    audience: Vec<u16>,
}

impl Viewer {
    async fn connect(host: SocketAddrV6, token: &str, name: &str) -> Result<Self, NetError> {
        let mut config = ClientConfig::new(GroupToken::new(token).unwrap());
        config.bind = loopback(0);
        config.name = name.into();
        let client = Client::new(config)?;
        let session = client.connect(loopback(host.port())).await?;
        Ok(Self {
            session,
            reassembler: Reassembler::default(),
            audio: None,
            audio_late: false,
            audience: Vec::new(),
        })
    }

    /// The next control message or complete frame; control first when both
    /// are there.
    async fn next(&mut self) -> Got {
        let deadline = tokio::time::Instant::now() + STEP;
        loop {
            tokio::select! {
                biased;
                msg = self.session.recv_control() => match msg.expect("control stream") {
                    ControlMessage::StreamConfig(c) => {
                        self.audio_late |= self.audio.is_none();
                        return Got::Config(c);
                    }
                    ControlMessage::AudioConfig(a) => self.audio = Some(a),
                    ControlMessage::Audience(a) => self.audience.push(a.viewers),
                    other => panic!("unexpected control message {other:?}"),
                },
                datagram = self.session.recv_datagram() => {
                    let datagram = datagram.expect("datagram");
                    if let Push::Complete(frame) =
                        self.reassembler.push_datagram(&datagram, Instant::now())
                    {
                        return match frame.kind {
                            MediaKind::Audio => Got::Audio(frame),
                            _ => Got::Frame(frame),
                        };
                    }
                }
                _ = tokio::time::sleep_until(deadline) => panic!("nothing within {STEP:?}"),
            }
        }
    }

    async fn send(&self, msg: ControlMessage) {
        self.session.send_control(&msg).await.expect("send control");
    }

    /// Reads on until the host says `viewers` watch.
    async fn audience_of(&mut self, viewers: u16) {
        let deadline = Instant::now() + STEP;
        while self.audience.last() != Some(&viewers) {
            assert!(
                Instant::now() < deadline,
                "no audience of {viewers} within {STEP:?}: {:?}",
                self.audience
            );
            self.next().await;
        }
    }

    async fn next_frame(&mut self) -> Frame {
        loop {
            if let Got::Frame(f) = self.next().await {
                return f;
            }
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Whether the viewer's connection ends within `limit`.
fn closed_within(rt: &tokio::runtime::Runtime, v: &Viewer, limit: Duration) -> bool {
    rt.block_on(async { tokio::time::timeout(limit, v.session.closed()).await })
        .is_ok()
}

/// Events until `want` matches one (returned), within `STEP`.
fn wait_event(host: &HostSession, want: impl Fn(&HostEvent) -> bool) -> HostEvent {
    let deadline = Instant::now() + STEP;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match host.events().recv_timeout(left) {
            Ok(e) if want(&e) => return e,
            Ok(_) => {}
            Err(_) => panic!("no such event within {STEP:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Joining and stopping
// ---------------------------------------------------------------------------

#[test]
fn a_viewer_gets_the_stream_config_then_an_idr() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "first"))
        .unwrap();
    let joined = wait_event(&host, |e| matches!(e, HostEvent::ViewerJoined { .. }));
    let HostEvent::ViewerJoined { name, .. } = joined else {
        unreachable!()
    };
    assert_eq!(name, "first");
    let Got::Config(config) = rt.block_on(v.next()) else {
        panic!("the StreamConfig comes first")
    };
    assert_eq!(v.audio, Some(AudioConfig::Off(AudioOff::Disabled)));
    assert!(
        !v.audio_late,
        "the AudioConfig comes before the StreamConfig"
    );
    assert_eq!(
        (
            config.preset,
            config.frame_rate,
            config.width,
            config.height
        ),
        (Preset::Native, FrameRate::Fps30, 640, 368)
    );
    let first = rt.block_on(v.next_frame());
    assert!(first.flags.is_keyframe(), "the first frame is an IDR");
    assert_eq!(payload_size(&first.data), r(640, 368));
    // Then frames in order: consecutive ids, increasing timestamps.
    let mut last = first;
    for _ in 0..10 {
        let f = rt.block_on(v.next_frame());
        assert_eq!(f.frame_id, last.frame_id.wrapping_add(1));
        assert!(f.timestamp_us > last.timestamp_us);
        last = f;
    }
    assert_eq!(host.stream_config(), Some(config));
    let viewers = host.viewers();
    assert_eq!(viewers.len(), 1);
    assert_eq!(viewers[0].name, "first");
    assert!(viewers[0].sent.is_some_and(|s| s.frames_sent >= 11));
    let report = host.stop().expect("stops cleanly");
    assert!(report.stats.broadcast.frames >= 11);
    assert_eq!(report.stats.viewers_joined, 1);
}

#[test]
fn a_viewer_gets_the_audio_config_then_audio_next_to_the_video() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    let audio = HostAudio::new(Box::new(RealTime::new(ScriptedAudio::tone(10.0, 0))));
    let opus = audio.config();
    setup.audio = AudioSetup::On(audio);
    let host = setup.start();
    assert_eq!(host.audio_config(), AudioConfig::Opus(opus));
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "listener"))
        .unwrap();
    let (mut video, mut audio) = (Vec::new(), Vec::new());
    let deadline = Instant::now() + STEP;
    while (video.is_empty() || audio.len() < 5) && Instant::now() < deadline {
        match rt.block_on(v.next()) {
            Got::Config(_) => {}
            Got::Frame(f) => video.push(f),
            Got::Audio(f) => audio.push(f),
        }
    }
    assert_eq!(v.audio, Some(AudioConfig::Opus(opus)));
    assert!(
        !v.audio_late,
        "the AudioConfig comes before the StreamConfig"
    );
    assert_eq!(opus.bitrate_bps, 128_000);
    assert_eq!(
        (opus.sample_rate, opus.channels, opus.frame_us),
        (48_000, 2, 10_000)
    );
    assert!(!video.is_empty(), "the video goes on");
    assert!(audio.len() >= 5, "only {} audio frames", audio.len());
    for pair in audio.windows(2) {
        assert!(pair[1].timestamp_us > pair[0].timestamp_us, "in order");
        assert_eq!((pair[1].timestamp_us - pair[0].timestamp_us) % 10_000, 0);
    }
    assert!(
        audio.iter().all(|f| f.data.len() > 2),
        "no silent packets sent"
    );
    let report = host.stop().expect("stops cleanly");
    assert!(report.audio.packets >= 5);
    assert_eq!(report.audio.queue_drops, 0);
    assert!(report.stats.audio.deliveries >= audio.len() as u64);
}

/// Scripted audio handed out at the pace a capture gives it: one 10 ms
/// chunk every 10 ms.
struct RealTime {
    inner: ScriptedAudio,
    next: Instant,
}

impl RealTime {
    fn new(inner: ScriptedAudio) -> Self {
        Self {
            inner,
            next: Instant::now(),
        }
    }
}

impl AudioInput for RealTime {
    fn recv_timeout(&mut self, timeout: Duration) -> Option<v6cast_media::audio::AudioChunk> {
        let wait = self.next.saturating_duration_since(Instant::now());
        if wait > timeout {
            std::thread::sleep(timeout);
            return None;
        }
        std::thread::sleep(wait);
        self.next += Duration::from_millis(10);
        self.inner.recv_timeout(timeout)
    }
}

#[test]
fn stopping_the_host_disconnects_every_viewer_promptly() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut viewers: Vec<Viewer> = (0..3)
        .map(|i| {
            rt.block_on(Viewer::connect(addr, TOKEN, &format!("v{i}")))
                .unwrap()
        })
        .collect();
    for v in &mut viewers {
        rt.block_on(v.next_frame());
    }
    let started = Instant::now();
    host.stop().expect("stops cleanly");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "stop took {took:?}");
    for v in &viewers {
        assert!(closed_within(&rt, v, STEP), "the viewer saw the host go");
    }
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_viewer_that_leaves_is_reported_and_removed() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "leaving"))
        .unwrap();
    rt.block_on(v.next_frame());
    v.session.close();
    let left = wait_event(&host, |e| matches!(e, HostEvent::ViewerLeft { .. }));
    assert!(matches!(
        left,
        HostEvent::ViewerLeft {
            reason: LeaveReason::Disconnected,
            ..
        }
    ));
    assert!(host.viewers().is_empty());
    assert_eq!(host.stats().viewers_left, 1);
    host.stop().unwrap();
}

#[test]
fn dropping_the_session_stops_it() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "v"))
        .unwrap();
    rt.block_on(v.next_frame());
    let started = Instant::now();
    drop(host);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(closed_within(&rt, &v, STEP));
}

// ---------------------------------------------------------------------------
// Control messages from viewers
// ---------------------------------------------------------------------------

/// Frames until the next IDR, within `limit`; `None` if none came.
fn idr_within(rt: &tokio::runtime::Runtime, v: &mut Viewer, limit: Duration) -> Option<Frame> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        let f = rt.block_on(v.next_frame());
        if f.flags.is_keyframe() {
            return Some(f);
        }
    }
    None
}

/// Frames for `period`; returns the IDRs among them.
fn idrs_during(rt: &tokio::runtime::Runtime, v: &mut Viewer, period: Duration) -> Vec<Frame> {
    let end = Instant::now() + period;
    let mut idrs = Vec::new();
    while Instant::now() < end {
        let f = rt.block_on(v.next_frame());
        if f.flags.is_keyframe() {
            idrs.push(f);
        }
    }
    idrs
}

#[test]
fn a_keyframe_request_is_served_and_one_an_idr_answered_is_dropped() {
    if !ipv6_or_skip() {
        return;
    }
    // A wide floor: the covered request below is read well inside it even
    // on a loaded machine (with the default 100 ms it was not, on one CPU).
    let mut setup = HostSetup::new();
    setup.settings.min_cover_window = Duration::from_millis(400);
    let host = setup.start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "asker"))
        .unwrap();
    idr_within(&rt, &mut v, STEP).expect("the joining IDR");
    // 700 ms after the last IDR: past the 500 ms spacing, well before the
    // 2 s period. (A join can bring two IDRs: the stream's first one, if
    // the viewer was in time for it, and the one its join asked for.)
    let mut last_idr = Instant::now();
    let mut last = 0;
    while last_idr.elapsed() < Duration::from_millis(700) {
        let f = rt.block_on(v.next_frame());
        if f.flags.is_keyframe() {
            last_idr = Instant::now();
        }
        last = f.frame_id;
    }
    rt.block_on(v.send(ControlMessage::KeyframeRequest(KeyframeRequest {
        last_complete_frame_id: Some(last),
    })));
    let asked_at = Instant::now();
    let served = idr_within(&rt, &mut v, Duration::from_millis(400)).expect("an IDR on request");
    let took = asked_at.elapsed();
    // At the next tick (30 fps), plus room for a loaded machine.
    assert!(
        took <= Duration::from_nanos(33_333_334) + Duration::from_millis(100),
        "IDR {took:?} after the request"
    );
    // The same loss reported again, sent before this viewer could have the
    // IDR as far as the host can tell: dropped.
    rt.block_on(v.send(ControlMessage::KeyframeRequest(KeyframeRequest {
        last_complete_frame_id: Some(last),
    })));
    let extra = idrs_during(&rt, &mut v, Duration::from_millis(700));
    assert!(extra.is_empty(), "a covered request made an IDR: {extra:?}");
    let info = host.viewers().remove(0);
    assert_eq!((info.keyframe_requests, info.covered_requests), (2, 1));
    // A loss after that IDR is a new one: served (the spacing has passed).
    rt.block_on(v.send(ControlMessage::KeyframeRequest(KeyframeRequest {
        last_complete_frame_id: Some(served.frame_id),
    })));
    assert!(idr_within(&rt, &mut v, Duration::from_millis(400)).is_some());
    let stats = host.stop().unwrap().stats;
    assert_eq!((stats.keyframe_requests, stats.covered_requests), (3, 1));
    eprintln!("IDR {took:?} after the request");
}

#[test]
fn a_keyframe_request_flood_puts_one_ask_in_the_queue() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "flood"))
        .unwrap();
    let last = idr_within(&rt, &mut v, STEP)
        .expect("the joining IDR")
        .frame_id;
    // Ids ahead of anything sent: no IDR covers these, each one is a reason
    // to ask.
    let request = ControlMessage::KeyframeRequest(KeyframeRequest {
        last_complete_frame_id: Some(last.wrapping_add(1 << 20)),
    });
    rt.block_on(async {
        for _ in 0..300 {
            v.send(request.clone()).await;
        }
    });
    let deadline = Instant::now() + STEP;
    while host.viewers().remove(0).keyframe_requests < 300 {
        assert!(Instant::now() < deadline, "the requests never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    let stats = host.stop().unwrap().stats;
    eprintln!("{stats:?}");
    assert_eq!((stats.keyframe_requests, stats.covered_requests), (300, 0));
    // Only an IDR going out ends a pending ask: at most one more ask than
    // IDRs sent.
    assert!(
        stats.keyframes_asked <= stats.broadcast.keyframes + 1,
        "{} asks for {} IDRs",
        stats.keyframes_asked,
        stats.broadcast.keyframes
    );
}

#[test]
fn the_cover_window_floor_comes_from_the_settings() {
    if !ipv6_or_skip() {
        return;
    }
    // A stale request, 150 ms after an IDR newer than its last frame:
    // inside a 500 ms floor it is covered, with no floor (loopback, a
    // window of twice a sub-millisecond RTT) it is served.
    for (floor, covered) in [(Duration::from_millis(500), 1), (Duration::ZERO, 0)] {
        let mut setup = HostSetup::new();
        setup.settings.min_cover_window = floor;
        let host = setup.start();
        let rt = runtime();
        let mut v = rt
            .block_on(Viewer::connect(host.local_addr(), TOKEN, "asker"))
            .unwrap();
        idr_within(&rt, &mut v, STEP).expect("the joining IDR");
        // An IDR sent for sure after the join: asked for once the spacing
        // has passed (as in the test above).
        let mut last_idr = Instant::now();
        let mut last = 0;
        while last_idr.elapsed() < Duration::from_millis(700) {
            let f = rt.block_on(v.next_frame());
            if f.flags.is_keyframe() {
                last_idr = Instant::now();
            }
            last = f.frame_id;
        }
        rt.block_on(v.send(ControlMessage::KeyframeRequest(KeyframeRequest {
            last_complete_frame_id: Some(last),
        })));
        let idr = idr_within(&rt, &mut v, Duration::from_millis(400)).expect("an IDR on request");
        assert!(idrs_during(&rt, &mut v, Duration::from_millis(150)).is_empty());
        rt.block_on(v.send(ControlMessage::KeyframeRequest(KeyframeRequest {
            last_complete_frame_id: Some(idr.frame_id.wrapping_sub(1)),
        })));
        let deadline = Instant::now() + STEP;
        let info = loop {
            let info = host.viewers().remove(0);
            if info.keyframe_requests == 2 {
                break info;
            }
            assert!(Instant::now() < deadline, "the request never arrived");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(info.covered_requests, covered, "floor {floor:?}");
        host.stop().unwrap();
    }
}

#[test]
fn telemetry_reports_are_kept_per_viewer() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let a = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "a"))
        .unwrap();
    let b = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "b"))
        .unwrap();
    let report = TelemetryReport {
        rtt_us: 1_234,
        jitter_us: 56,
        loss_ppm: 7_000,
        bandwidth_bps: 8_000_000,
    };
    rt.block_on(a.send(ControlMessage::TelemetryReport(report)));
    let deadline = Instant::now() + STEP;
    let info = loop {
        let viewers = host.viewers();
        if let Some(v) = viewers
            .iter()
            .find(|v| v.name == "a" && v.telemetry.is_some())
        {
            break v.clone();
        }
        assert!(Instant::now() < deadline, "the report never arrived");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(info.telemetry, Some(report));
    assert!(info.telemetry_at.is_some());
    // `connect` returns at the handshake; the host may not list "b" yet.
    let other = loop {
        if let Some(v) = host.viewers().into_iter().find(|v| v.name == "b") {
            break v;
        }
        assert!(Instant::now() < deadline, "viewer b never joined");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(other.telemetry, None);
    drop(b);
    host.stop().unwrap();
}

#[test]
fn a_preset_request_is_reported_not_applied() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "wants 720p60"))
        .unwrap();
    let Got::Config(before) = rt.block_on(v.next()) else {
        panic!("config first")
    };
    rt.block_on(v.send(ControlMessage::PresetRequest(PresetRequest {
        preset: Preset::P720,
        frame_rate: FrameRate::Fps60,
    })));
    // Nonsense from a viewer is ignored, the viewer stays.
    rt.block_on(v.send(ControlMessage::StreamConfig(StreamConfig {
        preset: Preset::P1440,
        frame_rate: FrameRate::Fps60,
        width: 2560,
        height: 1440,
        codec: Codec::H264,
    })));
    let event = wait_event(&host, |e| matches!(e, HostEvent::PresetRequested { .. }));
    assert!(matches!(
        event,
        HostEvent::PresetRequested {
            preset: Preset::P720,
            frame_rate: FrameRate::Fps60,
            ..
        }
    ));
    // Nothing changes: no new config, same stream.
    let end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < end {
        if let Got::Config(c) = rt.block_on(v.next()) {
            panic!("the stream changed: {c:?}");
        }
    }
    assert_eq!(host.stream_config(), Some(before));
    let info = host.viewers().remove(0);
    assert_eq!((info.preset_requests, info.ignored_messages), (1, 1));
    host.stop().unwrap();
}

#[test]
fn preset_requests_in_a_burst_give_one_event_now_and_the_latest_later() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "picky"))
        .unwrap();
    let ask = |preset| {
        ControlMessage::PresetRequest(PresetRequest {
            preset,
            frame_rate: FrameRate::Fps60,
        })
    };
    let sent_at = Instant::now();
    rt.block_on(async {
        for preset in [Preset::P720, Preset::P1080, Preset::P1440] {
            v.send(ask(preset)).await;
        }
    });
    let is_preset = |e: &HostEvent| matches!(e, HostEvent::PresetRequested { .. });
    let first = wait_event(&host, is_preset);
    assert!(
        matches!(
            first,
            HostEvent::PresetRequested {
                preset: Preset::P720,
                ..
            }
        ),
        "{first:?}"
    );
    // The other two are held back; the latest is reported one interval
    // after the first event.
    let second = wait_event(&host, is_preset);
    let took = sent_at.elapsed();
    assert!(
        matches!(
            second,
            HostEvent::PresetRequested {
                preset: Preset::P1440,
                ..
            }
        ),
        "{second:?}"
    );
    assert!(took >= PRESET_EVENT_INTERVAL, "{took:?}");
    std::thread::sleep(PRESET_EVENT_INTERVAL + Duration::from_millis(200));
    let more: Vec<HostEvent> = host.events().try_iter().filter(is_preset).collect();
    assert!(more.is_empty(), "{more:?}");
    let info = host.viewers().remove(0);
    assert_eq!(info.preset_requests, 3);
    assert_eq!(
        info.preset_request,
        Some(PresetRequest {
            preset: Preset::P1440,
            frame_rate: FrameRate::Fps60,
        })
    );
    host.stop().unwrap();
}

// ---------------------------------------------------------------------------
// Profile changes by the host
// ---------------------------------------------------------------------------

#[test]
fn a_profile_change_reaches_every_viewer_before_its_frames() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    setup.preset = Preset::P1080;
    setup.script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut viewers: Vec<Viewer> = ["a", "b"]
        .iter()
        .map(|n| rt.block_on(Viewer::connect(addr, TOKEN, n)).unwrap())
        .collect();
    for v in &mut viewers {
        let Got::Config(c) = rt.block_on(v.next()) else {
            panic!("config first")
        };
        assert_eq!((c.width, c.height), (1920, 1080));
        assert!(rt.block_on(v.next_frame()).flags.is_keyframe());
    }
    host.set_profile(Preset::P720, FrameRate::Fps60);
    let want = StreamConfig {
        preset: Preset::P720,
        frame_rate: FrameRate::Fps60,
        width: 1280,
        height: 720,
        codec: Codec::H264,
    };
    for v in &mut viewers {
        // Frames of the old stream, then the new config, then its IDR and
        // only frames of the new size. Config and frames travel apart: a
        // viewer can read the config before the last frames of the old
        // size, never a frame of the new size before its IDR.
        let config = loop {
            match rt.block_on(v.next()) {
                Got::Config(c) => break c,
                Got::Frame(f) => assert_eq!(payload_size(&f.data), r(1920, 1080)),
                Got::Audio(_) => panic!("no audio in this test"),
            }
        };
        assert_eq!(config, want);
        let first = loop {
            let f = rt.block_on(v.next_frame());
            if payload_size(&f.data) != r(1920, 1080) {
                break f;
            }
        };
        assert_eq!(payload_size(&first.data), r(1280, 720));
        assert!(
            first.flags.is_keyframe(),
            "the new stream starts with an IDR"
        );
        for _ in 0..20 {
            let f = rt.block_on(v.next_frame());
            assert_eq!(payload_size(&f.data), r(1280, 720));
        }
    }
    assert_eq!(host.stream_config(), Some(want));
    wait_event(&host, |e| *e == HostEvent::StreamStarted(want));
    // The host can ask for an IDR for everyone (within the spacing).
    host.request_keyframe();
    for v in &mut viewers {
        assert!(idr_within(&rt, v, Duration::from_millis(800)).is_some());
    }
    host.stop().unwrap();
}

// ---------------------------------------------------------------------------
// Several viewers, late joins, leaves, wrong tokens
// ---------------------------------------------------------------------------

/// `count` frames, after the first IDR.
fn frames_from_idr(rt: &tokio::runtime::Runtime, v: &mut Viewer, count: usize) -> Vec<Frame> {
    let first = idr_within(rt, v, STEP).expect("an IDR");
    let mut out = vec![first];
    while out.len() < count {
        out.push(rt.block_on(v.next_frame()));
    }
    out
}

fn assert_contiguous(frames: &[Frame], who: &str) {
    for w in frames.windows(2) {
        assert_eq!(
            w[1].frame_id,
            w[0].frame_id.wrapping_add(1),
            "{who}: a gap after frame {}",
            w[0].frame_id
        );
        assert!(w[1].timestamp_us > w[0].timestamp_us, "{who}: timestamps");
    }
}

#[test]
fn three_viewers_receive_the_same_frames() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut viewers: Vec<Viewer> = (0..3)
        .map(|i| {
            rt.block_on(Viewer::connect(addr, TOKEN, &format!("v{i}")))
                .unwrap()
        })
        .collect();
    let runs: Vec<Vec<Frame>> = viewers
        .iter_mut()
        // Viewers that join after another's IDR wait for the next one, up
        // to the 500 ms spacing (15 frames) later.
        .map(|v| frames_from_idr(&rt, v, 70))
        .collect();
    for (i, run) in runs.iter().enumerate() {
        assert_contiguous(run, &format!("v{i}"));
    }
    // From the latest first frame on, everyone got the very same frames.
    let start = runs.iter().map(|r| r[0].frame_id).max().unwrap();
    let common: Vec<Vec<&Frame>> = runs
        .iter()
        .map(|r| r.iter().filter(|f| f.frame_id >= start).collect())
        .collect();
    let n = common.iter().map(Vec::len).min().unwrap();
    assert!(n >= 30, "{n} frames in common");
    for i in 0..n {
        let f = common[0][i];
        for other in &common[1..] {
            let g = other[i];
            assert_eq!((g.frame_id, g.timestamp_us), (f.frame_id, f.timestamp_us));
            assert_eq!(g.data, f.data);
            assert_eq!(g.flags, f.flags);
        }
    }
    assert_eq!(host.viewers().len(), 3);
    host.stop().unwrap();
}

#[test]
fn a_late_viewer_gets_the_config_then_an_idr_within_a_tick() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let mut early = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "early"))
        .unwrap();
    // Let the stream run past the keyframe spacing since its last IDR.
    let mut last_idr = Instant::now();
    while last_idr.elapsed() < Duration::from_millis(700) {
        if rt.block_on(early.next_frame()).flags.is_keyframe() {
            last_idr = Instant::now();
        }
    }
    let connecting = Instant::now();
    let mut late = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "late"))
        .unwrap();
    let connected = Instant::now();
    let Got::Config(config) = rt.block_on(late.next()) else {
        panic!("the StreamConfig comes first")
    };
    assert_eq!(Some(config), host.stream_config());
    let first = rt.block_on(late.next_frame());
    let took = connected.elapsed();
    assert!(first.flags.is_keyframe(), "the first frame is an IDR");
    // One tick at 30 fps, plus room for a loaded machine.
    let tick = Duration::from_nanos(33_333_334);
    assert!(
        took <= tick + Duration::from_millis(100),
        "IDR {took:?} after the handshake"
    );
    eprintln!(
        "handshake {:?}, then IDR after {took:?}",
        connected - connecting
    );
    // The early viewer was not disturbed: one IDR, no new stream.
    let more = frames_from_idr(&rt, &mut early, 10);
    assert_contiguous(&more, "early");
    host.stop().unwrap();
}

#[test]
fn a_viewer_leaving_mid_stream_does_not_affect_the_others() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut stays = rt.block_on(Viewer::connect(addr, TOKEN, "stays")).unwrap();
    let mut goes = rt.block_on(Viewer::connect(addr, TOKEN, "goes")).unwrap();
    let mut run = frames_from_idr(&rt, &mut stays, 10);
    frames_from_idr(&rt, &mut goes, 5);
    goes.session.close();
    drop(goes);
    wait_event(&host, |e| {
        matches!(
            e,
            HostEvent::ViewerLeft {
                reason: LeaveReason::Disconnected,
                ..
            }
        )
    });
    while run.len() < 40 {
        match rt.block_on(stays.next()) {
            Got::Frame(f) => run.push(f),
            Got::Config(c) => panic!("a new stream: {c:?}"),
            Got::Audio(_) => panic!("no audio in this test"),
        }
    }
    assert_contiguous(&run, "stays");
    let viewers = host.viewers();
    assert_eq!(viewers.len(), 1);
    assert_eq!(viewers[0].name, "stays");
    host.stop().unwrap();
}

#[test]
fn every_viewer_is_told_how_many_watch() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut first = rt.block_on(Viewer::connect(addr, TOKEN, "first")).unwrap();
    rt.block_on(first.audience_of(1));
    let mut second = rt.block_on(Viewer::connect(addr, TOKEN, "second")).unwrap();
    rt.block_on(second.audience_of(2));
    assert_eq!(second.audience, [2], "told once, itself included");
    rt.block_on(first.audience_of(2));
    second.session.close();
    drop(second);
    rt.block_on(first.audience_of(1));
    assert_eq!(first.audience, [1, 2, 1]);
    host.stop().unwrap();
}

#[test]
fn a_wrong_token_is_refused_and_the_stream_goes_on() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut good = rt.block_on(Viewer::connect(addr, TOKEN, "good")).unwrap();
    let mut run = frames_from_idr(&rt, &mut good, 5);
    let wrong = rt.block_on(Viewer::connect(addr, "not the group token at all", "bad"));
    assert!(
        matches!(wrong, Err(NetError::AuthRejected)),
        "{:?}",
        wrong.err()
    );
    while run.len() < 30 {
        run.push(rt.block_on(good.next_frame()));
    }
    assert_contiguous(&run, "good");
    let joined: Vec<HostEvent> = host.events().try_iter().collect();
    let names: Vec<&str> = joined
        .iter()
        .filter_map(|e| match e {
            HostEvent::ViewerJoined { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, vec!["good"]);
    assert_eq!(host.viewers().len(), 1);
    assert_eq!(host.stop().unwrap().stats.viewers_joined, 1);
}

// ---------------------------------------------------------------------------
// Loss and slow viewers, through a wrapped datagram sink
// ---------------------------------------------------------------------------

/// Drops every `nth` datagram, or keeps the buffer full (`nth == 0`), for
/// the viewer named `victim`.
struct Faulty {
    inner: Arc<Session>,
    nth: usize,
    seen: AtomicUsize,
}

impl DatagramSink for Faulty {
    fn send_space(&self) -> usize {
        if self.nth == 0 {
            0
        } else {
            self.inner.send_space()
        }
    }
    fn send(&self, datagram: Bytes) -> Result<(), SinkError> {
        let n = self.seen.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(self.nth) {
            return Ok(()); // lost on the way
        }
        DatagramSink::send(&*self.inner, datagram)
    }
    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

fn faulty_for(victim: &'static str, nth: usize) -> SinkWrapper {
    Arc::new(move |session: Arc<Session>| -> Arc<dyn DatagramSink> {
        if session.peer_name() == victim {
            Arc::new(Faulty {
                inner: session,
                nth,
                seen: AtomicUsize::new(0),
            })
        } else {
            session
        }
    })
}

#[test]
fn lost_datagrams_are_recovered_with_keyframe_requests() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    // 1 datagram in 20: 5 % loss.
    setup.settings.sink = Some(faulty_for("lossy", 20));
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut lossy = rt.block_on(Viewer::connect(addr, TOKEN, "lossy")).unwrap();
    let mut clean = rt.block_on(Viewer::connect(addr, TOKEN, "clean")).unwrap();
    let first = idr_within(&rt, &mut lossy, STEP).expect("an IDR");
    // A viewer as S4 will be: on a gap, ask for an IDR with the last
    // complete frame, and wait for it; if that IDR is lost too, ask again
    // (here every 100 ms: outside the 50 ms cover window, so served).
    let mut last = first.frame_id;
    let mut waiting_since: Option<Instant> = None;
    let mut asked_at = Instant::now();
    let mut asks = 0;
    let mut recoveries = Vec::new();
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        let f = rt.block_on(lossy.next_frame());
        if let Some(since) = waiting_since {
            if f.flags.is_keyframe() {
                recoveries.push(since.elapsed());
                waiting_since = None;
                last = f.frame_id;
            } else if asked_at.elapsed() >= Duration::from_millis(100) {
                rt.block_on(lossy.send(ControlMessage::KeyframeRequest(KeyframeRequest {
                    last_complete_frame_id: Some(last),
                })));
                asked_at = Instant::now();
                asks += 1;
            }
            continue;
        }
        if f.frame_id != last.wrapping_add(1) && !f.flags.is_keyframe() {
            rt.block_on(lossy.send(ControlMessage::KeyframeRequest(KeyframeRequest {
                last_complete_frame_id: Some(last),
            })));
            waiting_since = Some(Instant::now());
            asked_at = Instant::now();
            asks += 1;
            continue;
        }
        last = f.frame_id;
    }
    assert!(recoveries.len() >= 2, "recoveries: {recoveries:?}");
    // Each one by the next IDR: within the 500 ms spacing plus a tick and
    // some room.
    for took in &recoveries {
        assert!(*took < Duration::from_millis(800), "{recoveries:?}");
    }
    // The clean viewer lost nothing.
    let run = frames_from_idr(&rt, &mut clean, 30);
    assert_contiguous(&run, "clean");
    // Every request reached the host (the last one may still be on the way).
    let deadline = Instant::now() + STEP;
    loop {
        let info = host
            .viewers()
            .into_iter()
            .find(|v| v.name == "lossy")
            .unwrap();
        if info.keyframe_requests == asks {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{} of {asks} requests",
            info.keyframe_requests
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!("recoveries {recoveries:?} after {asks} requests");
    host.stop().unwrap();
}

#[test]
fn a_viewer_with_a_full_buffer_does_not_hold_the_others() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    setup.settings.sink = Some(faulty_for("stuck", 0));
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let _stuck = rt.block_on(Viewer::connect(addr, TOKEN, "stuck")).unwrap();
    let mut fine = rt.block_on(Viewer::connect(addr, TOKEN, "fine")).unwrap();
    let started = Instant::now();
    let run = frames_from_idr(&rt, &mut fine, 45);
    let took = started.elapsed();
    assert_contiguous(&run, "fine");
    // 45 frames at 30 fps: about 1.5 s, the cadence was kept.
    assert!(took < Duration::from_millis(2200), "{took:?}");
    // The stuck viewer keeps asking for IDRs through the fan-out; they stay
    // at one per spacing (500 ms) at most.
    let idrs = run.iter().filter(|f| f.flags.is_keyframe()).count();
    assert!(idrs <= 5, "{idrs} IDRs in {took:?}");
    let stuck = host
        .viewers()
        .into_iter()
        .find(|v| v.name == "stuck")
        .unwrap();
    let sent = stuck.sent.expect("in the fan-out");
    assert_eq!(sent.frames_sent, 0);
    assert!(sent.frames_skipped >= 40);
    host.stop().unwrap();
}

#[test]
fn a_slow_event_reader_loses_events_not_the_stream() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    setup.settings.event_queue = 1;
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut viewers: Vec<Viewer> = (0..3)
        .map(|i| {
            rt.block_on(Viewer::connect(addr, TOKEN, &format!("v{i}")))
                .unwrap()
        })
        .collect();
    for v in &mut viewers {
        assert_contiguous(&frames_from_idr(&rt, v, 10), "viewer");
    }
    assert!(host.stats().dropped_events >= 1);
    host.stop().unwrap();
}

// ---------------------------------------------------------------------------
// A real encoder: the IDR after a StreamConfig carries that size
// ---------------------------------------------------------------------------

#[test]
fn an_openh264_stream_matches_its_stream_config_and_decodes() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    setup.factory = Box::new(AutoEncoders(BackendPreference::SoftwareOnly));
    let host = setup.start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "decoder"))
        .unwrap();
    let Got::Config(config) = rt.block_on(v.next()) else {
        panic!("config first")
    };
    assert_eq!((config.width, config.height), (640, 368));
    let frames = frames_from_idr(&rt, &mut v, 15);
    let sps = sps_payloads(&frames[0].data);
    assert_eq!(
        sps_resolution(sps[0]),
        Some(r(u32::from(config.width), u32::from(config.height)))
    );
    let mut decoder = open_decoder(BackendPreference::SoftwareOnly).unwrap();
    let mut pictures = 0;
    for f in &frames {
        if let Some(p) = decoder.decode(&f.data).expect("decodes") {
            assert_eq!(p.resolution(), r(640, 368));
            pictures += 1;
        }
    }
    assert_eq!(pictures, frames.len());
    host.stop().unwrap();
}
