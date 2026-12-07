//! Viewer and host sessions end to end: QUIC on `[::1]`, a synthetic source
//! on the system clock, openh264 on both sides.
//!
//! Tests start with `if !ipv6_or_skip() { return; }`; with
//! `V6CAST_REQUIRE_IPV6=1` (CI) a missing IPv6 loopback fails them instead.

use std::io::Write;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use v6cast_media::codec::{open_decoder, BackendPreference};
use v6cast_media::Resolution;
use v6cast_net::fanout::SinkError;
use v6cast_net::{DatagramSink, GroupToken, NetError, Session};
use v6cast_protocol::{AudioConfig, AudioOff, FrameRate, Preset};
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AudioInput, AudioSetup, AutoEncoders, BitrateReason, EndReason, HostAudio, HostConfig,
    HostEvent, HostSession, HostVideo, ManualOutput, Picture, RuntimeError, ScriptedAudio, Segment,
    SessionSettings, SharedClock, SinkWrapper, SyntheticSource, SystemClock, ViewerConfig,
    ViewerEvent, ViewerSession, ViewerSettings,
};

const TOKEN: &str = "a group token for the tests";
/// Longest wait for anything on loopback before a test fails.
const STEP: Duration = Duration::from_secs(10);
/// The synthetic screen: small, so openh264 keeps up on a busy runner.
const SCREEN: Resolution = Resolution {
    width: 640,
    height: 368,
};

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

/// A host sending the moving synthetic screen at Native 30 fps, software
/// encoder.
fn host(settings: SessionSettings) -> HostSession {
    host_with_audio(settings, AudioSetup::Off(AudioOff::Disabled))
}

fn host_with_audio(settings: SessionSettings, audio: AudioSetup) -> HostSession {
    let clock: SharedClock = Arc::new(SystemClock);
    let mut config = HostConfig::new(0, GroupToken::new(TOKEN).unwrap(), "test host");
    config.bind = loopback(0);
    config.preset = Preset::Native;
    config.frame_rate = FrameRate::Fps30;
    let epoch = clock.epoch_now();
    let video = HostVideo::new(
        &config,
        epoch,
        Box::new(AutoEncoders(BackendPreference::SoftwareOnly)),
        clock.now(),
    );
    let source = SyntheticSource::new(
        Arc::clone(&clock),
        epoch,
        vec![Segment::moving(Duration::ZERO, SCREEN, 30)],
        output_for(Preset::Native),
    );
    HostSession::start_with_audio(&config, settings, video, Box::new(source), clock, audio)
        .expect("host session starts")
}

fn viewer_config(host: &HostSession, token: &str, name: &str) -> ViewerConfig {
    ViewerConfig::new(
        loopback(host.local_addr().port()),
        GroupToken::new(token).unwrap(),
        name,
    )
}

fn connect(host: &HostSession, name: &str) -> ViewerSession {
    let decoder = open_decoder(BackendPreference::SoftwareOnly).unwrap();
    ViewerSession::connect(
        &viewer_config(host, TOKEN, name),
        ViewerSettings::default(),
        Box::new(decoder),
    )
    .expect("viewer connects")
}

fn picture(viewer: &ViewerSession) -> Picture {
    viewer.pictures().wait_timeout(STEP).expect("a picture")
}

/// Viewer events until `want` matches one (returned), within `STEP`.
fn viewer_event(viewer: &ViewerSession, want: impl Fn(&ViewerEvent) -> bool) -> ViewerEvent {
    let deadline = Instant::now() + STEP;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match viewer.events().recv_timeout(left) {
            Ok(e) if want(&e) => return e,
            Ok(_) => {}
            Err(_) => panic!("no such viewer event within {STEP:?}"),
        }
    }
}

fn host_event(host: &HostSession, want: impl Fn(&HostEvent) -> bool) -> HostEvent {
    let deadline = Instant::now() + STEP;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match host.events().recv_timeout(left) {
            Ok(e) if want(&e) => return e,
            Ok(_) => {}
            Err(_) => panic!("no such host event within {STEP:?}"),
        }
    }
}

/// `n` pictures, waiting for each.
fn pictures(viewer: &ViewerSession, n: usize) -> Vec<Picture> {
    (0..n).map(|_| picture(viewer)).collect()
}

#[test]
fn a_viewer_shows_the_host_stream() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let viewer = connect(&host, "alice");
    assert_eq!(viewer.host_name(), "test host");
    let ViewerEvent::StreamStarted(config) =
        viewer_event(&viewer, |e| matches!(e, ViewerEvent::StreamStarted(_)))
    else {
        unreachable!()
    };
    assert_eq!((config.width, config.height), (640, 368));
    assert_eq!(viewer.stream_config(), Some(config));
    // Sent before the StreamConfig, on the same stream.
    assert_eq!(
        viewer.audio_config(),
        Some(AudioConfig::Off(AudioOff::Disabled))
    );

    let first = picture(&viewer);
    assert!(first.keyframe, "the first picture is the joining IDR");
    assert_eq!(first.frame.resolution(), SCREEN);
    let later = pictures(&viewer, 20);
    // In order, on the host's clock.
    for pair in later.windows(2) {
        assert!(pair[1].timestamp_us > pair[0].timestamp_us);
    }
    let report = viewer.stop().unwrap();
    assert_eq!(report.ended, Some(EndReason::Stopped));
    let s = report.stats;
    assert_eq!(s.decode.errors, 0);
    assert!(s.decode.pictures >= 21);
    assert_eq!(host.stats().encoder, Some(v6cast_media::Backend::Software));
    host_event(&host, |e| matches!(e, HostEvent::ViewerLeft { .. }));
    host.stop().unwrap();
}

/// Scripted audio handed out at a capture's pace: a 10 ms chunk every 10 ms.
struct RealTime {
    inner: ScriptedAudio,
    next: Instant,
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
fn the_viewer_is_told_about_the_audio_and_receives_it() {
    if !ipv6_or_skip() {
        return;
    }
    let audio = HostAudio::new(Box::new(RealTime {
        inner: ScriptedAudio::tone(20.0, 0),
        next: Instant::now(),
    }));
    let opus = audio.config();
    let host = host_with_audio(SessionSettings::default(), AudioSetup::On(audio));
    let output = ManualOutput::new();
    let viewer = ViewerSession::connect_with_audio(
        &viewer_config(&host, TOKEN, "listener"),
        ViewerSettings::default(),
        Box::new(open_decoder(BackendPreference::SoftwareOnly).unwrap()),
        Box::new(output.clone()),
    )
    .expect("viewer connects");
    let ViewerEvent::AudioAnnounced(announced) =
        viewer_event(&viewer, |e| matches!(e, ViewerEvent::AudioAnnounced(_)))
    else {
        unreachable!()
    };
    assert_eq!(announced, AudioConfig::Opus(opus));
    assert_eq!(viewer.audio_config(), Some(announced));
    assert_eq!(
        viewer_event(&viewer, |e| matches!(e, ViewerEvent::AudioStarted(_))),
        ViewerEvent::AudioStarted("manual".into())
    );
    // The video is not held up by the audio next to it. The slot keeps only
    // the newest picture, so the joining IDR may already have been replaced
    // while the audio events were awaited (a slow CI runner): check that
    // pictures come, not which one is first.
    let first = picture(&viewer);
    assert_eq!(first.frame.resolution(), SCREEN);
    pictures(&viewer, 10);
    let deadline = Instant::now() + STEP;
    while viewer.stats().audio_frames < 20 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Played as a device would: 10 ms every 10 ms, for half a second.
    let mut played = Vec::new();
    let start = Instant::now();
    for i in 1..=50u32 {
        played.extend(output.pull(480).expect("started"));
        std::thread::sleep(
            (start + Duration::from_millis(10) * i).saturating_duration_since(Instant::now()),
        );
    }
    let peak = played.iter().fold(0f32, |p, s| p.max(s.abs()));
    assert!(peak > 0.3, "the host's tone plays: peak {peak}");
    // The sound heard and the pictures are stamped on the host's one clock.
    let heard = viewer.audio_heard().expect("sound is heard");
    let apart = heard.timestamp_us.abs_diff(first.timestamp_us);
    assert!(apart < 5_000_000, "{apart} us between sound and picture");
    let report = viewer.stop().unwrap();
    assert!(
        report.stats.audio_frames >= 20,
        "{} audio frames",
        report.stats.audio_frames
    );
    assert_eq!(report.stats.decode.errors, 0);
    let a = report.stats.audio;
    assert!(a.played >= 40, "{a:?}");
    assert_eq!(a.decode_errors, 0, "{a:?}");
    let host_report = host.stop().unwrap();
    assert_eq!(host_report.audio.queue_drops, 0);
}

#[test]
fn a_wrong_token_is_refused() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let decoder = open_decoder(BackendPreference::SoftwareOnly).unwrap();
    let refused = ViewerSession::connect(
        &viewer_config(&host, "not the group token at all", "mallory"),
        ViewerSettings::default(),
        Box::new(decoder),
    );
    assert!(
        matches!(refused, Err(RuntimeError::Net(NetError::AuthRejected))),
        "{refused:?}"
    );
    host.stop().unwrap();
}

#[test]
fn several_viewers_see_the_same_stream() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let viewers: Vec<ViewerSession> = ["a", "b", "c"].iter().map(|n| connect(&host, n)).collect();
    for viewer in &viewers {
        let p = pictures(viewer, 10);
        assert_eq!(p[0].frame.resolution(), SCREEN);
    }
    assert_eq!(host.viewers().len(), 3);
    for viewer in viewers {
        assert_eq!(viewer.stop().unwrap().stats.decode.errors, 0);
    }
    host.stop().unwrap();
}

#[test]
fn a_host_profile_change_reaches_the_viewer() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let viewer = connect(&host, "alice");
    picture(&viewer);
    host.set_profile(Preset::P720, FrameRate::Fps60);
    let ViewerEvent::StreamStarted(config) = viewer_event(
        &viewer,
        |e| matches!(e, ViewerEvent::StreamStarted(c) if c.frame_rate == FrameRate::Fps60),
    ) else {
        unreachable!()
    };
    assert_eq!(config.preset, Preset::P720);
    // Pictures go on after the new stream's IDR.
    let after = pictures(&viewer, 10);
    assert!(after.iter().all(|p| p.frame.resolution() == SCREEN));
    assert_eq!(viewer.stop().unwrap().stats.decode.errors, 0);
    host.stop().unwrap();
}

#[test]
fn a_bitrate_change_reaches_the_encoder_and_the_viewer_goes_on() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let viewer = connect(&host, "alice");
    picture(&viewer);
    host.set_bitrate(Some(1_500_000));
    let deadline = Instant::now() + STEP;
    while host.video_snapshot().bitrate_bps != 1_500_000 {
        assert!(Instant::now() < deadline, "the bitrate was not applied");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(host.video_snapshot().video.bitrate_changes, 1);
    // openh264 is rebuilt for a new bitrate: the viewer gets an IDR and goes on.
    let after = pictures(&viewer, 10);
    assert!(after.iter().all(|p| p.frame.resolution() == SCREEN));
    assert_eq!(viewer.stop().unwrap().stats.decode.errors, 0);
    host.stop().unwrap();
}

#[test]
fn a_viewer_preset_request_reaches_the_host() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let viewer = connect(&host, "alice");
    picture(&viewer);
    viewer.request_preset(Preset::P1080, FrameRate::Fps60);
    let event = host_event(&host, |e| matches!(e, HostEvent::PresetRequested { .. }));
    assert!(matches!(
        event,
        HostEvent::PresetRequested {
            preset: Preset::P1080,
            frame_rate: FrameRate::Fps60,
            ..
        }
    ));
    drop(viewer);
    host.stop().unwrap();
}

#[test]
fn the_viewer_sends_telemetry() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let mut config = viewer_config(&host, TOKEN, "alice");
    config.telemetry_interval = Duration::from_millis(100);
    let decoder = open_decoder(BackendPreference::SoftwareOnly).unwrap();
    let viewer =
        ViewerSession::connect(&config, ViewerSettings::default(), Box::new(decoder)).unwrap();
    picture(&viewer);
    let deadline = Instant::now() + STEP;
    loop {
        // The first report may come before the bandwidth is measured.
        let got = host
            .viewers()
            .iter()
            .find_map(|v| v.telemetry.filter(|r| r.bandwidth_bps > 0));
        if let Some(report) = got {
            assert!(report.loss_ppm <= 1_000_000, "{report:?}");
            break;
        }
        assert!(Instant::now() < deadline, "no telemetry within {STEP:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(viewer);
    host.stop().unwrap();
}

#[test]
fn the_host_stopping_ends_the_viewer() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings::default());
    let viewer = connect(&host, "alice");
    picture(&viewer);
    host.stop().unwrap();
    assert_eq!(
        viewer_event(&viewer, |e| matches!(e, ViewerEvent::Ended(_))),
        ViewerEvent::Ended(EndReason::HostClosed)
    );
    assert_eq!(viewer.ended(), Some(EndReason::HostClosed));
    // The renderer is told no more pictures come once the viewer stops.
    let pictures = Arc::clone(viewer.pictures());
    viewer.stop().unwrap();
    assert!(pictures.is_closed());
}

/// Drops one datagram in `every`.
struct Lossy {
    inner: Arc<Session>,
    every: usize,
    count: AtomicUsize,
}

impl DatagramSink for Lossy {
    fn send_space(&self) -> usize {
        self.inner.send_space()
    }
    fn send(&self, datagram: Bytes) -> Result<(), SinkError> {
        if self.count.fetch_add(1, Ordering::Relaxed) % self.every == self.every / 2 {
            return Ok(());
        }
        DatagramSink::send(&*self.inner, datagram)
    }
    fn is_closed(&self) -> bool {
        DatagramSink::is_closed(&*self.inner)
    }
}

fn lossy(every: usize) -> SinkWrapper {
    Arc::new(move |session| {
        Arc::new(Lossy {
            inner: session,
            every,
            count: AtomicUsize::new(0),
        })
    })
}

#[test]
fn heavy_loss_makes_the_host_lower_its_bitrate() {
    if !ipv6_or_skip() {
        return;
    }
    let host = host(SessionSettings {
        sink: Some(lossy(10)),
        ..SessionSettings::default()
    });
    let start = host.video_snapshot().bitrate_bps;
    let viewer = connect(&host, "alice");
    let event = host_event(&host, |e| matches!(e, HostEvent::BitrateChanged { .. }));
    let HostEvent::BitrateChanged {
        bitrate_bps,
        reason,
    } = event
    else {
        unreachable!()
    };
    assert_eq!(reason, BitrateReason::Congestion);
    assert!(bitrate_bps < start, "{bitrate_bps} not below {start}");
    let deadline = Instant::now() + STEP;
    while host.video_snapshot().bitrate_bps != bitrate_bps {
        assert!(Instant::now() < deadline, "the new bitrate was not applied");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(viewer);
    host.stop().unwrap();
}

#[test]
fn a_fixed_bitrate_or_the_setting_turns_the_adaptation_off() {
    if !ipv6_or_skip() {
        return;
    }
    for fixed in [false, true] {
        let host = host(SessionSettings {
            sink: Some(lossy(10)),
            adaptive_bitrate: fixed,
            ..SessionSettings::default()
        });
        if fixed {
            host.set_bitrate(Some(5_000_000));
            assert_eq!(host.fixed_bitrate(), Some(5_000_000));
        }
        let viewer = connect(&host, "alice");
        // Loss is reported every second; the adaptation would act within 4 s.
        let until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < until {
            if let Ok(e) = host.events().recv_timeout(Duration::from_millis(100)) {
                assert!(
                    !matches!(e, HostEvent::BitrateChanged { .. }),
                    "adapted although {}",
                    if fixed { "fixed" } else { "turned off" }
                );
            }
        }
        drop(viewer);
        host.stop().unwrap();
    }
}

#[test]
fn under_loss_the_viewer_asks_for_idrs_and_recovers() {
    if !ipv6_or_skip() {
        return;
    }
    // Rare enough that most IDRs (tens of datagrams) arrive whole.
    let host = host(SessionSettings {
        sink: Some(lossy(150)),
        ..SessionSettings::default()
    });
    let viewer = connect(&host, "alice");
    picture(&viewer);
    let deadline = Instant::now() + Duration::from_secs(30);
    // Two losses seen, then an IDR picture after them: the viewer recovered.
    while viewer.stats().gate.gaps < 2 {
        assert!(Instant::now() < deadline, "no losses seen");
        picture(&viewer);
    }
    while !picture(&viewer).keyframe {
        assert!(Instant::now() < deadline, "the viewer did not recover");
    }
    let s = viewer.stop().unwrap().stats;
    assert!(s.keyframe_requests > 0, "{s:?}");
    assert_eq!(s.decode.errors, 0, "nothing broken reached the decoder");
    assert!(host.stats().keyframe_requests > 0);
    host.stop().unwrap();
}
