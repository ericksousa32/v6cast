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
//!   the link with keyframes;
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
    /// A spacing longer than the interval is shortened to it.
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
        self.last_keyframe = Some(now);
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
