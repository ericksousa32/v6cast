//! Edge cases of the S2 host video pipeline (`HostVideo`, `HostVideoThread`,
//! `SyntheticSource`), through the public surface only: QA's review suite.
//!
//! Real encoders open only at 640x368 and above. With the `vaapi` feature
//! and a VA-API device the `Auto` runs use it; without one they run on
//! openh264, print `SKIPPED (VA-API): ...`, and pass, unless
//! `V6CAST_REQUIRE_VAAPI=1` is set (the container runs), which makes a
//! missing device a failure, as in the v6cast-media hardware tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use v6cast_media::capture::{CaptureError, MediaEpoch, OutputSize};
use v6cast_media::codec::h264::{sps_payloads, sps_resolution};
use v6cast_media::codec::{open_decoder, probe, BackendPreference, EncoderConfig};
use v6cast_media::scale::ScaleError;
use v6cast_media::{
    Backend, CodecError, EncodedFrame, FrameRate, Preset, Resolution, VideoDecoder, VideoEncoder,
    YuvFrame,
};
use v6cast_net::GroupToken;
use v6cast_runtime::source::{is_transient, output_for};
use v6cast_runtime::{
    AutoEncoders, Clock, EncoderFactory, HostConfig, HostVideo, HostVideoThread, ManualClock,
    Motion, Segment, SharedClock, SyntheticSource, SystemClock, ThreadError, VideoCommand,
    VideoEvent, VideoSource,
};

const WAIT: Duration = Duration::from_secs(10);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn r(w: u32, h: u32) -> Resolution {
    Resolution::new(w, h)
}

fn config(preset: Preset, rate: FrameRate) -> HostConfig {
    let mut c = HostConfig::new(0, GroupToken::new([5u8; 16]).unwrap(), "qa");
    c.preset = preset;
    c.frame_rate = rate;
    c
}

// ---------------------------------------------------------------------------
// A fake encoder: IDR when asked and for its first frame.
// ---------------------------------------------------------------------------

struct Fake {
    config: EncoderConfig,
    wants_idr: bool,
    count: u64,
    slow_from: Option<(u64, Duration)>,
    panic_at: Option<u64>,
}

impl VideoEncoder for Fake {
    fn backend(&self) -> Backend {
        Backend::Software
    }
    fn config(&self) -> &EncoderConfig {
        &self.config
    }
    fn encode(&mut self, frame: &YuvFrame, ts: u64) -> Result<Option<EncodedFrame>, CodecError> {
        assert_eq!(
            frame.resolution(),
            self.config.resolution,
            "a frame of another size reached this encoder"
        );
        self.count += 1;
        if let Some((n, d)) = self.slow_from {
            if self.count >= n {
                std::thread::sleep(d);
            }
        }
        if self.panic_at == Some(self.count) {
            panic!("fake encoder panic");
        }
        let keyframe = std::mem::take(&mut self.wants_idr);
        Ok(Some(EncodedFrame {
            data: vec![0; if keyframe { 100 } else { 10 }],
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
struct Fakes {
    opened: Arc<Mutex<Vec<EncoderConfig>>>,
    refuse: Vec<Resolution>,
    slow_from: Option<(u64, Duration)>,
    panic_at: Option<u64>,
}

impl EncoderFactory for Fakes {
    fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        if self.refuse.contains(&config.resolution) {
            return Err(CodecError::Unavailable("refused"));
        }
        self.opened.lock().unwrap().push(config.clone());
        Ok(Box::new(Fake {
            config: config.clone(),
            wants_idr: true,
            count: 0,
            slow_from: self.slow_from,
            panic_at: self.panic_at,
        }))
    }
}

// ---------------------------------------------------------------------------
// A rig on a manual clock.
// ---------------------------------------------------------------------------

struct Rig {
    clock: ManualClock,
    video: HostVideo,
    source: SyntheticSource,
}

impl Rig {
    fn new(
        preset: Preset,
        rate: FrameRate,
        script: Vec<Segment>,
        factory: Box<dyn EncoderFactory>,
    ) -> Self {
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let epoch = clock.epoch_now();
        let video = HostVideo::new(&config(preset, rate), epoch, factory, clock.now());
        let source = SyntheticSource::new(shared, epoch, script, output_for(preset));
        Self {
            clock,
            video,
            source,
        }
    }

    /// Runs the next tick: moves the time to it, polls and ticks.
    fn step(&mut self) -> Vec<VideoEvent> {
        let at = self.video.next_tick_at();
        self.clock
            .advance(at.saturating_duration_since(self.clock.now()));
        self.video.poll_source(&mut self.source).unwrap();
        self.video.tick(self.clock.now())
    }

    fn set_profile(&mut self, preset: Preset, rate: FrameRate) {
        let now = self.clock.now();
        self.video.set_profile(preset, rate, &mut self.source, now);
    }
}

fn frames(events: &[VideoEvent]) -> Vec<(u64, u64, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            VideoEvent::Frame(f) => Some((f.tick, f.timestamp_us, f.keyframe)),
            _ => None,
        })
        .collect()
}

fn count_configs(events: &[VideoEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, VideoEvent::Config(_)))
        .count()
}

// ---------------------------------------------------------------------------
// Timestamps across profile changes
// ---------------------------------------------------------------------------

#[test]
fn one_profile_change_after_any_tick_keeps_timestamps_increasing() {
    // 60 -> 30 and 30 -> 60 changes right after every kind of tick (even and
    // odd indexes), at the very instant of the tick.
    for from in [FrameRate::Fps60, FrameRate::Fps30] {
        let to = if from == FrameRate::Fps60 {
            FrameRate::Fps30
        } else {
            FrameRate::Fps60
        };
        for change_at in 3..12 {
            let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
            let mut rig = Rig::new(Preset::Native, from, script, Box::new(Fakes::default()));
            let mut events = Vec::new();
            for k in 0..30 {
                events.extend(rig.step());
                if k == change_at {
                    rig.set_profile(Preset::Native, to);
                }
            }
            let ts: Vec<u64> = frames(&events).iter().map(|f| f.1).collect();
            assert!(
                ts.windows(2).all(|w| w[1] > w[0]),
                "{from:?}->{to:?} after tick {change_at}: {ts:?}"
            );
        }
    }
}

#[test]
fn two_profile_changes_at_one_instant_keep_timestamps_increasing() {
    // The host thread applies queued commands with one `clock.now()`: the
    // second change finds no tick of the pacer made by the first.
    for change_at in 3..12 {
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let mut rig = Rig::new(
            Preset::Native,
            FrameRate::Fps60,
            script,
            Box::new(Fakes::default()),
        );
        let mut events = Vec::new();
        for k in 0..40 {
            events.extend(rig.step());
            if k == change_at {
                rig.set_profile(Preset::Native, FrameRate::Fps30);
                rig.set_profile(Preset::Native, FrameRate::Fps60);
            }
        }
        let ts: Vec<u64> = frames(&events).iter().map(|f| f.1).collect();
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "two changes after tick {change_at}: {ts:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Model-based random runs with a fake encoder
// ---------------------------------------------------------------------------

fn random_script(rng: &mut Rng) -> Vec<Segment> {
    let sizes = [
        r(640, 368),
        r(1280, 720),
        r(1920, 1080),
        r(2560, 1440),
        r(400, 300),
    ];
    let n = 2 + rng.below(4) as usize;
    (0..n)
        .map(|i| {
            let source = sizes[rng.below(sizes.len() as u64) as usize];
            let duration = if i + 1 == n {
                Duration::ZERO
            } else {
                Duration::from_millis(200 + rng.below(1500))
            };
            let motion = match rng.below(5) {
                0 => Motion::Still,
                1 => Motion::EmptyBuffers {
                    fps: 5 + rng.below(30) as u32,
                },
                _ => Motion::Moving {
                    fps: 5 + rng.below(56) as u32,
                },
            };
            Segment {
                duration,
                source,
                motion,
            }
        })
        .collect()
}

#[test]
fn random_runs_keep_the_stream_invariants() {
    let presets = [Preset::P720, Preset::P1080, Preset::P1440, Preset::Native];
    let rates = [FrameRate::Fps30, FrameRate::Fps60];
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let preset = presets[rng.below(4) as usize];
        let rate = rates[rng.below(2) as usize];
        let script = random_script(&mut rng);
        let log = Fakes::default();
        let mut rig = Rig::new(preset, rate, script.clone(), Box::new(log.clone()));
        let mut events = Vec::new();
        let mut last_change = None;
        let mut final_profile = (preset, rate);
        let end = rig.clock.now() + Duration::from_secs(5);
        while rig.video.next_tick_at() < end {
            events.extend(rig.step());
            match rng.below(100) {
                0..=2 => {
                    let p = presets[rng.below(4) as usize];
                    let f = rates[rng.below(2) as usize];
                    rig.set_profile(p, f);
                    final_profile = (p, f);
                    last_change = Some(rig.clock.now());
                }
                3..=5 => rig.video.request_keyframe(),
                _ => {}
            }
        }
        let ctx = format!("seed {seed} script {script:?}");
        let fr = frames(&events);
        assert!(
            fr.windows(2).all(|w| w[1].1 > w[0].1),
            "{ctx}: timestamps not increasing: {:?}",
            fr.iter().map(|f| f.1).collect::<Vec<_>>()
        );
        // A Config is followed by an IDR frame, and a stream is not
        // announced twice in a row with the same settings.
        let mut last_config = None;
        for (i, e) in events.iter().enumerate() {
            if let VideoEvent::Config(c) = e {
                assert_ne!(
                    last_config,
                    Some(*c),
                    "{ctx}: the same stream announced twice"
                );
                last_config = Some(*c);
                match events.get(i + 1) {
                    Some(VideoEvent::Frame(f)) => assert!(f.keyframe, "{ctx}: no IDR after config"),
                    None => {}
                    other => panic!("{ctx}: config followed by {other:?}"),
                }
            }
        }
        // Two IDRs in a row only across a new stream.
        let mut prev_idr = false;
        for e in &events {
            match e {
                VideoEvent::Config(_) => prev_idr = false,
                VideoEvent::Frame(f) => {
                    assert!(!(prev_idr && f.keyframe), "{ctx}: two IDRs in a row");
                    prev_idr = f.keyframe;
                }
                _ => {}
            }
        }
        assert_eq!(
            log.opened.lock().unwrap().len(),
            count_configs(&events),
            "{ctx}"
        );
        assert_eq!(
            rig.video.stats().encoders_opened as usize,
            count_configs(&events),
            "{ctx}"
        );
        // The last stream follows the last change, when time was left.
        if let (Some(at), Some(VideoEvent::Config(c))) = (
            last_change,
            events.iter().rfind(|e| matches!(e, VideoEvent::Config(_))),
        ) {
            let moving_last = matches!(script.last().unwrap().motion, Motion::Moving { .. });
            if end.saturating_duration_since(at) > Duration::from_millis(1200) && moving_last {
                assert_eq!(c.frame_rate, final_profile.1, "{ctx}: rate");
                assert_eq!(c.preset, final_profile.0, "{ctx}: preset");
            }
        }
    }
}

#[test]
fn a_size_without_an_encoder_does_not_stop_the_other_sizes() {
    let log = Fakes {
        refuse: vec![r(1280, 720)],
        ..Default::default()
    };
    let script = vec![
        Segment::moving(Duration::from_millis(500), r(640, 368), 30),
        Segment::moving(Duration::from_millis(500), r(1280, 720), 30),
        Segment::moving(Duration::from_millis(500), r(1280, 720), 30),
        Segment::moving(Duration::ZERO, r(640, 368), 30),
    ];
    let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, Box::new(log));
    let mut events = Vec::new();
    let end = rig.clock.now() + Duration::from_millis(2200);
    while rig.video.next_tick_at() < end {
        events.extend(rig.step());
    }
    let failed = events
        .iter()
        .filter(|e| matches!(e, VideoEvent::OpenFailed { .. }))
        .count();
    assert_eq!(failed, 1, "one attempt for the whole 1 s of 1280x720");
    assert_eq!(count_configs(&events), 2, "640x368, then 640x368 again");
    let fr = frames(&events);
    assert!((35..=37).contains(&fr.len()), "{}", fr.len());
    assert!(fr.windows(2).all(|w| w[1].1 > w[0].1));
}

// ---------------------------------------------------------------------------
// Real encoders: openh264 and, with a device, VA-API (>= 640x368 only)
// ---------------------------------------------------------------------------

/// True when a VA-API H.264 encoder is there. With `V6CAST_REQUIRE_VAAPI=1`
/// a missing one is a failure, so a container run cannot pass by skipping.
fn vaapi_available() -> bool {
    let ok = probe()
        .iter()
        .any(|c| c.backend == Backend::Vaapi && c.encode);
    if !ok {
        let why = if cfg!(all(target_os = "linux", feature = "vaapi")) {
            "no VA-API device with H.264 encode (is /dev/dri available?)"
        } else {
            "built without the `vaapi` feature"
        };
        let required = std::env::var("V6CAST_REQUIRE_VAAPI").is_ok_and(|v| v == "1");
        assert!(!required, "V6CAST_REQUIRE_VAAPI is set but: {why}");
        eprintln!("SKIPPED (VA-API): {why}; the Auto run uses software");
    }
    ok
}

struct Recording<F> {
    inner: F,
    opened: Arc<Mutex<Vec<(Resolution, Backend)>>>,
}

impl<F: EncoderFactory> EncoderFactory for Recording<F> {
    fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        let e = self.inner.open(config)?;
        if e.backend() == Backend::Vaapi {
            assert!(
                config.resolution.width >= 320 && config.resolution.height >= 192,
                "VA-API opened below 320x192: {}",
                config.resolution
            );
        }
        self.opened
            .lock()
            .unwrap()
            .push((config.resolution, e.backend()));
        Ok(e)
    }
}

/// Runs the pipeline with real encoders through a size change, a rate and
/// preset change, and keyframe requests at awkward moments; decodes the
/// whole stream.
fn real_encoder_run(pref: BackendPreference) {
    let opened = Arc::new(Mutex::new(Vec::new()));
    let factory = Box::new(Recording {
        inner: AutoEncoders(pref),
        opened: Arc::clone(&opened),
    });
    // 640x368 moving, then still, then 1280x720 moving.
    let script = vec![
        Segment::moving(Duration::from_millis(1200), r(640, 368), 30),
        Segment::still(Duration::from_millis(1200), r(640, 368)),
        Segment::moving(Duration::ZERO, r(1280, 720), 30),
    ];
    let mut rig = Rig::new(Preset::Native, FrameRate::Fps60, script, factory);
    let mut events = Vec::new();
    let mut tick = 0u64;
    let end = rig.clock.now() + Duration::from_millis(4200);
    while rig.video.next_tick_at() < end {
        events.extend(rig.step());
        tick += 1;
        match tick {
            // Right after the first IDR, and again a frame later.
            1..=3 => rig.video.request_keyframe(),
            // Around the 500 ms spacing.
            29..=31 => rig.video.request_keyframe(),
            // Rate change (rebuilds the encoder) with a request pending.
            100 => {
                rig.video.request_keyframe();
                rig.set_profile(Preset::Native, FrameRate::Fps30);
            }
            _ => {}
        }
    }
    let fr = frames(&events);
    assert!(fr.windows(2).all(|w| w[1].1 > w[0].1), "timestamps");
    let mut prev_idr = false;
    let mut idrs = Vec::new();
    for e in &events {
        match e {
            VideoEvent::Config(_) => prev_idr = false,
            VideoEvent::Frame(f) => {
                assert!(
                    !(prev_idr && f.keyframe),
                    "two IDRs in a row at tick {} ({pref:?})",
                    f.tick
                );
                prev_idr = f.keyframe;
                if f.keyframe {
                    idrs.push(f.tick);
                }
            }
            _ => {}
        }
    }
    // Every Config is followed by an IDR whose SPS has the announced size.
    for (i, e) in events.iter().enumerate() {
        if let VideoEvent::Config(c) = e {
            let VideoEvent::Frame(f) = &events[i + 1] else {
                panic!("frame after config")
            };
            assert!(f.keyframe);
            let sps = sps_payloads(&f.data);
            assert_eq!(
                sps_resolution(sps[0]),
                Some(r(u32::from(c.width), u32::from(c.height))),
                "SPS size = announced size"
            );
        }
    }
    // The whole stream decodes: one picture per frame after the first IDR.
    let mut decoder = open_decoder(BackendPreference::SoftwareOnly).unwrap();
    let mut pictures = 0;
    let mut sizes = Vec::new();
    for e in &events {
        if let VideoEvent::Frame(f) = e {
            if let Some(p) = decoder.decode(&f.data).expect("decodes") {
                pictures += 1;
                if sizes.last() != Some(&p.resolution()) {
                    sizes.push(p.resolution());
                }
            }
        }
    }
    assert_eq!(pictures, fr.len(), "every frame decodes to a picture");
    assert_eq!(sizes, vec![r(640, 368), r(1280, 720)], "{sizes:?}");
    let opened = opened.lock().unwrap().clone();
    assert!(opened.len() >= 3, "{opened:?}");
    for (size, backend) in &opened {
        if size.width < 320 || size.height < 192 {
            assert_eq!(*backend, Backend::Software, "{size}");
        }
    }
    if pref == BackendPreference::SoftwareOnly {
        assert!(opened.iter().all(|(_, b)| *b == Backend::Software));
    } else if vaapi_available() {
        // Every size here is at least 640x368: all on VA-API.
        assert!(
            opened.iter().all(|(_, b)| *b == Backend::Vaapi),
            "{opened:?}"
        );
    }
    eprintln!("{pref:?}: IDRs at {idrs:?}, encoders {opened:?}");
}

#[test]
fn real_openh264_through_size_rate_and_request_changes() {
    real_encoder_run(BackendPreference::SoftwareOnly);
}

#[test]
fn real_auto_backend_through_size_rate_and_request_changes() {
    // With a VA-API device (the local container) this runs on VA-API; in CI
    // it is the same as the software run.
    real_encoder_run(BackendPreference::Auto);
}

#[test]
fn a_request_pending_when_the_encoder_is_rebuilt_gives_one_idr() {
    for pref in [BackendPreference::SoftwareOnly, BackendPreference::Auto] {
        let script = vec![Segment::moving(Duration::ZERO, r(640, 368), 30)];
        let mut rig = Rig::new(
            Preset::Native,
            FrameRate::Fps30,
            script,
            Box::new(AutoEncoders(pref)),
        );
        let mut events = Vec::new();
        for k in 0..90 {
            events.extend(rig.step());
            // 1 s: request, change the rate in the same breath.
            if k == 40 {
                rig.video.request_keyframe();
                rig.set_profile(Preset::Native, FrameRate::Fps60);
            }
        }
        let after_config: Vec<bool> = {
            let at = events
                .iter()
                .rposition(|e| matches!(e, VideoEvent::Config(_)))
                .unwrap();
            frames(&events[at..]).iter().map(|f| f.2).collect()
        };
        assert!(after_config[0], "{pref:?}: first frame is an IDR");
        assert!(
            after_config[1..10].iter().all(|k| !k),
            "{pref:?}: a second IDR right after the new stream's first: {:?}",
            &after_config[..10]
        );
    }
}

// ---------------------------------------------------------------------------
// SyntheticSource and is_transient
// ---------------------------------------------------------------------------

fn manual_source(script: Vec<Segment>, output: OutputSize) -> (SyntheticSource, ManualClock) {
    let clock = ManualClock::new();
    let shared: SharedClock = Arc::new(clock.clone());
    let epoch = clock.epoch_now();
    (SyntheticSource::new(shared, epoch, script, output), clock)
}

#[test]
fn a_zero_size_source_is_a_transient_error_not_a_panic() {
    let script = vec![
        Segment::moving(Duration::from_millis(100), r(0, 0), 30),
        Segment::moving(Duration::from_millis(100), r(0, 720), 30),
        Segment::moving(Duration::ZERO, r(640, 368), 30),
    ];
    let (mut s, clock) = manual_source(script, output_for(Preset::P720));
    let e = s.poll().unwrap_err();
    assert!(
        matches!(e, CaptureError::Scale(ScaleError::EmptySource(_))),
        "{e}"
    );
    assert!(is_transient(&e));
    clock.advance(Duration::from_millis(100));
    assert!(s.poll().unwrap_err().to_string().contains("zero"));
    clock.advance(Duration::from_millis(100));
    assert!(s.poll().unwrap().is_some());
}

#[test]
fn odd_scripts_do_not_panic() {
    // Empty script, fps 0, huge fps, zero-length and endless segments.
    let (mut s, clock) = manual_source(vec![], output_for(Preset::Native));
    assert!(s.poll().unwrap().is_some());
    assert!(s.poll().unwrap().is_none());
    clock.advance(Duration::from_secs(1_000_000));
    assert!(s.poll().unwrap().is_none());

    let script = vec![
        Segment::moving(Duration::ZERO, r(640, 368), 0),
        Segment::moving(Duration::MAX, r(640, 368), u32::MAX),
        Segment::moving(Duration::MAX, r(640, 368), 1),
        Segment::moving(Duration::ZERO, r(640, 368), 1),
    ];
    let (mut s, clock) = manual_source(script, output_for(Preset::Native));
    for _ in 0..50 {
        let _ = s.poll();
        clock.advance(Duration::from_millis(7));
    }
    clock.advance(Duration::from_secs(10_000_000));
    let _ = s.poll();
}

#[test]
fn every_capture_error_is_classified() {
    let transient = [
        CaptureError::BadFrame("x"),
        CaptureError::Timeout,
        CaptureError::Scale(ScaleError::EmptySource(r(0, 0))),
        CaptureError::Frame(match YuvFrame::black(r(0, 0)) {
            Err(e) => e,
            Ok(_) => panic!("a zero-size frame is an error"),
        }),
    ];
    for e in &transient {
        assert!(is_transient(e), "{e}");
    }
    for e in [
        CaptureError::Unsupported,
        CaptureError::Cancelled,
        CaptureError::Portal("p".into()),
        CaptureError::PipeWire("w".into()),
        CaptureError::Closed,
    ] {
        assert!(!is_transient(&e), "{e}");
    }
}

#[test]
fn a_source_with_only_bad_buffers_keeps_the_pacer_repeating_the_last_frame() {
    let script = vec![
        Segment::still(Duration::from_millis(100), r(640, 368)),
        Segment {
            duration: Duration::ZERO,
            source: r(640, 368),
            motion: Motion::EmptyBuffers { fps: 60 },
        },
    ];
    let mut rig = Rig::new(
        Preset::Native,
        FrameRate::Fps30,
        script,
        Box::new(Fakes::default()),
    );
    let mut events = Vec::new();
    let end = rig.clock.now() + Duration::from_secs(3);
    while rig.video.next_tick_at() < end {
        events.extend(rig.step());
    }
    assert_eq!(frames(&events).len(), 90, "a frame at every tick");
    assert!(rig.video.stats().skipped_buffers > 50);
    assert_eq!(count_configs(&events), 1);
}

// ---------------------------------------------------------------------------
// HostVideoThread
// ---------------------------------------------------------------------------

fn thread_on(
    clock: SharedClock,
    fakes: Fakes,
    preset: Preset,
    rate: FrameRate,
    script: Vec<Segment>,
) -> HostVideoThread {
    let epoch = clock.epoch_now();
    let video = HostVideo::new(&config(preset, rate), epoch, Box::new(fakes), clock.now());
    let source = SyntheticSource::new(Arc::clone(&clock), epoch, script, output_for(preset));
    HostVideoThread::spawn(video, Box::new(source), clock).unwrap()
}

#[test]
fn a_consumer_that_never_reads_cannot_hang_stop() {
    for rate in [FrameRate::Fps30, FrameRate::Fps60] {
        let script = vec![Segment::moving(Duration::ZERO, r(640, 368), 60)];
        let thread = thread_on(
            Arc::new(SystemClock),
            Fakes::default(),
            Preset::Native,
            rate,
            script,
        );
        // The 8-slot queue fills in well under a second; the thread blocks
        // sending. Flood it with commands meanwhile.
        std::thread::sleep(Duration::from_millis(500));
        for _ in 0..1000 {
            thread.send(VideoCommand::RequestKeyframe);
        }
        thread.send(VideoCommand::SetProfile(Preset::Native, FrameRate::Fps30));
        let started = Instant::now();
        let stats = thread.stop().expect("stops while the queue is full");
        assert!(
            started.elapsed() < Duration::from_millis(1900),
            "{:?}",
            started.elapsed()
        );
        assert!(stats.frames >= 8);
    }
}

#[test]
fn a_consumer_that_never_reads_cannot_hang_drop() {
    let script = vec![Segment::moving(Duration::ZERO, r(640, 368), 60)];
    let thread = thread_on(
        Arc::new(SystemClock),
        Fakes::default(),
        Preset::Native,
        FrameRate::Fps60,
        script,
    );
    std::thread::sleep(Duration::from_millis(400));
    let started = Instant::now();
    drop(thread);
    assert!(
        started.elapsed() < Duration::from_millis(1900),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_stuck_encoder_gives_did_not_stop_within_the_limit() {
    let fakes = Fakes {
        slow_from: Some((3, Duration::from_secs(4))),
        ..Default::default()
    };
    let script = vec![Segment::moving(Duration::ZERO, r(640, 368), 30)];
    let thread = thread_on(
        Arc::new(SystemClock),
        fakes,
        Preset::Native,
        FrameRate::Fps30,
        script,
    );
    // Frames 1 and 2 pass; the third encode sleeps 4 s.
    std::thread::sleep(Duration::from_millis(400));
    let started = Instant::now();
    let result = thread.stop();
    let took = started.elapsed();
    assert!(
        matches!(result, Err(ThreadError::DidNotStop(_))),
        "{result:?}"
    );
    assert!(
        took >= Duration::from_millis(1900) && took < Duration::from_millis(2600),
        "{took:?}"
    );
    // Let the detached thread end before the process does.
    std::thread::sleep(Duration::from_secs(3));
}

#[test]
fn a_panicking_encoder_is_reported_by_stop() {
    let fakes = Fakes {
        panic_at: Some(2),
        ..Default::default()
    };
    let script = vec![Segment::moving(Duration::ZERO, r(640, 368), 30)];
    let thread = thread_on(
        Arc::new(SystemClock),
        fakes,
        Preset::Native,
        FrameRate::Fps30,
        script,
    );
    let give_up = Instant::now() + WAIT;
    while !thread.is_finished() {
        assert!(Instant::now() < give_up);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(thread.stop(), Err(ThreadError::Panicked)));
}

#[test]
fn commands_are_applied_in_order_and_the_last_profile_wins() {
    let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 60)];
    let thread = thread_on(
        Arc::new(SystemClock),
        Fakes::default(),
        Preset::P1080,
        FrameRate::Fps60,
        script,
    );
    let tx = thread.commands();
    // From another thread, as the session will.
    let sender = std::thread::spawn(move || {
        for (p, f) in [
            (Preset::P720, FrameRate::Fps30),
            (Preset::P1080, FrameRate::Fps60),
            (Preset::P720, FrameRate::Fps60),
            (Preset::P1080, FrameRate::Fps30),
            (Preset::P720, FrameRate::Fps30),
        ] {
            tx.send(VideoCommand::SetProfile(p, f)).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        }
    });
    let mut last_config = None;
    let mut ts = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut settled_at = None;
    while Instant::now() < deadline {
        match thread.events().recv_timeout(Duration::from_millis(100)) {
            Ok(VideoEvent::Config(c)) => {
                last_config = Some(c);
                settled_at = None;
            }
            Ok(VideoEvent::Frame(f)) => {
                ts.push(f.timestamp_us);
                if sender.is_finished() && settled_at.is_none() {
                    settled_at = Some(Instant::now());
                }
                if settled_at.is_some_and(|t| t.elapsed() > Duration::from_millis(600)) {
                    break;
                }
            }
            Ok(_) | Err(_) => {}
        }
    }
    sender.join().unwrap();
    let c = last_config.expect("a config");
    assert_eq!(
        (c.preset, c.frame_rate, c.width, c.height),
        (Preset::P720, FrameRate::Fps30, 1280, 720)
    );
    assert!(ts.windows(2).all(|w| w[1] > w[0]), "timestamps go back");
    thread.stop().unwrap();
}

#[test]
fn a_command_sent_while_the_thread_sleeps_is_applied_once_at_the_next_wake() {
    let clock = ManualClock::new();
    let shared: SharedClock = Arc::new(clock.clone());
    let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
    let thread = thread_on(
        shared,
        Fakes::default(),
        Preset::P1080,
        FrameRate::Fps30,
        script,
    );
    let period = Duration::from_nanos(33_333_334);
    let recv = |thread: &HostVideoThread| thread.events().recv_timeout(WAIT).expect("an event");
    // First tick needs no time to pass (the pipeline starts at `now`).
    let mut configs = 0;
    let mut tick_ts = Vec::new();
    let take_frame = |thread: &HostVideoThread, configs: &mut usize| loop {
        match recv(thread) {
            VideoEvent::Config(_) => *configs += 1,
            VideoEvent::Frame(f) => return f,
            _ => {}
        }
    };
    tick_ts.push(take_frame(&thread, &mut configs).timestamp_us);
    std::thread::sleep(Duration::from_millis(200)); // the thread is asleep now
    thread.send(VideoCommand::SetProfile(Preset::P720, FrameRate::Fps30));
    thread.send(VideoCommand::SetProfile(Preset::P720, FrameRate::Fps30));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        thread.events().try_recv().is_err(),
        "nothing happens while the clock stands still"
    );
    for _ in 0..6 {
        clock.advance(period);
        tick_ts.push(take_frame(&thread, &mut configs).timestamp_us);
    }
    assert_eq!(configs, 2, "the first stream and one rebuild, not two");
    assert!(tick_ts.windows(2).all(|w| w[1] > w[0]), "{tick_ts:?}");
    // End it: a manual clock needs time to move for the stop to be seen.
    thread.send(VideoCommand::Stop);
    let give_up = Instant::now() + WAIT;
    while !thread.is_finished() {
        assert!(Instant::now() < give_up);
        clock.advance(Duration::from_millis(1));
        while thread.events().try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(2));
    }
    thread.stop().unwrap();
}

#[test]
fn a_dead_capture_stops_the_thread_and_later_commands_are_harmless() {
    struct Dies(u32);
    impl VideoSource for Dies {
        fn poll(&mut self) -> Result<Option<v6cast_media::capture::CapturedFrame>, CaptureError> {
            self.0 += 1;
            if self.0 > 3 {
                Err(CaptureError::PipeWire("gone".into()))
            } else {
                Err(CaptureError::BadFrame("x"))
            }
        }
        fn set_output(&mut self, _o: OutputSize) {}
    }
    let clock: SharedClock = Arc::new(SystemClock);
    let video = HostVideo::new(
        &config(Preset::P720, FrameRate::Fps60),
        clock.epoch_now(),
        Box::new(Fakes::default()),
        clock.now(),
    );
    let thread = HostVideoThread::spawn(video, Box::new(Dies(0)), clock).unwrap();
    let give_up = Instant::now() + WAIT;
    while !thread.is_finished() {
        assert!(Instant::now() < give_up);
        std::thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..100 {
        thread.send(VideoCommand::RequestKeyframe);
    }
    assert!(matches!(
        thread.stop(),
        Err(ThreadError::Capture(CaptureError::PipeWire(_)))
    ));
}

#[test]
fn the_source_is_told_the_new_size_only_for_a_preset_change() {
    struct Spy(Arc<Mutex<Vec<OutputSize>>>, AtomicBool);
    impl VideoSource for Spy {
        fn poll(&mut self) -> Result<Option<v6cast_media::capture::CapturedFrame>, CaptureError> {
            Ok(None)
        }
        fn set_output(&mut self, o: OutputSize) {
            self.0.lock().unwrap().push(o);
            self.1.store(true, Ordering::SeqCst);
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut spy = Spy(Arc::clone(&seen), AtomicBool::new(false));
    let clock = ManualClock::new();
    let mut video = HostVideo::new(
        &config(Preset::P1080, FrameRate::Fps60),
        MediaEpoch::now(),
        Box::new(Fakes::default()),
        clock.now(),
    );
    video.set_profile(Preset::P1080, FrameRate::Fps30, &mut spy, clock.now());
    assert!(
        seen.lock().unwrap().is_empty(),
        "rate only: source untouched"
    );
    video.set_profile(Preset::P720, FrameRate::Fps30, &mut spy, clock.now());
    video.set_profile(Preset::P720, FrameRate::Fps30, &mut spy, clock.now());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(video.profile(), (Preset::P720, FrameRate::Fps30));
}

// ---------------------------------------------------------------------------
// More: failed opens are retried after another size, and threads are joined
// ---------------------------------------------------------------------------

/// Fails the first `fail_first` opens of 640x368, then opens everything.
struct Flaky {
    fail_first: usize,
    seen: usize,
    inner: Fakes,
}

impl EncoderFactory for Flaky {
    fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        if config.resolution == r(640, 368) {
            self.seen += 1;
            if self.seen <= self.fail_first {
                return Err(CodecError::Unavailable("busy"));
            }
        }
        self.inner.open(config)
    }
}

#[test]
fn a_size_that_failed_to_open_is_tried_again_when_it_comes_back() {
    let script = vec![
        Segment::moving(Duration::from_millis(300), r(640, 368), 30),
        Segment::moving(Duration::from_millis(300), r(1280, 720), 30),
        Segment::moving(Duration::ZERO, r(640, 368), 30),
    ];
    let flaky = Flaky {
        fail_first: 1,
        seen: 0,
        inner: Fakes::default(),
    };
    let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, Box::new(flaky));
    let mut events = Vec::new();
    let end = rig.clock.now() + Duration::from_millis(1200);
    while rig.video.next_tick_at() < end {
        events.extend(rig.step());
    }
    let sizes: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            VideoEvent::Config(c) => Some((c.width, c.height)),
            _ => None,
        })
        .collect();
    assert_eq!(sizes, vec![(1280, 720), (640, 368)], "{sizes:?}");
}

/// A source that tells when the pipeline thread has dropped it.
#[allow(dead_code)]
struct Marked(Arc<()>);

impl VideoSource for Marked {
    fn poll(&mut self) -> Result<Option<v6cast_media::capture::CapturedFrame>, CaptureError> {
        Ok(None)
    }
    fn set_output(&mut self, _o: OutputSize) {}
}

#[test]
fn stop_and_drop_join_the_thread_before_returning() {
    for by_drop in [false, true] {
        let marker = Arc::new(());
        let clock: SharedClock = Arc::new(SystemClock);
        let video = HostVideo::new(
            &config(Preset::P720, FrameRate::Fps60),
            clock.epoch_now(),
            Box::new(Fakes::default()),
            clock.now(),
        );
        let thread =
            HostVideoThread::spawn(video, Box::new(Marked(Arc::clone(&marker))), clock).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(Arc::strong_count(&marker), 2, "the thread holds the source");
        if by_drop {
            drop(thread);
        } else {
            thread.stop().unwrap();
        }
        assert_eq!(
            Arc::strong_count(&marker),
            1,
            "the source is gone when it returns (by_drop = {by_drop})"
        );
    }
}
