//! When the host's encoder must produce a keyframe (IDR).
//!
//! The encoders' own period counts frames, which no longer measures time
//! once the capture is irregular. [`KeyframeScheduler`] decides by the clock
//! instead (decision D8 of the Etapa 3 plan):
//!
//! * a periodic IDR every `interval` (2 s by default) after the last IDR;
//! * requests (a viewer's `KeyframeRequest`, the fan-out's
//!   `keyframe_wanted`) are merged, and served no sooner than `spacing`
//!   (500 ms) after the last IDR, so many viewers losing packets cannot fill
//!   the link with keyframes. A request that arrives just after an IDR is
//!   served again once the spacing has passed: without the viewer's last
//!   frame id the scheduler cannot tell whether it was sent before that IDR
//!   ([`crate::keyframe_cover`] drops such covered requests before they get
//!   here);
//! * every IDR restarts the period, also one the scheduler did not ask for
//!   (a new encoder, openh264's scene-cut IDR);
//! * once the encoder has been asked, the IDR is pending until a frame comes
//!   out as a keyframe. The scheduler does not ask again meanwhile: the
//!   encoders keep a request through failed encodes, and VA-API serves a
//!   request that comes right after an IDR one frame later, so asking again
//!   would only add a second IDR. If no IDR has come out after a whole
//!   interval, the request is taken as lost and made again.
//!
//! The encoder's own frame-counted period stays as a backstop only, at
//! [`KeyframeScheduler::encoder_backstop`] (twice the interval), so the two
//! do not compete.
//!
//! Use, per encoded frame: call [`KeyframeScheduler::should_request`] with the
//! tick time before encoding and, when it returns true, the encoder's
//! `request_keyframe`; after the encoder returns a frame, report it with
//! [`KeyframeScheduler::on_encoded`].

use std::time::{Duration, Instant};

use crate::config::HostConfig;

/// Counters since the scheduler started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyframeStats {
    /// Requests received.
    pub requests: u64,
    /// Requests merged into one that was already waiting or pending.
    pub merged: u64,
    /// Times the encoder was asked for an IDR.
    pub asked: u64,
    /// Asks repeated because no IDR came out within an interval.
    pub re_asked: u64,
    /// IDRs that came out.
    pub keyframes: u64,
    /// Of those, IDRs that came out without being asked for.
    pub unrequested: u64,
}

/// Clock-based keyframe decisions. See the module docs.
#[derive(Debug, Clone)]
pub struct KeyframeScheduler {
    interval: Duration,
    spacing: Duration,
    last_keyframe: Option<Instant>,
    /// A request is waiting to be served.
    requested: bool,
    /// The encoder was asked at this time and no IDR has come out since.
    asked_at: Option<Instant>,
    stats: KeyframeStats,
}

impl KeyframeScheduler {
    /// A scheduler with these settings, taken as they are: they are expected
    /// to be valid, as [`HostConfig::validate`] checks them (non-zero, an
    /// interval of at most 10 s and not below the spacing).
    /// [`KeyframeScheduler::from_config`] is the validated path. The one
    /// thing corrected here is a spacing longer than the interval, which is
    /// shortened to it.
    pub fn new(interval: Duration, spacing: Duration) -> Self {
        Self {
            interval,
            spacing: spacing.min(interval),
            last_keyframe: None,
            requested: false,
            asked_at: None,
            stats: KeyframeStats::default(),
        }
    }

    pub fn from_config(config: &HostConfig) -> Self {
        Self::new(config.keyframe_interval, config.keyframe_spacing)
    }

    /// A viewer or the fan-out wants a keyframe.
    pub fn request(&mut self) {
        self.stats.requests += 1;
        if self.requested || self.asked_at.is_some() {
            self.stats.merged += 1;
        }
        self.requested = true;
    }

    /// Whether to ask the encoder for an IDR before encoding the frame of
    /// `now`. True at most once per IDR, see the module docs.
    pub fn should_request(&mut self, now: Instant) -> bool {
        if let Some(asked) = self.asked_at {
            if now.saturating_duration_since(asked) < self.interval {
                return false;
            }
            self.stats.re_asked += 1;
        } else {
            let since = self
                .last_keyframe
                .map(|last| now.saturating_duration_since(last));
            let periodic = since.is_none_or(|s| s >= self.interval);
            let requested = self.requested && since.is_none_or(|s| s >= self.spacing);
            if !(periodic || requested) {
                return false;
            }
        }
        self.asked_at = Some(now);
        self.stats.asked += 1;
        true
    }

    /// The encoder returned a frame for the tick of `now`.
    pub fn on_encoded(&mut self, keyframe: bool, now: Instant) {
        if !keyframe {
            return;
        }
        self.stats.keyframes += 1;
        if self.asked_at.is_none() {
            self.stats.unrequested += 1;
        }
        // An output reported with an older time (out of order) must not move
        // the period back and bring the next periodic IDR forward.
        self.last_keyframe = Some(self.last_keyframe.map_or(now, |last| last.max(now)));
        self.asked_at = None;
        self.requested = false;
    }

    /// An IDR was asked for and has not come out yet.
    pub fn is_pending(&self) -> bool {
        self.asked_at.is_some()
    }

    /// Period to give the encoder's own frame-counted keyframe interval, so
    /// it only fires if the scheduler stops asking.
    pub fn encoder_backstop(&self) -> Duration {
        self.interval.saturating_mul(2)
    }

    pub fn stats(&self) -> KeyframeStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: u64 = 60;

    /// Stand-in for an encoder: like the real ones it keeps a keyframe
    /// request until it outputs an IDR, and starts with one.
    struct FakeEncoder {
        wants_idr: bool,
        last_was_idr: bool,
        /// VA-API: a request right after an IDR waits one frame.
        separate_idrs: bool,
        /// The IDR comes out one frame after it is due.
        late: bool,
        failing: Vec<u64>,
        /// Requests made before this frame are lost.
        deaf_until: u64,
        scene_cuts: Vec<u64>,
    }

    impl FakeEncoder {
        fn new() -> Self {
            Self {
                wants_idr: true,
                last_was_idr: false,
                separate_idrs: false,
                late: false,
                failing: Vec::new(),
                deaf_until: 0,
                scene_cuts: Vec::new(),
            }
        }

        fn request_keyframe(&mut self, frame: u64) {
            if frame >= self.deaf_until {
                self.wants_idr = true;
            }
        }

        /// `Some(keyframe)` for an output, `None` for a failed encode.
        fn encode(&mut self, frame: u64, asked_now: bool) -> Option<bool> {
            if self.failing.contains(&frame) {
                return None;
            }
            let held_back =
                (self.separate_idrs && self.last_was_idr) || (self.late && asked_now && frame > 0);
            let keyframe = (self.wants_idr && !held_back) || self.scene_cuts.contains(&frame);
            if keyframe {
                self.wants_idr = false;
            }
            self.last_was_idr = keyframe;
            Some(keyframe)
        }
    }

    fn at(epoch: Instant, frame: u64) -> Instant {
        epoch + Duration::from_nanos(frame * 1_000_000_000 / FPS)
    }

    /// Runs `frames` frames at 60 fps; `requests` lists the frames before
    /// which a keyframe request arrives (twice if listed twice). Returns the
    /// frames that came out as IDRs.
    fn run(
        s: &mut KeyframeScheduler,
        enc: &mut FakeEncoder,
        frames: u64,
        requests: &[u64],
    ) -> Vec<u64> {
        let epoch = Instant::now();
        let mut idrs = Vec::new();
        for n in 0..frames {
            for _ in requests.iter().filter(|r| **r == n) {
                s.request();
            }
            let now = at(epoch, n);
            let ask = s.should_request(now);
            if ask {
                enc.request_keyframe(n);
            }
            if let Some(keyframe) = enc.encode(n, ask) {
                s.on_encoded(keyframe, now);
                if keyframe {
                    idrs.push(n);
                }
            }
        }
        idrs
    }

    fn default_scheduler() -> KeyframeScheduler {
        KeyframeScheduler::new(Duration::from_secs(2), Duration::from_millis(500))
    }

    #[test]
    fn an_idr_every_two_seconds_without_requests() {
        let mut s = default_scheduler();
        let idrs = run(&mut s, &mut FakeEncoder::new(), 5 * FPS, &[]);
        assert_eq!(idrs, vec![0, 120, 240], "0, 2 and 4 s");
        let stats = s.stats();
        assert_eq!((stats.asked, stats.keyframes, stats.unrequested), (3, 3, 0));
        assert!(!s.is_pending());
    }

    #[test]
    fn a_request_restarts_the_period() {
        let mut s = default_scheduler();
        // At 3.0 s: served at once, and the next periodic IDR is at 5.0 s.
        let idrs = run(&mut s, &mut FakeEncoder::new(), 6 * FPS, &[180]);
        assert_eq!(idrs, vec![0, 120, 180, 300]);
    }

    #[test]
    fn requests_in_a_row_give_one_idr() {
        let mut s = default_scheduler();
        // Three requests while the spacing after the IDR at 120 holds them:
        // one IDR, at 150.
        let idrs = run(&mut s, &mut FakeEncoder::new(), 4 * FPS, &[130, 131, 131]);
        assert_eq!(idrs, vec![0, 120, 150]);
        assert_eq!(s.stats().requests, 3);
        assert_eq!(s.stats().merged, 2);
    }

    #[test]
    fn a_request_after_an_idr_is_served_again_after_the_spacing() {
        // Without the viewer's frame id the scheduler cannot tell whether a
        // request that arrives just after an IDR was sent before it, so it
        // serves it again, rate-limited by the spacing.
        let mut s = default_scheduler();
        let idrs = run(&mut s, &mut FakeEncoder::new(), 4 * FPS, &[180, 181]);
        assert_eq!(idrs, vec![0, 120, 180, 210]);
    }

    #[test]
    fn requests_wait_for_the_spacing_after_an_idr() {
        let mut s = default_scheduler();
        // 100 ms after the IDR at 2 s: served 500 ms after it, at 2.5 s, and
        // the period restarts there.
        let idrs = run(&mut s, &mut FakeEncoder::new(), 5 * FPS, &[126, 140]);
        assert_eq!(idrs, vec![0, 120, 150, 270]);
        assert_eq!(s.stats().keyframes, 4);
    }

    #[test]
    fn an_idr_held_back_by_the_encoder_is_not_asked_for_twice() {
        // VA-API holds back a request that comes right after an IDR; with a
        // spacing below one frame the scheduler can ask on the very next frame.
        let mut s = KeyframeScheduler::new(Duration::from_secs(2), Duration::from_nanos(1));
        let mut enc = FakeEncoder::new();
        enc.separate_idrs = true;
        let idrs = run(&mut s, &mut enc, 10, &[1]);
        assert_eq!(idrs, vec![0, 2], "served one frame later");
        assert_eq!(s.stats().asked, 2, "frame 0 and frame 1, not again at 2");
        // Any encoder that brings the IDR out a frame late: one ask per IDR.
        let mut s = default_scheduler();
        let mut enc = FakeEncoder::new();
        enc.late = true;
        let idrs = run(&mut s, &mut enc, 5 * FPS, &[]);
        assert_eq!(idrs, vec![0, 121, 242]);
        assert_eq!(s.stats().asked, 3);
    }

    #[test]
    fn failed_encodes_keep_the_idr_pending_without_asking_again() {
        let mut s = default_scheduler();
        let mut enc = FakeEncoder::new();
        enc.failing = vec![120, 121, 122, 123];
        let idrs = run(&mut s, &mut enc, 5 * FPS, &[]);
        assert_eq!(idrs, vec![0, 124, 244]);
        assert_eq!((s.stats().asked, s.stats().re_asked), (3, 0));
    }

    #[test]
    fn a_lost_request_is_made_again_after_an_interval() {
        let mut s = default_scheduler();
        let mut enc = FakeEncoder::new();
        enc.deaf_until = 200; // the ask at 120 is lost
        let idrs = run(&mut s, &mut enc, 5 * FPS, &[]);
        assert_eq!(idrs, vec![0, 240], "asked again at 4 s");
        assert_eq!(s.stats().re_asked, 1);
        assert!(!s.is_pending());
    }

    #[test]
    fn an_unrequested_idr_restarts_the_period() {
        let mut s = default_scheduler();
        let mut enc = FakeEncoder::new();
        enc.scene_cuts = vec![60];
        let idrs = run(&mut s, &mut enc, 4 * FPS, &[]);
        assert_eq!(idrs, vec![0, 60, 180]);
        assert_eq!(s.stats().unrequested, 1);
    }

    #[test]
    fn pending_lasts_until_a_keyframe_comes_out() {
        let mut s = default_scheduler();
        let t = Instant::now();
        assert!(s.should_request(t), "the first frame is an IDR");
        assert!(s.is_pending());
        assert!(!s.should_request(t + Duration::from_millis(16)));
        s.on_encoded(false, t + Duration::from_millis(16));
        assert!(s.is_pending(), "a P frame does not end it");
        s.on_encoded(true, t + Duration::from_millis(33));
        assert!(!s.is_pending());
        s.request();
        assert!(!s.should_request(t + Duration::from_millis(100)), "spacing");
        assert!(s.should_request(t + Duration::from_millis(533)));
    }

    #[test]
    fn an_older_keyframe_report_does_not_move_the_period_back() {
        let mut s = default_scheduler();
        let t = Instant::now();
        assert!(s.should_request(t));
        s.on_encoded(true, t + Duration::from_secs(2));
        // A report with an older time, then a time 1.9 s after the newer one:
        // the period still counts from the newer keyframe.
        s.on_encoded(true, t);
        assert!(!s.should_request(t + Duration::from_millis(3900)));
        assert!(s.should_request(t + Duration::from_secs(4)));
    }

    #[test]
    fn settings_come_from_the_config() {
        let token = v6cast_net::GroupToken::new([1u8; 16]).unwrap();
        let mut config = HostConfig::new(0, token, "host");
        config.keyframe_interval = Duration::from_secs(3);
        let s = KeyframeScheduler::from_config(&config);
        assert_eq!(
            (s.interval, s.spacing),
            (Duration::from_secs(3), Duration::from_millis(500))
        );
        assert_eq!(s.encoder_backstop(), Duration::from_secs(6));
        // A spacing longer than the interval is cut to it.
        let s = KeyframeScheduler::new(Duration::from_secs(1), Duration::from_secs(5));
        assert_eq!(s.spacing, Duration::from_secs(1));
    }
}
