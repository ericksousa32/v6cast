//! QA tests for the S3 host session, through the public API only.
//!
//! Needs two dev-dependencies for the raw QUIC viewer (a client that can
//! shrink its flow-control window or send malformed control frames):
//! `quinn = { version = "0.11.12", default-features = false, features = ["runtime-tokio", "rustls-ring"] }`
//! and `rustls = { version = "0.23", default-features = false, features = ["ring", "std"] }`.
#![allow(dead_code, clippy::type_complexity)]

use std::collections::HashMap;
use std::io::Write;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use quinn::crypto::rustls::QuicClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use v6cast_media::codec::h264::{sps_payloads, sps_resolution};
use v6cast_media::codec::EncoderConfig;
use v6cast_media::{
    Backend, CodecError, EncodedFrame, FrameRate, Preset, Resolution, VideoDecoder, VideoEncoder,
    YuvFrame,
};
use v6cast_net::fanout::SinkError;
use v6cast_net::{
    BroadcastReport, Client, ClientConfig, DatagramSink, FanOut, GroupToken, NetError, Session,
};
use v6cast_protocol::control::PROOF_LEN;
use v6cast_protocol::{
    Audience, Codec, ControlMessage, Frame, Hello, HelloAck, KeyframeRequest, MediaFlags,
    PresetRequest, Push, Reassembler, StreamConfig, TelemetryReport, CONTROL_VERSION,
    IPV6_SAFE_DATAGRAM,
};
use v6cast_runtime::keyframe_cover::{cover_window, MAX_COVER_WINDOW, MIN_COVER_WINDOW};
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    EncodedVideo, EncoderFactory, HostConfig, HostEvent, HostSession, HostVideo, KeyframeCover,
    LeaveReason, Segment, SessionError, SessionSettings, SharedClock, SinkWrapper, SyntheticSource,
    SystemClock, VideoBroadcaster,
};

const TOKEN: &str = "a group token for the tests";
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
                    // Sent before the StreamConfig; S3 has no audio.
                    ControlMessage::AudioConfig(_) => {}
                    // How many watch: not what these tests look at.
                    ControlMessage::Audience(_) => {}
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

impl HostSetup {
    /// A 1920x1080 source, P1080 at 30 fps: P720 gives another size.
    fn big() -> Self {
        let mut s = Self::new();
        s.preset = Preset::P1080;
        s.script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
        s
    }
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

// ---------------------------------------------------------------------------
// A viewer that reads in the background and logs what it got and when
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Log {
    items: Vec<(Instant, Got)>,
    closed_at: Option<Instant>,
}

struct Reading {
    log: Arc<Mutex<Log>>,
    stop: Arc<AtomicBool>,
    leave: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<Viewer>,
}

fn spawn_reader(rt: &tokio::runtime::Runtime, mut v: Viewer) -> Reading {
    let log = Arc::new(Mutex::new(Log::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let leave = Arc::new(AtomicBool::new(false));
    let (l, s, lv) = (Arc::clone(&log), Arc::clone(&stop), Arc::clone(&leave));
    let task = rt.spawn(async move {
        while !s.load(Ordering::Relaxed) {
            if lv.load(Ordering::Relaxed) {
                v.session.close();
                break;
            }
            tokio::select! {
                msg = v.session.recv_control() => match msg {
                    Ok(ControlMessage::StreamConfig(c)) =>
                        l.lock().unwrap().items.push((Instant::now(), Got::Config(c))),
                    Ok(_) => {}
                    Err(_) => { l.lock().unwrap().closed_at = Some(Instant::now()); break; }
                },
                d = v.session.recv_datagram() => match d {
                    Ok(d) => if let Push::Complete(f) = v.reassembler.push_datagram(&d, Instant::now()) {
                        l.lock().unwrap().items.push((Instant::now(), Got::Frame(f)));
                    },
                    Err(_) => { l.lock().unwrap().closed_at = Some(Instant::now()); break; }
                },
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        v
    });
    Reading {
        log,
        stop,
        leave,
        task,
    }
}

impl Reading {
    fn finish(self, rt: &tokio::runtime::Runtime) -> (Vec<(Instant, Got)>, Option<Instant>) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = rt.block_on(self.task);
        let mut l = self.log.lock().unwrap();
        (std::mem::take(&mut l.items), l.closed_at)
    }
    fn frames(&self) -> usize {
        self.log
            .lock()
            .unwrap()
            .items
            .iter()
            .filter(|(_, g)| matches!(g, Got::Frame(_)))
            .count()
    }
}

/// Largest gap between consecutive frames, after the first IDR.
fn max_gap(items: &[(Instant, Got)]) -> Duration {
    let times: Vec<Instant> = items
        .iter()
        .filter_map(|(t, g)| matches!(g, Got::Frame(_)).then_some(*t))
        .collect();
    times
        .windows(2)
        .map(|w| w[1] - w[0])
        .max()
        .unwrap_or_default()
}

fn frame_size(f: &Frame) -> Resolution {
    payload_size(&f.data)
}

// ---------------------------------------------------------------------------
// A raw QUIC viewer: can shrink its flow-control window, never read, send
// malformed control frames.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

struct Raw {
    _ep: quinn::Endpoint,
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    /// `None` when the HelloAck was not read (`read_ack == false`).
    ack: Option<HelloAck>,
}

async fn read_frame(recv: &mut quinn::RecvStream) -> Result<ControlMessage, String> {
    let mut prefix = [0u8; 4];
    recv.read_exact(&mut prefix)
        .await
        .map_err(|e| e.to_string())?;
    let len = ControlMessage::body_len(prefix).map_err(|e| e.to_string())?;
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    ControlMessage::decode_body(&body).map_err(|e| e.to_string())
}

/// A client endpoint on `[::1]`. Not `quinn::Endpoint::client`, which
/// makes the socket dual-stack: on the Windows CI runner that endpoint fails
/// with os error 10022 (invalid argument). A plain IPv6-only socket works
/// there, like the one `v6cast-net` binds.
fn raw_endpoint() -> std::io::Result<quinn::Endpoint> {
    let socket = std::net::UdpSocket::bind(SocketAddr::V6(loopback(0)))?;
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
}

impl Raw {
    /// Connects and sends a Hello. `window`: this side's stream receive
    /// window in bytes (`None`: the default).
    async fn connect(
        host: SocketAddrV6,
        token: &[u8],
        name: &str,
        window: Option<u32>,
        read_ack: bool,
    ) -> Result<Raw, String> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![v6cast_net::tls::ALPN.to_vec()];
        let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
        let mut t = quinn::TransportConfig::default();
        t.max_concurrent_bidi_streams(quinn::VarInt::from_u32(0))
            .max_concurrent_uni_streams(quinn::VarInt::from_u32(0))
            .keep_alive_interval(Some(Duration::from_secs(2)));
        if let Some(w) = window {
            t.stream_receive_window(quinn::VarInt::from_u32(w));
        }
        cfg.transport_config(Arc::new(t));
        let mut ep = raw_endpoint().map_err(|e| e.to_string())?;
        ep.set_default_client_config(cfg);
        let conn = ep
            .connect(SocketAddr::V6(loopback(host.port())), "v6cast")
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        // A token the network layer would refuse proves nothing: zeros.
        let proof = match GroupToken::new(token) {
            Ok(t) => v6cast_net::auth::proof(&conn, &t, v6cast_net::auth::Side::Client)
                .map_err(|e| e.to_string())?,
            Err(_) => [0; PROOF_LEN],
        };
        let hello = ControlMessage::Hello(Hello {
            protocol_version: CONTROL_VERSION,
            proof,
            peer_name: name.to_owned(),
        });
        send.write_all(&hello.encode_frame().unwrap())
            .await
            .map_err(|e| e.to_string())?;
        let ack = if read_ack {
            match read_frame(&mut recv).await? {
                ControlMessage::HelloAck(a) => Some(a),
                other => return Err(format!("expected HelloAck, got {other:?}")),
            }
        } else {
            None
        };
        Ok(Raw {
            _ep: ep,
            conn,
            send,
            recv,
            ack,
        })
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.send.write_all(bytes).await.map_err(|e| e.to_string())
    }

    async fn control(&mut self, msg: &ControlMessage) -> Result<(), String> {
        let frame = msg.encode_frame().map_err(|e| e.to_string())?;
        self.write(&frame).await
    }

    /// When the connection ends (spawned, so it is recorded at once).
    fn watch_close(&self, rt: &tokio::runtime::Runtime) -> Arc<Mutex<Option<Instant>>> {
        let at = Arc::new(Mutex::new(None));
        let (a, c) = (Arc::clone(&at), self.conn.clone());
        rt.spawn(async move {
            c.closed().await;
            *a.lock().unwrap() = Some(Instant::now());
        });
        at
    }
}

fn ack_len(name: &str) -> usize {
    ControlMessage::HelloAck(HelloAck {
        protocol_version: CONTROL_VERSION,
        session_id: 0,
        proof: [0; PROOF_LEN],
        peer_name: name.to_owned(),
    })
    .encode_frame()
    .unwrap()
    .len()
}

fn left_reasons(host: &HostSession) -> HashMap<String, LeaveReason> {
    // ViewerLeft carries ids; map them through the joins seen.
    let mut names: HashMap<u64, String> = HashMap::new();
    let mut out = HashMap::new();
    for e in host.events().try_iter() {
        match e {
            HostEvent::ViewerJoined { viewer, name, .. } => {
                names.insert(viewer.0, name);
            }
            HostEvent::ViewerLeft { viewer, reason } => {
                out.insert(names.get(&viewer.0).cloned().unwrap_or_default(), reason);
            }
            _ => {}
        }
    }
    out
}

fn viewer_names(host: &HostSession) -> Vec<String> {
    host.viewers().into_iter().map(|v| v.name).collect()
}

fn wait_until(limit: Duration, what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        pause(5);
    }
}

// ===========================================================================
// 1. A viewer that stops reading its control stream (the 250 ms rule)
// ===========================================================================

/// Toggles the profile every `every_ms` until `done` says stop or `limit`.
fn flip_until(host: &HostSession, every_ms: u64, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    let mut flip = false;
    while !done() && started.elapsed() < limit {
        host.set_profile(
            if flip { Preset::P720 } else { Preset::P1080 },
            FrameRate::Fps30,
        );
        flip = !flip;
        pause(every_ms);
    }
}

/// Configs read this close before the stuck viewer's close was seen belong
/// to the next stream: the host announces it right after the kick, and the
/// fine viewer can read it before the test's task sees the close (seen up
/// to a few hundred microseconds).
const NEXT_STREAM_MARGIN: Duration = Duration::from_millis(20);

/// Time from the last StreamConfig the fine viewer got before `closed` to
/// `closed`: how long the host waited on the stuck viewer.
fn wait_before(items: &[(Instant, Got)], closed: Instant) -> Duration {
    let last_cfg = items
        .iter()
        .filter(|(t, g)| matches!(g, Got::Config(_)) && *t + NEXT_STREAM_MARGIN <= closed)
        .map(|(t, _)| *t)
        .max()
        .expect("a config before the close");
    closed - last_cfg
}

#[test]
fn a_viewer_that_stops_reading_control_is_disconnected_after_the_config_timeout() {
    if !ipv6_or_skip() {
        return;
    }
    for timeout_ms in [100u64, 250, 600] {
        let mut setup = HostSetup::big();
        setup.settings.config_timeout = Duration::from_millis(timeout_ms);
        let host = setup.start();
        let rt = runtime();
        let addr = host.local_addr();
        let fine = rt.block_on(Viewer::connect(addr, TOKEN, "fine")).unwrap();
        let reading = spawn_reader(&rt, fine);
        // A window of 64 bytes: the HelloAck (about 25) and a few configs
        // (12 bytes each) fit; after that the host's write blocks, because
        // this side never reads another byte.
        let slow = rt
            .block_on(Raw::connect(addr, TOKEN.as_bytes(), "slow", Some(64), true))
            .unwrap();
        let closed = slow.watch_close(&rt);
        wait_until(STEP, "the viewers to join", || host.viewers().len() == 2);
        flip_until(&host, 150, Duration::from_secs(20), || {
            closed.lock().unwrap().is_some()
        });
        let closed_at = closed
            .lock()
            .unwrap()
            .expect("the stuck viewer was disconnected");
        let (items, _) = reading.finish(&rt);
        let waited = wait_before(&items, closed_at);
        let gap = max_gap(&items);
        eprintln!(
            "config_timeout {timeout_ms} ms: disconnected {waited:?} after the config that blocked; \
             the fine viewer's longest frame gap {gap:?}"
        );
        let t = Duration::from_millis(timeout_ms);
        // The time is taken from when the *test's viewer* read a config, which
        // lags when the CPU is starved: QA_LOADED=1 skips the lower bound.
        if std::env::var_os("QA_LOADED").is_none() {
            assert!(
                waited >= t.saturating_sub(Duration::from_millis(40)),
                "{waited:?}"
            );
        }
        assert!(waited <= t + Duration::from_millis(600), "{waited:?}");
        // Everyone waits for the announce: the gap is about the timeout, not more.
        // (the reader is a thread of this test too: it gets slow when the CPU is)
        assert!(gap <= t + Duration::from_millis(2500), "gap {gap:?}");
        // The fine viewer's session was closed by `finish`: it may be gone too.
        wait_until(STEP, "the stuck viewer to be removed", || {
            !viewer_names(&host).iter().any(|n| n.starts_with("slow"))
        });
        let mut reasons = left_reasons(&host);
        wait_until(STEP, "its ViewerLeft event", || {
            reasons.extend(left_reasons(&host));
            reasons.contains_key("slow")
        });
        assert_eq!(
            reasons.get("slow"),
            Some(&LeaveReason::SlowControl),
            "{reasons:?}"
        );
        host.stop().unwrap();
    }
}

#[test]
fn several_stuck_viewers_cost_one_timeout_not_one_each() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::big().start();
    let rt = runtime();
    let addr = host.local_addr();
    let fine = rt.block_on(Viewer::connect(addr, TOKEN, "fine")).unwrap();
    let reading = spawn_reader(&rt, fine);
    let mut closes = Vec::new();
    let mut slows = Vec::new();
    // Every viewer is told how many watch each time someone joins: the
    // first of these viewers gets more of those messages than the last.
    // Each window takes its own share of them, so all five fill on the
    // same stream change: stuck at once, as this test means.
    let audience = ControlMessage::Audience(Audience { viewers: 1 })
        .encode_frame()
        .unwrap()
        .len() as u32;
    for i in 0..5u32 {
        let told = 5 - i;
        let s = rt
            .block_on(Raw::connect(
                addr,
                TOKEN.as_bytes(),
                &format!("slow{i}"),
                Some(64 + audience * told),
                true,
            ))
            .unwrap();
        closes.push(s.watch_close(&rt));
        slows.push(s);
    }
    wait_until(STEP, "the viewers to join", || host.viewers().len() == 6);
    flip_until(&host, 150, Duration::from_secs(20), || {
        closes.iter().all(|c| c.lock().unwrap().is_some())
    });
    let times: Vec<Instant> = closes
        .iter()
        .map(|c| c.lock().unwrap().expect("closed"))
        .collect();
    let spread = *times.iter().max().unwrap() - *times.iter().min().unwrap();
    let (items, _) = reading.finish(&rt);
    let gap = max_gap(&items);
    eprintln!("5 stuck viewers closed within {spread:?} of each other; fine viewer's gap {gap:?}");
    assert!(spread < Duration::from_millis(300), "{spread:?}");
    assert!(gap < Duration::from_millis(3000), "{gap:?}");
    // The fine viewer's session was closed by `finish`: it may be gone too.
    wait_until(STEP, "the stuck viewers to be removed", || {
        !viewer_names(&host).iter().any(|n| n.starts_with("slow"))
    });
    host.stop().unwrap();
}

#[test]
fn stopping_while_a_viewer_blocks_the_announce_is_prompt() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::big();
    setup.settings.config_timeout = Duration::from_secs(2);
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let _slow = rt
        .block_on(Raw::connect(addr, TOKEN.as_bytes(), "slow", Some(64), true))
        .unwrap();
    wait_until(STEP, "the viewer", || host.viewers().len() == 1);
    // Fill its window, then stop in the middle of the 2 s wait.
    for i in 0..12 {
        host.set_profile(
            if i % 2 == 0 {
                Preset::P720
            } else {
                Preset::P1080
            },
            FrameRate::Fps30,
        );
        pause(100);
    }
    let t = Instant::now();
    let report = host.stop();
    let took = t.elapsed();
    eprintln!("stop took {took:?} with a viewer stuck on a 2 s config wait");
    assert!(report.is_ok(), "{:?}", report.err());
    assert!(took < Duration::from_millis(3200), "{took:?}");
}

#[test]
fn stuck_joins_are_dropped_as_slow_and_do_not_queue_the_next_one() {
    if !ipv6_or_skip() {
        return;
    }
    // A viewer whose window is exactly the HelloAck and that never reads
    // it: its StreamConfig cannot be written. `join` writes it without the
    // registry lock, so the next viewer does not wait behind it.
    let host = HostSetup::big().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut first = rt.block_on(Viewer::connect(addr, TOKEN, "first")).unwrap();
    rt.block_on(first.next_frame());
    let w = ack_len("test host") as u32;
    let mut stuck = Vec::new();
    for i in 0..4 {
        stuck.push(
            rt.block_on(Raw::connect(
                addr,
                TOKEN.as_bytes(),
                &format!("stuck{i}"),
                Some(w),
                false,
            ))
            .unwrap(),
        );
    }
    let t = Instant::now();
    let mut late = rt.block_on(Viewer::connect(addr, TOKEN, "late")).unwrap();
    let connected = t.elapsed();
    let Got::Config(_) = rt.block_on(late.next()) else {
        panic!("config first")
    };
    let to_config = t.elapsed();
    let _ = rt.block_on(late.next_frame());
    let to_frame = t.elapsed();
    eprintln!(
        "a legit viewer behind 4 stuck joins: handshake {connected:?}, StreamConfig {to_config:?}, first frame {to_frame:?}"
    );
    wait_until(
        Duration::from_secs(4),
        "the stuck viewers to be dropped",
        || viewer_names(&host).iter().all(|n| !n.starts_with("stuck")),
    );
    // Only the stuck viewers can leave as SlowControl; the event comes just
    // after the viewer is removed from the list, so keep reading.
    let mut slow = 0;
    wait_until(STEP, "the stuck viewers' ViewerLeft events", || {
        slow += host
            .events()
            .try_iter()
            .filter(|e| {
                matches!(
                    e,
                    HostEvent::ViewerLeft {
                        reason: LeaveReason::SlowControl,
                        ..
                    }
                )
            })
            .count();
        slow >= 4
    });
    assert_eq!(slow, 4);
    host.stop().unwrap();
}

// ===========================================================================
// 2. Security: token first, malformed / huge / out of order control frames
// ===========================================================================

#[test]
fn nothing_is_sent_to_a_peer_that_did_not_authenticate() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut good = rt.block_on(Viewer::connect(addr, TOKEN, "good")).unwrap();
    let _ = rt.block_on(good.next_frame());
    let right = TOKEN.as_bytes();
    let mut longer = right.to_vec();
    longer.push(b'x');
    let upper = TOKEN.to_uppercase();
    let mut off_by_one = right.to_vec();
    *off_by_one.last_mut().unwrap() ^= 1;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("one byte short", right[..right.len() - 1].to_vec()),
        ("one byte long", longer),
        ("last byte flipped", off_by_one),
        ("other case", upper.into_bytes()),
        ("255 bytes of the first char", vec![right[0]; 255]),
    ];
    for (what, token) in cases {
        let res = rt.block_on(Raw::connect(addr, &token, "intruder", None, true));
        assert!(res.is_err(), "{what}: accepted");
    }
    // Connected but silent (never sends Hello): it gets no data either.
    let silent = rt.block_on(async {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![v6cast_net::tls::ALPN.to_vec()];
        let cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
        let mut ep = raw_endpoint().unwrap();
        ep.set_default_client_config(cfg);
        let conn = ep
            .connect(SocketAddr::V6(loopback(addr.port())), "v6cast")
            .unwrap()
            .await
            .unwrap();
        let got = tokio::time::timeout(Duration::from_millis(1200), conn.read_datagram()).await;
        (ep, conn, got.is_err())
    });
    assert!(silent.2, "an unauthenticated peer got a datagram");
    let joined = host
        .events()
        .try_iter()
        .filter(|e| matches!(e, HostEvent::ViewerJoined { .. }))
        .count();
    assert_eq!(joined, 1, "only the good viewer joined");
    assert_eq!(viewer_names(&host), vec!["good".to_string()]);
    host.stop().unwrap();
}

/// A joined raw viewer on a fresh host, with a fine viewer reading.
struct Rig {
    host: HostSession,
    rt: tokio::runtime::Runtime,
    reading: Reading,
    raw: Raw,
}

fn rig() -> Option<Rig> {
    if !ipv6_or_skip() {
        return None;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let fine = rt.block_on(Viewer::connect(addr, TOKEN, "fine")).unwrap();
    let reading = spawn_reader(&rt, fine);
    let raw = rt
        .block_on(Raw::connect(addr, TOKEN.as_bytes(), "raw", None, true))
        .unwrap();
    wait_until(STEP, "both viewers", || host.viewers().len() == 2);
    Some(Rig {
        host,
        rt,
        reading,
        raw,
    })
}

impl Rig {
    fn finish(self) -> (HostSession, Vec<(Instant, Got)>) {
        let (items, _) = self.reading.finish(&self.rt);
        (self.host, items)
    }
}

fn contiguous_frames(items: &[(Instant, Got)]) -> bool {
    let ids: Vec<u32> = items
        .iter()
        .filter_map(|(_, g)| {
            if let Got::Frame(f) = g {
                Some(f.frame_id)
            } else {
                None
            }
        })
        .collect();
    ids.windows(2).all(|w| w[1] == w[0].wrapping_add(1))
}

#[test]
fn malformed_control_frames_drop_only_that_viewer() {
    let bad: Vec<(&str, Vec<u8>)> = vec![
        ("length 0xFFFFFFFF", vec![0xff, 0xff, 0xff, 0xff]),
        (
            "length above the 16 KiB cap",
            (16 * 1024u32 + 1).to_be_bytes().to_vec(),
        ),
        ("length zero", vec![0, 0, 0, 0]),
        ("unknown type", vec![0, 0, 0, 1, 0x7f]),
        ("a type with no body", vec![0, 0, 0, 1, 0x12]),
        ("trailing bytes", vec![0, 0, 0, 4, 0x12, 0, 9, 9]),
        ("bad presence flag", vec![0, 0, 0, 2, 0x12, 7]),
        ("loss above 100 %", {
            let mut v = vec![0, 0, 0, 21, 0x20];
            v.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff]);
            v.extend_from_slice(&[0; 8]);
            v
        }),
        ("preset 0", vec![0, 0, 0, 3, 0x11, 0, 30]),
        ("fps 25", vec![0, 0, 0, 3, 0x11, 1, 25]),
    ];
    for (what, bytes) in bad {
        let Some(mut t) = rig() else { return };
        t.rt.block_on(t.raw.write(&bytes)).unwrap();
        let closed = t.raw.watch_close(&t.rt);
        wait_until(STEP, "the connection to close", || {
            closed.lock().unwrap().is_some()
        });
        wait_until(STEP, "the viewer to leave", || {
            viewer_names(&t.host) == vec!["fine".to_string()]
        });
        pause(300);
        let (host, items) = t.finish();
        assert!(
            contiguous_frames(&items),
            "{what}: the fine viewer lost frames"
        );
        let reasons = left_reasons(&host);
        assert_eq!(
            reasons.get("raw"),
            Some(&LeaveReason::Protocol),
            "{what}: {reasons:?}"
        );
        host.stop().unwrap();
        eprintln!("{what}: dropped as Protocol");
    }
}

#[test]
fn out_of_order_messages_are_ignored_and_counted() {
    let Some(mut t) = rig() else { return };
    let cfg = StreamConfig {
        preset: Preset::P720,
        frame_rate: FrameRate::Fps60,
        width: 1280,
        height: 720,
        codec: Codec::H264,
    };
    let msgs = vec![
        ControlMessage::Hello(Hello {
            protocol_version: CONTROL_VERSION,
            proof: [0; PROOF_LEN],
            peer_name: "again".into(),
        }),
        ControlMessage::HelloAck(HelloAck {
            protocol_version: CONTROL_VERSION,
            session_id: 1,
            proof: [0; PROOF_LEN],
            peer_name: "x".into(),
        }),
        ControlMessage::StreamConfig(cfg),
    ];
    for m in &msgs {
        t.rt.block_on(t.raw.control(m)).unwrap();
    }
    wait_until(STEP, "the messages to be counted", || {
        t.host
            .viewers()
            .iter()
            .find(|v| v.name == "raw")
            .is_some_and(|v| v.ignored_messages == 3)
    });
    // The stream the others get is not changed by a viewer's StreamConfig.
    assert_ne!(
        t.host.stream_config().map(|c| (c.width, c.height)),
        Some((1280, 720))
    );
    let still = t.raw.conn.close_reason().is_none();
    let (host, items) = t.finish();
    assert!(still, "the viewer was dropped for out-of-order messages");
    assert!(contiguous_frames(&items));
    host.stop().unwrap();
}

#[test]
fn telemetry_with_extreme_values_is_kept_and_a_flood_is_survived() {
    let Some(mut t) = rig() else { return };
    let extreme = TelemetryReport {
        rtt_us: u32::MAX,
        jitter_us: u32::MAX,
        loss_ppm: 1_000_000,
        bandwidth_bps: u64::MAX,
    };
    t.rt.block_on(t.raw.control(&ControlMessage::TelemetryReport(extreme)))
        .unwrap();
    wait_until(STEP, "the report", || {
        t.host
            .viewers()
            .iter()
            .any(|v| v.name == "raw" && v.telemetry == Some(extreme))
    });
    let zero = TelemetryReport {
        rtt_us: 0,
        jitter_us: 0,
        loss_ppm: 0,
        bandwidth_bps: 0,
    };
    t.rt.block_on(t.raw.control(&ControlMessage::TelemetryReport(zero)))
        .unwrap();
    wait_until(STEP, "the report", || {
        t.host
            .viewers()
            .iter()
            .any(|v| v.name == "raw" && v.telemetry == Some(zero))
    });
    // 300 keyframe requests and 300 preset requests in two writes: enough
    // to fill the 64-event queue several times over and to ask for many
    // more IDRs than the spacing allows.
    let kr = ControlMessage::KeyframeRequest(KeyframeRequest {
        last_complete_frame_id: None,
    })
    .encode_frame()
    .unwrap();
    let pr = ControlMessage::PresetRequest(PresetRequest {
        preset: Preset::P1440,
        frame_rate: FrameRate::Fps60,
    })
    .encode_frame()
    .unwrap();
    let burst_kr: Vec<u8> = kr.iter().cycle().take(kr.len() * 300).copied().collect();
    let burst_pr: Vec<u8> = pr.iter().cycle().take(pr.len() * 300).copied().collect();
    let t0 = Instant::now();
    t.rt.block_on(t.raw.write(&burst_kr)).unwrap();
    t.rt.block_on(t.raw.write(&burst_pr)).unwrap();
    // IDRs the fine viewer sees over the next 3 s.
    let seen_before = t.reading.frames();
    wait_until(Duration::from_secs(30), "the flood to be counted", || {
        t.host
            .viewers()
            .iter()
            .any(|v| v.name == "raw" && v.preset_requests == 300)
    });
    pause(3000);
    let idrs = {
        let l = t.reading.log.lock().unwrap();
        l.items
            .iter()
            .filter(|(at, g)| *at >= t0 && matches!(g, Got::Frame(f) if f.flags.is_keyframe()))
            .count()
    };
    let flooded = t
        .host
        .viewers()
        .into_iter()
        .find(|v| v.name == "raw")
        .unwrap();
    let stats = t.host.stats();
    eprintln!(
        "flood: raw counted {} keyframe / {} preset requests ({} covered); {} IDRs in 3 s for the others; frames {} -> {}; dropped events {}; keyframes asked {}",
        flooded.keyframe_requests, flooded.preset_requests, flooded.covered_requests, idrs,
        seen_before, t.reading.frames(), stats.dropped_events, stats.keyframes_asked
    );
    assert_eq!(flooded.preset_requests, 300);
    assert!(idrs <= 8, "{idrs} IDRs in 3 s (one per 500 ms allowed)");
    // A preset request is never applied.
    assert_eq!(
        t.host.stream_config().map(|c| (c.preset, c.frame_rate)),
        Some((Preset::Native, FrameRate::Fps30))
    );
    let (host, items) = t.finish();
    assert!(contiguous_frames(&items));
    host.stop().unwrap();
}

// ===========================================================================
// 3. Joining, leaving, reconnecting, many viewers, stream changes
// ===========================================================================

#[test]
fn the_same_viewer_reconnecting_replaces_its_old_session() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut a1 = rt.block_on(Viewer::connect(addr, TOKEN, "same")).unwrap();
    let _ = rt.block_on(a1.next_frame());
    // The second connection comes before the first one is closed.
    let mut a2 = rt.block_on(Viewer::connect(addr, TOKEN, "same")).unwrap();
    // `connect` returns at the handshake, before the host lists the viewer.
    wait_until(STEP, "the second session to be listed", || {
        host.viewers().len() == 2
    });
    let ids = host.viewers().iter().map(|v| v.id).collect::<Vec<_>>();
    assert_eq!(ids.len(), 2, "two sessions with the same name");
    assert_ne!(ids[0], ids[1]);
    a1.session.close();
    drop(a1);
    wait_until(STEP, "the old session to leave", || {
        host.viewers().len() == 1
    });
    // The new one keeps its stream and gets an IDR first.
    let first = rt.block_on(a2.next_frame());
    let run = frames_from_idr(&rt, &mut a2, 20);
    assert_contiguous(&run, "second session");
    // And 4 more reconnects in a row.
    for _ in 0..4 {
        let mut v = rt.block_on(Viewer::connect(addr, TOKEN, "same")).unwrap();
        let _ = frames_from_idr(&rt, &mut v, 3);
        v.session.close();
    }
    wait_until(STEP, "everything to settle", || host.viewers().len() == 1);
    let stats = host.stop().unwrap().stats;
    assert_eq!(stats.viewers_joined, 6);
    assert_eq!(
        stats.viewers_left, 6,
        "the last one is counted when the host stops"
    );
    let _ = first;
}

#[test]
/// The target scale: 4 viewers, and 6 for headroom, one after the other.
fn every_viewer_gets_the_stream_and_stop_is_prompt_at_4_and_6_viewers() {
    if !ipv6_or_skip() {
        return;
    }
    for n in [4usize, 6] {
        let host = HostSetup::new().start();
        let rt = runtime();
        let addr = host.local_addr();
        let readers: Vec<Reading> = (0..n)
            .map(|i| {
                let v = rt
                    .block_on(Viewer::connect(addr, TOKEN, &format!("v{i}")))
                    .unwrap();
                spawn_reader(&rt, v)
            })
            .collect();
        wait_until(Duration::from_secs(30), "every viewer to join", || {
            host.viewers().len() == n
        });
        pause(1500);
        let t = Instant::now();
        let report = host.stop().unwrap();
        let took = t.elapsed();
        // The close frames travel after stop() returns: give the readers time to see them.
        wait_until(
            Duration::from_secs(10),
            "every viewer to see the close",
            || {
                readers
                    .iter()
                    .all(|r| r.log.lock().unwrap().closed_at.is_some())
            },
        );
        let mut closed_in = Vec::new();
        for r in readers {
            let (items, closed) = r.finish(&rt);
            let ids: Vec<u32> = items
                .iter()
                .filter_map(|(_, g)| {
                    if let Got::Frame(f) = g {
                        Some(f.frame_id)
                    } else {
                        None
                    }
                })
                .collect();
            assert!(
                ids.windows(2)
                    .all(|w| w[1].wrapping_sub(w[0]) < 1 << 31 && w[1] != w[0]),
                "frames out of order"
            );
            let first = items.iter().find_map(|(_, g)| {
                if let Got::Frame(f) = g {
                    Some(f.flags.is_keyframe())
                } else {
                    None
                }
            });
            assert_eq!(
                first,
                Some(true),
                "the first frame of every viewer is an IDR"
            );
            closed_in.push(closed);
        }
        eprintln!(
            "{n} viewers; stop took {took:?}; broadcast {:?}",
            report.stats.broadcast
        );
        assert!(took < Duration::from_secs(3));
        assert!(
            closed_in.iter().all(|c| c.is_some()),
            "every viewer saw the connection close"
        );
        assert_eq!(report.stats.viewers_joined as usize, n);
        assert_eq!(report.stats.viewers_left as usize, n);
    }
}

/// Joins and leaves while the profile flips between two sizes: every frame
/// a viewer gets is of a size it was told about (the config may come a
/// moment after the frame: they travel on different streams).
#[test]
fn viewers_joining_and_leaving_during_stream_changes_always_get_the_config() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::big().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut readings: Vec<(Reading, Instant)> = Vec::new();
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut rand = move |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % m
    };
    let started = Instant::now();
    let mut flip = false;
    let mut last_flip = Instant::now();
    let mut n = 0;
    let mut fine_gap = Duration::ZERO;
    let steady = rt.block_on(Viewer::connect(addr, TOKEN, "steady")).unwrap();
    let steady = spawn_reader(&rt, steady);
    // About 6 joins over 4 s, one or two viewers at a time besides the
    // steady one (the target scale is 4 viewers, 6 at most), across some 40
    // stream changes.
    while started.elapsed() < Duration::from_secs(4) {
        if last_flip.elapsed() >= Duration::from_millis(90) {
            host.set_profile(
                if flip { Preset::P720 } else { Preset::P1080 },
                FrameRate::Fps30,
            );
            flip = !flip;
            last_flip = Instant::now();
        }
        if n < 6 && rand(100) < 2 {
            let v = rt
                .block_on(Viewer::connect(addr, TOKEN, &format!("j{n}")))
                .unwrap();
            let stay_ms = 80 + rand(700);
            readings.push((
                spawn_reader(&rt, v),
                Instant::now() + Duration::from_millis(stay_ms),
            ));
            n += 1;
        }
        // Viewers whose time is up leave abruptly.
        for (r, until) in &readings {
            if *until <= Instant::now() {
                r.leave.store(true, Ordering::Relaxed);
            }
        }
        pause(5);
    }
    let (steady_items, _) = steady.finish(&rt);
    fine_gap = fine_gap.max(max_gap(&steady_items));
    let mut checked = 0;
    for (r, _) in readings {
        let (items, _) = r.finish(&rt);
        let told: Vec<(Instant, Resolution)> = items
            .iter()
            .filter_map(|(t, g)| {
                if let Got::Config(c) = g {
                    Some((*t, r_(c.width, c.height)))
                } else {
                    None
                }
            })
            .collect();
        let mut first = true;
        for (t, g) in &items {
            if let Got::Frame(f) = g {
                if first {
                    assert!(f.flags.is_keyframe(), "the first frame is an IDR");
                    first = false;
                }
                let size = frame_size(f);
                let known = told
                    .iter()
                    .any(|(ct, cs)| *cs == size && *ct <= *t + Duration::from_millis(400));
                assert!(known, "a {size:?} frame without a StreamConfig for it");
                checked += 1;
            }
        }
    }
    eprintln!("{n} viewers joined/left during ~{} stream changes; {checked} frames checked; the steady viewer's longest gap {fine_gap:?}", 4000 / 90);
    // Everyone left; the host removed them.
    wait_until(Duration::from_secs(6), "viewers to be removed", || {
        host.viewers().len() <= 1
    });
    assert!(fine_gap < Duration::from_millis(3000), "{fine_gap:?}");
    let report = host.stop().unwrap();
    assert_eq!(report.stats.viewers_joined, report.stats.viewers_left);
}

fn r_(w: u16, h: u16) -> Resolution {
    r(u32::from(w), u32::from(h))
}

// ===========================================================================
// 4. Panics and ghosts
// ===========================================================================

#[test]
fn a_panic_in_a_viewer_task_leaves_the_others_and_the_host_working() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    let wrap: SinkWrapper = Arc::new(|session: Arc<Session>| -> Arc<dyn DatagramSink> {
        if session.peer_name() == "boom" {
            panic!("a sink wrapper that panics");
        }
        session
    });
    setup.settings.sink = Some(wrap);
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut good = rt.block_on(Viewer::connect(addr, TOKEN, "good")).unwrap();
    let _ = frames_from_idr(&rt, &mut good, 5);
    let boom = rt.block_on(Viewer::connect(addr, TOKEN, "boom"));
    pause(500);
    let names = viewer_names(&host);
    let boom_closed = boom
        .as_ref()
        .map(|b| b.session.connection().close_reason().is_some())
        .unwrap_or(true);
    let run = frames_from_idr(&rt, &mut good, 30);
    assert_contiguous(&run, "good");
    // A viewer that joins afterwards still gets a clean start.
    let mut after = rt.block_on(Viewer::connect(addr, TOKEN, "after")).unwrap();
    let _ = frames_from_idr(&rt, &mut after, 10);
    eprintln!("after the panic: host lists {names:?}; the panicking viewer's connection closed: {boom_closed}");
    let t = Instant::now();
    let r = host.stop();
    eprintln!(
        "stop after the panic: {:?} in {:?}",
        r.as_ref().map(|_| ()),
        t.elapsed()
    );
    assert!(r.is_ok());
}

// ===========================================================================
// 5. KeyframeCover: window edges and a model check
// ===========================================================================

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn after(id: u32) -> KeyframeRequest {
    KeyframeRequest {
        last_complete_frame_id: Some(id),
    }
}

const NO_ID: KeyframeRequest = KeyframeRequest {
    last_complete_frame_id: None,
};

#[test]
fn cover_window_edges() {
    assert_eq!(cover_window(Duration::ZERO), MIN_COVER_WINDOW);
    assert_eq!(cover_window(Duration::from_nanos(1)), MIN_COVER_WINDOW);
    assert_eq!(cover_window(ms(49)), MIN_COVER_WINDOW);
    assert_eq!(cover_window(ms(50)), ms(100));
    assert_eq!(
        cover_window(ms(50) + Duration::from_nanos(1)),
        ms(100) + Duration::from_nanos(2)
    );
    assert_eq!(cover_window(ms(250)), MAX_COVER_WINDOW);
    assert_eq!(
        cover_window(ms(250) + Duration::from_nanos(1)),
        MAX_COVER_WINDOW
    );
    assert_eq!(cover_window(Duration::from_secs(3600)), MAX_COVER_WINDOW);
    assert_eq!(cover_window(Duration::MAX), MAX_COVER_WINDOW);
    assert_eq!((MIN_COVER_WINDOW, MAX_COVER_WINDOW), (ms(100), ms(500)));
}

#[test]
fn cover_at_the_boundary_of_the_window() {
    let t0 = Instant::now();
    let mut c = KeyframeCover::new();
    c.on_keyframe_sent(100, t0);
    let w = ms(50);
    // Two requests, the same loss, one at the edge and one just past it.
    assert!(c.covers(&after(97), t0, w, t0 + w));
    assert!(!c.covers(&after(97), t0, w, t0 + w + Duration::from_nanos(1)));
    // A zero window covers only the very same instant.
    assert!(c.covers(&after(97), t0, Duration::ZERO, t0));
    assert!(!c.covers(&after(97), t0, Duration::ZERO, t0 + Duration::from_nanos(1)));
}

#[test]
fn cover_before_the_first_idr_and_with_a_lost_idr() {
    let t0 = Instant::now();
    let mut c = KeyframeCover::new();
    // No IDR sent yet: nothing is covered, with or without an id.
    for req in [NO_ID, after(0), after(u32::MAX)] {
        assert!(!c.covers(&req, t0, ms(500), t0 + ms(10)));
    }
    // IDR 100 sent at t0, lost on the way: the first request in the window is
    // dropped, the viewer asks again and is served once the window is over.
    c.on_keyframe_sent(100, t0);
    assert!(c.covers(&after(97), t0, ms(100), t0 + ms(60)));
    assert!(c.covers(&after(97), t0, ms(100), t0 + ms(100)));
    assert!(!c.covers(&after(97), t0, ms(100), t0 + ms(101)));
}

#[test]
fn cover_frame_id_wraparound() {
    let t0 = Instant::now();
    let w = ms(100);
    for (idr, last, covered) in [
        (0u32, u32::MAX, true),
        (5, u32::MAX - 5, true),
        (u32::MAX, 0, false),
        (u32::MAX, u32::MAX - 1, true),
        (100, 100, false),
        (100, 99, true),
        (100, 101, false),
        (100u32, 100u32.wrapping_sub((1 << 31) - 1), true),
        (100u32, 100u32.wrapping_sub(1 << 31), false),
        (100u32, 100u32.wrapping_add(1 << 31), false),
        (100u32, 100u32.wrapping_add((1 << 31) - 1), false),
    ] {
        let mut c = KeyframeCover::new();
        c.on_keyframe_sent(idr, t0);
        assert_eq!(
            c.covers(&after(last), t0, w, t0),
            covered,
            "IDR {idr}, last complete {last}"
        );
    }
}

#[test]
fn cover_joined_at_the_same_instant_and_one_ns_later() {
    let t0 = Instant::now();
    let mut c = KeyframeCover::new();
    c.on_keyframe_sent(10, t0);
    assert!(c.covers(&NO_ID, t0, ms(50), t0));
    assert!(!c.covers(&NO_ID, t0 + Duration::from_nanos(1), ms(50), t0));
}

/// A plain model of the rules, with u64 arithmetic for the wrapping.
fn model(
    sent: &[(u32, Instant)],
    req: Option<u32>,
    joined: Instant,
    w: Duration,
    now: Instant,
) -> bool {
    sent.iter().rev().take(8).any(|&(id, at)| {
        let newer = match req {
            None => true,
            Some(last) => {
                let ahead = (u64::from(id) + (1 << 32) - u64::from(last)) % (1 << 32);
                ahead != 0 && ahead < (1 << 31)
            }
        };
        at >= joined && now.saturating_duration_since(at) <= w && newer
    })
}

#[test]
fn cover_matches_a_model_on_random_histories() {
    let t0 = Instant::now();
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut next = |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % m
    };
    let specials = [
        0u32,
        1,
        2,
        u32::MAX,
        u32::MAX - 1,
        1 << 31,
        (1 << 31) - 1,
        (1 << 31) + 1,
    ];
    for _case in 0..3000 {
        let mut c = KeyframeCover::new();
        let mut sent = Vec::new();
        let mut t = 0u64;
        let mut id = specials[next(8) as usize];
        for _ in 0..next(14) {
            t += next(700_000_000);
            id = if next(4) == 0 {
                specials[next(8) as usize]
            } else {
                id.wrapping_add(1 + next(40) as u32)
            };
            let at = t0 + Duration::from_nanos(t);
            c.on_keyframe_sent(id, at);
            sent.push((id, at));
        }
        for _ in 0..8 {
            let now =
                t0 + Duration::from_nanos(t.saturating_sub(next(100_000_000)) + next(700_000_000));
            let joined = t0 + Duration::from_nanos(next(t + 1));
            let w = Duration::from_nanos(next(600_000_000));
            let last = match next(3) {
                0 => None,
                1 => Some(specials[next(8) as usize]),
                _ => Some(id.wrapping_sub(next(60) as u32)),
            };
            let req = KeyframeRequest {
                last_complete_frame_id: last,
            };
            assert_eq!(
                c.covers(&req, joined, w, now),
                model(&sent, last, joined, w, now),
                "history {sent:?}, request {last:?}, joined {joined:?}, window {w:?}, now {now:?}"
            );
        }
    }
}

#[test]
fn cover_memory_is_bounded() {
    let t0 = Instant::now();
    let mut c = KeyframeCover::new();
    let before = format!("{c:?}").len();
    for i in 0..1_000_000u32 {
        c.on_keyframe_sent(i, t0 + Duration::from_nanos(u64::from(i)));
    }
    let after_len = format!("{c:?}").len();
    assert!(after_len < before + 2_000, "{after_len}");
}

// ===========================================================================
// 6. VideoBroadcaster: sizes, ids, timestamps, loss
// ===========================================================================

#[derive(Default)]
struct Collect {
    space: AtomicUsize,
    got: Mutex<Vec<Bytes>>,
}

impl Collect {
    fn open() -> Arc<Self> {
        let s = Self::default();
        s.space.store(usize::MAX, Ordering::Relaxed);
        Arc::new(s)
    }
}

impl DatagramSink for Collect {
    fn send_space(&self) -> usize {
        self.space.load(Ordering::Relaxed)
    }
    fn send(&self, d: Bytes) -> Result<(), SinkError> {
        self.got.lock().unwrap().push(d);
        Ok(())
    }
    fn is_closed(&self) -> bool {
        false
    }
}

fn video(len: usize, keyframe: bool, ts: u64) -> EncodedVideo {
    EncodedVideo {
        data: (0..len).map(|i| (i.wrapping_mul(31) % 251) as u8).collect(),
        keyframe,
        timestamp_us: ts,
        tick: 0,
        repeated: false,
        backend: Backend::Software,
    }
}

fn frames_of(datagrams: &[Bytes]) -> Vec<Frame> {
    let mut re = Reassembler::default();
    datagrams
        .iter()
        .filter_map(|d| match re.push_datagram(d, Instant::now()) {
            Push::Complete(f) => Some(f),
            _ => None,
        })
        .collect()
}

#[test]
fn broadcaster_sizes_counts_and_limits() {
    let cap = IPV6_SAFE_DATAGRAM - 28;
    let fanout = Arc::new(FanOut::new());
    let sink = Collect::open();
    fanout.add(sink.clone());
    let mut tx = VideoBroadcaster::new(fanout);
    let max = 8 * 1024 * 1024;
    let mut expect_id = None;
    for len in [
        1,
        2,
        cap - 1,
        cap,
        cap + 1,
        2 * cap,
        2 * cap + 1,
        100_000,
        max,
    ] {
        let sent = tx.send(&video(len, len == 1 || len % 2 == 0, 7)).unwrap();
        assert_eq!(sent.datagrams, len.div_ceil(cap), "len {len}");
        if let Some(id) = expect_id {
            assert_eq!(sent.frame_id, id, "len {len}");
        }
        expect_id = Some(sent.frame_id.wrapping_add(1));
    }
    let got = sink.got.lock().unwrap().clone();
    assert!(
        got.iter().all(|d| d.len() <= IPV6_SAFE_DATAGRAM),
        "a datagram above the limit"
    );
    let frames = frames_of(&got);
    assert_eq!(frames.len(), 9);
    assert_eq!(frames.last().unwrap().data.len(), max);
    // Above the protocol limit, and empty: refused, no id used.
    assert!(tx.send(&video(max + 1, true, 0)).is_err());
    assert!(tx.send(&video(0, true, 0)).is_err());
    let next = tx.send(&video(10, false, 0)).unwrap();
    assert_eq!(Some(next.frame_id), expect_id);
    assert_eq!(tx.stats().refused, 2);
    let st = tx.stats();
    assert_eq!((st.frames, st.keyframes), (9 + 1, 5 + 1), "{st:?}");
}

#[test]
fn broadcaster_timestamps_and_flags_survive_extremes() {
    let fanout = Arc::new(FanOut::new());
    let sink = Collect::open();
    fanout.add(sink.clone());
    let mut tx = VideoBroadcaster::new(fanout);
    let values = [0u64, 1, 33_333, u64::from(u32::MAX), u64::MAX / 2, u64::MAX];
    for (i, ts) in values.iter().enumerate() {
        tx.send(&video(3000, i % 2 == 0, *ts)).unwrap();
    }
    let frames = frames_of(&sink.got.lock().unwrap());
    assert_eq!(frames.len(), values.len());
    for (i, (f, ts)) in frames.iter().zip(values).enumerate() {
        assert_eq!(f.timestamp_us, ts);
        assert_eq!(f.flags.is_keyframe(), i % 2 == 0);
        assert_eq!(
            f.flags,
            if i % 2 == 0 {
                MediaFlags::keyframe()
            } else {
                MediaFlags::default()
            }
        );
    }
}

#[test]
fn broadcaster_a_lost_fragment_loses_only_its_frame() {
    let cap = IPV6_SAFE_DATAGRAM - 28;
    let fanout = Arc::new(FanOut::new());
    let sink = Collect::open();
    fanout.add(sink.clone());
    let mut tx = VideoBroadcaster::new(fanout);
    for i in 0..12u64 {
        tx.send(&video(cap * 4 - 3, i == 0, i)).unwrap();
    }
    let all = sink.got.lock().unwrap().clone();
    assert_eq!(all.len(), 48);
    // Drop each single fragment in turn (a different one per run).
    for lost in [0usize, 1, 5, 6, 7, 22, 47] {
        let kept: Vec<Bytes> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != lost)
            .map(|(_, d)| d.clone())
            .collect();
        let frames = frames_of(&kept);
        let hit = lost / 4;
        assert_eq!(frames.len(), 11, "fragment {lost}");
        assert!(
            frames.iter().all(|f| f.timestamp_us as usize != hit),
            "fragment {lost}: frame {hit} was delivered"
        );
    }
}

#[test]
fn broadcaster_report_says_when_a_viewer_waits() {
    let fanout = Arc::new(FanOut::new());
    let a = Collect::open();
    fanout.add(a.clone());
    let mut tx = VideoBroadcaster::new(Arc::clone(&fanout));
    let first = tx.send(&video(500, true, 0)).unwrap();
    assert_eq!(
        first.report,
        BroadcastReport {
            delivered: 1,
            skipped: 0,
            removed: 0,
            keyframe_wanted: false
        }
    );
    let b = Collect::open();
    fanout.add(b.clone());
    let p = tx.send(&video(500, false, 1)).unwrap();
    assert_eq!(
        (
            p.report.delivered,
            p.report.skipped,
            p.report.keyframe_wanted
        ),
        (1, 1, true)
    );
    // The waiting viewer also makes the broadcaster report at every P frame.
    let p2 = tx.send(&video(500, false, 2)).unwrap();
    assert!(p2.report.keyframe_wanted);
    let idr = tx.send(&video(500, true, 3)).unwrap();
    assert_eq!(
        (idr.report.delivered, idr.report.keyframe_wanted),
        (2, false)
    );
}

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
fn a_viewer_that_closes_right_after_connecting_is_not_reported_as_slow() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::big();
    setup.settings.event_queue = 4096;
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    // Let the stream start, so that a joining viewer is sent a StreamConfig.
    let mut early = rt.block_on(Viewer::connect(addr, TOKEN, "early")).unwrap();
    let _ = rt.block_on(early.next_frame());
    for i in 0..6 {
        // No pause: the close races the host's StreamConfig write.
        if let Ok(raw) = rt.block_on(Raw::connect(
            addr,
            TOKEN.as_bytes(),
            &format!("c{i}"),
            None,
            true,
        )) {
            raw.conn.close(quinn::VarInt::from_u32(0), b"bye");
            // Also change the profile now and then, so that announce meets closed viewers.
            if i % 5 == 0 {
                host.set_profile(
                    if i % 10 == 0 {
                        Preset::P720
                    } else {
                        Preset::P1080
                    },
                    FrameRate::Fps30,
                );
            }
        }
    }
    pause(1500);
    let reasons = host
        .events()
        .try_iter()
        .filter_map(|e| match e {
            HostEvent::ViewerLeft { reason, .. } => Some(reason),
            _ => None,
        })
        .collect::<Vec<_>>();
    let slow = reasons
        .iter()
        .filter(|r| **r == LeaveReason::SlowControl)
        .count();
    let disc = reasons
        .iter()
        .filter(|r| **r == LeaveReason::Disconnected)
        .count();
    eprintln!("6 viewers that closed at once: left {} (Disconnected {disc}, SlowControl {slow}, other {})", reasons.len(), reasons.len() - disc - slow);
    assert_eq!(
        slow, 0,
        "a viewer that closed is reported as one that did not take its StreamConfig"
    );
    host.stop().unwrap();
}

// ===========================================================================
// 7. Lifecycle in odd places
// ===========================================================================

fn start_on(port: u16) -> Result<HostSession, v6cast_runtime::RuntimeError> {
    let clock: SharedClock = Arc::new(SystemClock);
    let mut config = HostConfig::new(0, GroupToken::new(TOKEN).unwrap(), "test host");
    config.bind = loopback(port);
    config.preset = Preset::Native;
    config.frame_rate = FrameRate::Fps30;
    let epoch = clock.epoch_now();
    let video = HostVideo::new(&config, epoch, Box::new(Fakes), clock.now());
    let source = SyntheticSource::new(
        Arc::clone(&clock),
        epoch,
        vec![Segment::moving(Duration::ZERO, r(640, 368), 30)],
        output_for(Preset::Native),
    );
    HostSession::start(
        &config,
        SessionSettings::default(),
        video,
        Box::new(source),
        clock,
    )
}

#[test]
fn start_on_a_busy_port_is_an_error_not_a_hang() {
    if !ipv6_or_skip() {
        return;
    }
    let first = start_on(0).unwrap();
    let port = first.local_addr().port();
    let t = Instant::now();
    let second = start_on(port);
    assert!(second.is_err(), "two hosts on one port");
    assert!(t.elapsed() < Duration::from_secs(2));
    // The first one is not disturbed.
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(first.local_addr(), TOKEN, "v"))
        .unwrap();
    let _ = frames_from_idr(&rt, &mut v, 5);
    first.stop().unwrap();
}

#[test]
fn stop_and_drop_inside_an_async_context_do_not_panic() {
    if !ipv6_or_skip() {
        return;
    }
    let rt = runtime();
    let a = HostSetup::new().start();
    let b = HostSetup::new().start();
    let t = Instant::now();
    rt.block_on(async move {
        let _ = a.stop();
        drop(b);
    });
    eprintln!("stop + drop inside a tokio task took {:?}", t.elapsed());
}

#[test]
fn a_failed_start_inside_an_async_context_does_not_panic() {
    if !ipv6_or_skip() {
        return;
    }
    let first = start_on(0).unwrap();
    let port = first.local_addr().port();
    let rt = runtime();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
            matches!(
                start_on(port),
                Err(v6cast_runtime::RuntimeError::AsyncContext)
            )
        })
    }));
    eprintln!(
        "start on a busy port inside a tokio task: {:?}",
        res.as_ref().map_err(|_| "panicked")
    );
    first.stop().unwrap();
    assert!(
        res.is_ok(),
        "HostSession::start panicked inside an async context"
    );
    assert!(res.unwrap(), "start inside an async context is refused");
}

#[test]
fn stop_is_prompt_under_every_state() {
    if !ipv6_or_skip() {
        return;
    }
    let loaded = std::env::var_os("QA_LOADED").is_some();
    let mut worst = Duration::ZERO;
    let mut did_not_stop = 0;
    for round in 0..12 {
        let host = HostSetup::big().start();
        let rt = runtime();
        let addr = host.local_addr();
        let viewers: Vec<Reading> = (0..(round % 5))
            .map(|i| {
                spawn_reader(
                    &rt,
                    rt.block_on(Viewer::connect(addr, TOKEN, &format!("v{i}")))
                        .unwrap(),
                )
            })
            .collect();
        match round % 4 {
            0 => {}
            1 => host.set_profile(Preset::P720, FrameRate::Fps60),
            2 => host.request_keyframe(),
            _ => pause(40),
        }
        let t = Instant::now();
        let r = host.stop();
        worst = worst.max(t.elapsed());
        // The test proves that stop never hangs. On a starved CPU
        // (QA_LOADED) the video thread may not end within its own limit:
        // stop then says so (DidNotStop, as documented) and returns anyway.
        match r {
            Ok(_) => {}
            Err(SessionError::DidNotStop(_)) if loaded => did_not_stop += 1,
            Err(e) => panic!("round {round}: {e}"),
        }
        for v in viewers {
            let _ = v.finish(&rt);
        }
    }
    eprintln!("worst stop over 12 rounds: {worst:?}; video thread left running: {did_not_stop}");
    // A loose ceiling, not a speed check: SESSION_STOP_TIMEOUT (3 s) bounds
    // every stop, and the host session tests check that a stop is prompt.
    assert!(worst < Duration::from_secs(5), "{worst:?}");
}

/// A wrapper whose viewer named "gappy" has no room while `blocked` is set.
struct Gate {
    inner: Arc<Session>,
    blocked: Arc<AtomicBool>,
}

impl DatagramSink for Gate {
    fn send_space(&self) -> usize {
        if self.blocked.load(Ordering::Relaxed) {
            0
        } else {
            self.inner.send_space()
        }
    }
    fn send(&self, d: Bytes) -> Result<(), SinkError> {
        DatagramSink::send(&*self.inner, d)
    }
    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

/// A viewer whose buffer is full now and then asks, through the fan-out, for
/// an IDR each time: it is back within the keyframe spacing, not after the
/// 2 s period.
#[test]
fn a_viewer_with_a_buffer_that_fills_now_and_then_gets_an_idr_each_time() {
    if !ipv6_or_skip() {
        return;
    }
    let blocked = Arc::new(AtomicBool::new(false));
    let b2 = Arc::clone(&blocked);
    let mut setup = HostSetup::new();
    setup.settings.sink = Some(Arc::new(move |s: Arc<Session>| -> Arc<dyn DatagramSink> {
        if s.peer_name() == "gappy" {
            Arc::new(Gate {
                inner: s,
                blocked: Arc::clone(&b2),
            })
        } else {
            s
        }
    }));
    let host = setup.start();
    let rt = runtime();
    let mut v = rt
        .block_on(Viewer::connect(host.local_addr(), TOKEN, "gappy"))
        .unwrap();
    let _ = idr_within(&rt, &mut v, STEP).expect("the first IDR");
    let mut waits = Vec::new();
    for _ in 0..5 {
        // Past the spacing since the last IDR, then a gap of 150 ms.
        pause(900);
        blocked.store(true, Ordering::Relaxed);
        pause(150);
        blocked.store(false, Ordering::Relaxed);
        let t = Instant::now();
        let idr =
            idr_within(&rt, &mut v, Duration::from_millis(1900)).expect("an IDR after the gap");
        waits.push(t.elapsed());
        let _ = idr;
    }
    eprintln!("wait for an IDR after a full-buffer gap: {waits:?}");
    // The spacing is 500 ms; the 2 s period must not be what brought it back.
    assert!(
        waits.iter().all(|w| *w < Duration::from_millis(800)),
        "{waits:?}"
    );
    host.stop().unwrap();
}

// ===========================================================================
// 8. Real encoders under a join / request storm: never two IDRs in a row
// ===========================================================================

/// 1280x720, openh264 (`software`) or the best backend (VA-API when the
/// container has the GPU, at 1280x720: well above 320x192). Viewers join,
/// leave and flood keyframe requests; no two frames in a row are IDRs and
/// every stream decodes from its first IDR.
fn storm_with_real_encoder(pref: v6cast_media::codec::BackendPreference) {
    use v6cast_media::codec::open_decoder;
    let mut setup = HostSetup::new();
    setup.preset = Preset::P720;
    setup.script = vec![Segment::moving(Duration::ZERO, r(1280, 720), 30)];
    setup.factory = Box::new(v6cast_runtime::AutoEncoders(pref));
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let steady = spawn_reader(
        &rt,
        rt.block_on(Viewer::connect(addr, TOKEN, "steady")).unwrap(),
    );
    let mut raw = rt
        .block_on(Raw::connect(addr, TOKEN.as_bytes(), "flood", None, true))
        .unwrap();
    let kr = ControlMessage::KeyframeRequest(KeyframeRequest {
        last_complete_frame_id: None,
    })
    .encode_frame()
    .unwrap();
    let started = Instant::now();
    let mut joiners = Vec::new();
    let mut n = 0;
    while started.elapsed() < Duration::from_secs(8) {
        // A few requests and a joiner every 60 ms; a profile flip now and then.
        let burst: Vec<u8> = kr.iter().cycle().take(kr.len() * 5).copied().collect();
        rt.block_on(raw.write(&burst)).unwrap();
        if n % 2 == 0 {
            let v = rt
                .block_on(Viewer::connect(addr, TOKEN, &format!("j{n}")))
                .unwrap();
            let r = spawn_reader(&rt, v);
            joiners.push(r);
        }
        if n % 25 == 24 {
            host.set_profile(
                if (n / 25) % 2 == 0 {
                    Preset::P1080
                } else {
                    Preset::P720
                },
                FrameRate::Fps30,
            );
        }
        // Leave the oldest after a while: with the steady and the flooding
        // viewer, at most 6 connections at once.
        if joiners.len() > 3 {
            let old = joiners.remove(0);
            old.leave.store(true, Ordering::Relaxed);
            let _ = old.finish(&rt);
        }
        n += 1;
        pause(60);
    }
    let (items, _) = steady.finish(&rt);
    let frames: Vec<&Frame> = items
        .iter()
        .filter_map(|(_, g)| if let Got::Frame(f) = g { Some(f) } else { None })
        .collect();
    let idrs = frames.iter().filter(|f| f.flags.is_keyframe()).count();
    // Two IDRs in a row are fine across a new stream (a new encoder starts
    // with an IDR, and the config comes with it); anywhere else they are the
    // VA-API rule broken.
    let cfg_times: Vec<Instant> = items
        .iter()
        .filter(|(_, g)| matches!(g, Got::Config(_)))
        .map(|(t, _)| *t)
        .collect();
    let timed: Vec<(Instant, &Frame)> = items
        .iter()
        .filter_map(|(t, g)| {
            if let Got::Frame(f) = g {
                Some((*t, f))
            } else {
                None
            }
        })
        .collect();
    let mut adjacent = 0;
    let mut at_stream_change = 0;
    for w in timed.windows(2) {
        let ((t0, a), (t1, b)) = (w[0], w[1]);
        if a.flags.is_keyframe()
            && b.flags.is_keyframe()
            && b.frame_id == a.frame_id.wrapping_add(1)
        {
            let near_config = cfg_times.iter().any(|c| {
                *c + Duration::from_millis(300) >= t0 && *c <= t1 + Duration::from_millis(300)
            });
            if near_config {
                at_stream_change += 1;
            } else {
                adjacent += 1;
                let size = |f: &Frame| {
                    sps_payloads(&f.data)
                        .first()
                        .and_then(|s| sps_resolution(s))
                };
                eprintln!(
                    "ADJACENT IDRs with no new stream: frame {} (ts {} us, {:?}) then {} (ts {} us, {:?})",
                    a.frame_id, a.timestamp_us, size(a), b.frame_id, b.timestamp_us, size(b)
                );
            }
        }
    }
    // Decode every frame from the first IDR. A new size restarts the decoder at its IDR.
    let mut decoder = open_decoder(v6cast_media::codec::BackendPreference::SoftwareOnly).unwrap();
    let mut decoded = 0;
    for f in &frames {
        if let Ok(Some(_)) = decoder.decode(&f.data) {
            decoded += 1;
        }
    }
    let stats = host.stats();
    eprintln!(
        "{pref:?}: {} frames, {idrs} IDRs in 8 s, adjacent IDRs {adjacent} (+{at_stream_change} at a new stream), decoded {decoded}; asked {} (covered {} of {} requests)",
        frames.len(), stats.keyframes_asked, stats.covered_requests, stats.keyframe_requests
    );
    assert_eq!(adjacent, 0, "two IDRs in a row");
    // Requested and periodic IDRs come at most every 500 ms (the spacing),
    // so twice per second of stream plus the first. Each new stream (the
    // first config and every profile flip) starts with an IDR of its own,
    // which the spacing does not hold back.
    // The stream's length from the host's timestamps: a loaded runner
    // delivers fewer frames than 30 per second, so the count says nothing.
    let span_us = match (frames.first(), frames.last()) {
        (Some(a), Some(b)) => b.timestamp_us.saturating_sub(a.timestamp_us),
        _ => 0,
    };
    let seconds = usize::try_from(span_us.div_ceil(1_000_000)).unwrap_or(usize::MAX);
    let most = seconds * 2 + 1 + cfg_times.len();
    assert!(
        idrs <= most,
        "{idrs} IDRs in {seconds} s with {} streams (at most {most})",
        cfg_times.len()
    );
    // On a starved CPU (QA_LOADED) frames go missing between the starved
    // host and the starved reader (46 frames in 8 s on one CPU shared with
    // five busy loops); the IDR and decode checks still hold there.
    if std::env::var_os("QA_LOADED").is_none() {
        assert!(contiguous_frames(&items));
    }
    assert_eq!(decoded, frames.len(), "every frame decodes");
    host.stop().unwrap();
}

#[test]
fn real_openh264_survives_a_join_and_request_storm_without_adjacent_idrs() {
    if !ipv6_or_skip() {
        return;
    }
    storm_with_real_encoder(v6cast_media::codec::BackendPreference::SoftwareOnly);
}

/// Uses VA-API when the machine has it (1280x720 and 1920x1080 only).
#[test]
fn real_auto_backend_survives_a_join_and_request_storm_without_adjacent_idrs() {
    if !ipv6_or_skip() {
        return;
    }
    storm_with_real_encoder(v6cast_media::codec::BackendPreference::Auto);
}

// ===========================================================================
// 9. Known problems, as tests that fail today (ignored; run with --ignored)
// ===========================================================================

#[test]
fn a_viewer_whose_task_panicked_is_removed() {
    if !ipv6_or_skip() {
        return;
    }
    let mut setup = HostSetup::new();
    setup.settings.event_queue = 1024;
    setup.settings.sink = Some(Arc::new(|session: Arc<Session>| -> Arc<dyn DatagramSink> {
        if session.peer_name() == "boom" {
            panic!("a sink wrapper that panics");
        }
        session
    }));
    let host = setup.start();
    let rt = runtime();
    let addr = host.local_addr();
    let _good = rt.block_on(Viewer::connect(addr, TOKEN, "good")).unwrap();
    // The host closes the connection as soon as the task panics, which can
    // be before `connect` has returned: then it fails with ClosedByPeer.
    let boom = rt.block_on(Viewer::connect(addr, TOKEN, "boom"));
    wait_until(
        Duration::from_secs(3),
        "the panicked viewer to be removed",
        || viewer_names(&host) == vec!["good".to_string()],
    );
    // The close reaches the viewer a moment after the host lists it gone.
    if let Ok(boom) = &boom {
        assert!(
            closed_within(&rt, boom, Duration::from_secs(1)),
            "its connection is still open"
        );
    }
    // Only "boom" can leave as Failed.
    wait_until(STEP, "its ViewerLeft event", || {
        host.events().try_iter().any(|e| {
            matches!(
                e,
                HostEvent::ViewerLeft {
                    reason: LeaveReason::Failed,
                    ..
                }
            )
        })
    });
    host.stop().unwrap();
}

#[test]
fn a_viewer_joining_just_after_an_idr_gets_an_idr_within_a_few_ticks() {
    const SPACING: Duration = Duration::from_millis(500);
    const TICK: Duration = Duration::from_nanos(33_333_334);
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut early = rt.block_on(Viewer::connect(addr, TOKEN, "early")).unwrap();
    for _ in 0..4 {
        loop {
            if rt.block_on(early.next_frame()).flags.is_keyframe() {
                break;
            }
        }
        pause(60);
        let t = Instant::now();
        let mut late = rt.block_on(Viewer::connect(addr, TOKEN, "late")).unwrap();
        let _ = idr_within(&rt, &mut late, STEP).expect("an IDR");
        let took = t.elapsed();
        eprintln!("joined 60 ms after an IDR: an IDR {took:?} later");
        // S3 acceptance (revised): within the keyframe spacing (D8) plus one
        // tick, with room for a loaded machine. The spacing is kept: never
        // two IDRs in a row for VA-API.
        assert!(
            took < SPACING + TICK + Duration::from_millis(150),
            "IDR {took:?} after joining 60 ms after an IDR"
        );
        late.session.close();
    }
    host.stop().unwrap();
}

#[test]
fn a_stuck_join_does_not_delay_the_next_viewer() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::big().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut first = rt.block_on(Viewer::connect(addr, TOKEN, "first")).unwrap();
    rt.block_on(first.next_frame());
    let w = ack_len("test host") as u32;
    let _stuck: Vec<Raw> = (0..4)
        .map(|i| {
            rt.block_on(Raw::connect(
                addr,
                TOKEN.as_bytes(),
                &format!("stuck{i}"),
                Some(w),
                false,
            ))
            .unwrap()
        })
        .collect();
    let t = Instant::now();
    let mut late = rt.block_on(Viewer::connect(addr, TOKEN, "late")).unwrap();
    let Got::Config(_) = rt.block_on(late.next()) else {
        panic!("config first")
    };
    let took = t.elapsed();
    assert!(
        took < Duration::from_millis(300),
        "StreamConfig after {took:?} behind 4 stuck joins"
    );
    host.stop().unwrap();
}

#[test]
fn a_preset_request_flood_does_not_hide_other_viewers_events() {
    if !ipv6_or_skip() {
        return;
    }
    let host = HostSetup::new().start();
    let rt = runtime();
    let addr = host.local_addr();
    let mut raw = rt
        .block_on(Raw::connect(addr, TOKEN.as_bytes(), "flood", None, true))
        .unwrap();
    let pr = ControlMessage::PresetRequest(PresetRequest {
        preset: Preset::P1440,
        frame_rate: FrameRate::Fps60,
    })
    .encode_frame()
    .unwrap();
    let burst: Vec<u8> = pr.iter().cycle().take(pr.len() * 300).copied().collect();
    rt.block_on(raw.write(&burst)).unwrap();
    wait_until(STEP, "the burst to be counted", || {
        host.viewers().iter().any(|v| v.preset_requests == 300)
    });
    // Now another viewer comes and goes; the host's reader never read an event.
    let v = rt.block_on(Viewer::connect(addr, TOKEN, "other")).unwrap();
    wait_until(STEP, "the viewer", || host.viewers().len() == 2);
    v.session.close();
    drop(v);
    wait_until(STEP, "the viewer to leave", || host.viewers().len() == 1);
    let events: Vec<HostEvent> = host.events().try_iter().collect();
    let saw_join = events
        .iter()
        .any(|e| matches!(e, HostEvent::ViewerJoined { name, .. } if name == "other"));
    let saw_left = events
        .iter()
        .any(|e| matches!(e, HostEvent::ViewerLeft { .. }));
    assert!(
        saw_join && saw_left,
        "join seen {saw_join}, leave seen {saw_left}, dropped {}",
        host.stats().dropped_events
    );
    host.stop().unwrap();
}
