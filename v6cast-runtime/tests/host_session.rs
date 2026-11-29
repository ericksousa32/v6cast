//! The host session end to end: QUIC on `[::1]`, a synthetic source on the
//! system clock, a fake encoder (and openh264 where the bytes matter), and
//! viewers written here from `v6cast-net` parts (the real viewer is S4).
//!
//! Tests start with `if !ipv6_or_skip() { return; }`; with
//! `V6CAST_REQUIRE_IPV6=1` (CI) a missing IPv6 loopback fails them instead.

use std::io::Write;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::codec::EncoderConfig;
use v6cast_media::{
    Backend, CodecError, EncodedFrame, FrameRate, Preset, Resolution, VideoEncoder, YuvFrame,
};
use v6cast_net::{Client, ClientConfig, GroupToken, NetError, Session};
use v6cast_protocol::{
    Codec, ControlMessage, Frame, KeyframeRequest, PresetRequest, Push, Reassembler, StreamConfig,
    TelemetryReport,
};
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    EncoderFactory, HostConfig, HostEvent, HostSession, HostVideo, LeaveReason, Segment,
    SessionSettings, SharedClock, SyntheticSource, SystemClock,
};

const TOKEN: &str = "a group token for the tests";
/// Longest wait for anything on loopback before a test fails.
const STEP: Duration = Duration::from_secs(5);

fn ipv6_or_skip() -> bool {
    let ok = std::net::UdpSocket::bind(SocketAddr::V6(loopback(0))).is_ok();
    if !ok {
        let message = "IPv6 loopback ([::1]) is not available";
        if std::env::var_os("V6CAST_REQUIRE_IPV6").is_some_and(|v| v != "0") {
            panic!("{message} and V6CAST_REQUIRE_IPV6 is set");
        }
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: {message}; the test did not run"
        );
    }
    ok
}

fn loopback(port: u16) -> SocketAddrV6 {
    SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)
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
        HostSession::start(&config, self.settings, video, Box::new(source), clock)
            .expect("host session starts")
    }
}

/// What a test viewer got.
#[derive(Debug)]
enum Got {
    Config(StreamConfig),
    Frame(Frame),
}

/// A viewer made of `v6cast-net` parts, driven from the test's own runtime.
struct Viewer {
    session: Session,
    reassembler: Reassembler,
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
                    ControlMessage::StreamConfig(c) => return Got::Config(c),
                    other => panic!("unexpected control message {other:?}"),
                },
                datagram = self.session.recv_datagram() => {
                    let datagram = datagram.expect("datagram");
                    if let Push::Complete(frame) =
                        self.reassembler.push_datagram(&datagram, Instant::now())
                    {
                        return Got::Frame(frame);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => panic!("nothing within {STEP:?}"),
            }
        }
    }

    async fn send(&self, msg: ControlMessage) {
        self.session.send_control(&msg).await.expect("send control");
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
    let host = HostSetup::new().start();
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
    let other = host.viewers().into_iter().find(|v| v.name == "b").unwrap();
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
        // only frames of the new size.
        let config = loop {
            match rt.block_on(v.next()) {
                Got::Config(c) => break c,
                Got::Frame(f) => assert_eq!(payload_size(&f.data), r(1920, 1080)),
            }
        };
        assert_eq!(config, want);
        let first = rt.block_on(v.next_frame());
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
