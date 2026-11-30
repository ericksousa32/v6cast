//! Which viewer keyframe requests an IDR already sent will answer.
//!
//! A viewer that loses a frame sends a `KeyframeRequest` with the id of the
//! last frame it reassembled completely. If the host sent an IDR newer than
//! that id less than about one round trip ago, the request crossed that IDR
//! on the way: the IDR is still in flight to the viewer and answers it.
//! Passing such a request on would make the [`KeyframeScheduler`] send a
//! second IDR once the spacing has passed (it cannot tell the request was
//! sent before the IDR), which is the storm D8 is there to prevent.
//!
//! An IDR covers a request when all of these hold:
//!
//! * its frame id is newer than the request's `last_complete_frame_id`
//!   (frame ids wrap, so "newer" is less than half the id space ahead); a
//!   request without an id is covered by any IDR;
//! * it was sent after the viewer joined, so the fan-out did send it to that
//!   viewer (before, the viewer was not subscribed);
//! * it was sent at most `window` before the request arrived. Later than
//!   that, the viewer should have it by now: the IDR was lost, and the
//!   request is served.
//!
//! A covered request that turns out wrong (the IDR was lost after all) costs
//! one more request from the viewer, which then falls outside the window.
//!
//! "Arrived" is when the host's task for the viewer reads the request off its
//! control stream: QUIC does not tell when the packet came in, so the window
//! also has to cover the time the task waits for a CPU, which on a busy host
//! is more than the round trip of a local network. Hence the floor,
//! [`MIN_COVER_WINDOW`] by default: on one loaded CPU a request sent at once
//! on receiving an IDR was read more than 50 ms after the IDR went out (and
//! made a second IDR); 100 ms covers that. A host can set its own floor
//! (`SessionSettings::min_cover_window`). Too short a window costs an IDR
//! (within the D8 spacing, never two in a row); too long only makes a viewer
//! whose IDR was lost ask once more.
//!
//! [`KeyframeScheduler`]: crate::KeyframeScheduler

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use v6cast_protocol::KeyframeRequest;

/// Default shortest window: covers scheduling delays on a fast path, also
/// on a loaded host (see the module docs).
pub const MIN_COVER_WINDOW: Duration = Duration::from_millis(100);
/// Longest window, the default keyframe spacing: beyond it a request is
/// served anyway, so a lost IDR never leaves a viewer waiting long.
pub const MAX_COVER_WINDOW: Duration = Duration::from_millis(500);
/// IDRs remembered. At most one IDR per spacing goes out, so a few seconds
/// of history is far more than any window needs.
const KEPT_KEYFRAMES: usize = 8;

/// How long after sending an IDR a request from a viewer with this round
/// trip time can still have been sent before the viewer received it: twice
/// the RTT (the IDR takes longer than a small packet), clamped to
/// [`MIN_COVER_WINDOW`]..=[`MAX_COVER_WINDOW`].
pub fn cover_window(rtt: Duration) -> Duration {
    cover_window_with(rtt, MIN_COVER_WINDOW)
}

/// [`cover_window`] with another floor, itself capped at
/// [`MAX_COVER_WINDOW`].
pub fn cover_window_with(rtt: Duration, min: Duration) -> Duration {
    rtt.saturating_mul(2)
        .clamp(min.min(MAX_COVER_WINDOW), MAX_COVER_WINDOW)
}

/// `a` comes after `b` on the wrapping frame-id line.
fn is_newer(a: u32, b: u32) -> bool {
    let ahead = a.wrapping_sub(b);
    ahead != 0 && ahead < 1 << 31
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SentKeyframe {
    frame_id: u32,
    at: Instant,
}

/// Recent IDRs the host sent. See the module docs.
#[derive(Debug, Clone, Default)]
pub struct KeyframeCover {
    sent: VecDeque<SentKeyframe>,
}

impl KeyframeCover {
    pub fn new() -> Self {
        Self::default()
    }

    /// An IDR with this frame id went out at `at`.
    pub fn on_keyframe_sent(&mut self, frame_id: u32, at: Instant) {
        if self.sent.len() == KEPT_KEYFRAMES {
            self.sent.pop_front();
        }
        self.sent.push_back(SentKeyframe { frame_id, at });
    }

    /// Whether an IDR already sent answers `request`, which arrived at `now`
    /// from a viewer that joined at `joined_at`.
    pub fn covers(
        &self,
        request: &KeyframeRequest,
        joined_at: Instant,
        window: Duration,
        now: Instant,
    ) -> bool {
        self.sent.iter().any(|k| {
            k.at >= joined_at
                && now.saturating_duration_since(k.at) <= window
                && request
                    .last_complete_frame_id
                    .is_none_or(|last| is_newer(k.frame_id, last))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn after(id: u32) -> KeyframeRequest {
        KeyframeRequest {
            last_complete_frame_id: Some(id),
        }
    }

    const NONE: KeyframeRequest = KeyframeRequest {
        last_complete_frame_id: None,
    };

    #[test]
    fn a_request_that_crossed_a_newer_idr_is_covered() {
        let t0 = Instant::now();
        let mut cover = KeyframeCover::new();
        cover.on_keyframe_sent(100, t0 + ms(1000));
        let w = ms(100);
        // Lost frame 98, asked with 97 complete; IDR 100 went out 20 ms
        // before the request arrived.
        assert!(cover.covers(&after(97), t0, w, t0 + ms(1020)));
        assert!(cover.covers(&NONE, t0, w, t0 + ms(1020)));
        // The viewer already had IDR 100 (or a later frame): a new loss.
        assert!(!cover.covers(&after(100), t0, w, t0 + ms(1020)));
        assert!(!cover.covers(&after(101), t0, w, t0 + ms(1020)));
    }

    #[test]
    fn an_old_idr_covers_nothing_it_was_lost() {
        let t0 = Instant::now();
        let mut cover = KeyframeCover::new();
        cover.on_keyframe_sent(100, t0);
        let w = ms(100);
        assert!(cover.covers(&after(97), t0, w, t0 + ms(100)));
        assert!(!cover.covers(&after(97), t0, w, t0 + ms(101)));
        // A request arriving "before" the IDR (clock order) is still inside.
        assert!(cover.covers(&after(97), t0, w, t0));
    }

    #[test]
    fn an_idr_sent_before_the_viewer_joined_was_not_sent_to_it() {
        let t0 = Instant::now();
        let mut cover = KeyframeCover::new();
        cover.on_keyframe_sent(100, t0 + ms(10));
        let w = ms(500);
        assert!(!cover.covers(&NONE, t0 + ms(11), w, t0 + ms(20)));
        assert!(cover.covers(&NONE, t0 + ms(10), w, t0 + ms(20)));
    }

    #[test]
    fn frame_ids_wrap() {
        let t0 = Instant::now();
        let mut cover = KeyframeCover::new();
        cover.on_keyframe_sent(2, t0);
        let w = ms(100);
        assert!(cover.covers(&after(u32::MAX - 3), t0, w, t0));
        assert!(!cover.covers(&after(2), t0, w, t0));
        assert!(!cover.covers(&after(3), t0, w, t0));
        // Half the id space away is not "newer" either way.
        assert!(!is_newer(0, 1 << 31));
        assert!(!is_newer(1 << 31, 0));
        assert!(is_newer(0, (1 << 31) + 1));
    }

    #[test]
    fn any_recent_idr_can_cover_and_old_ones_are_forgotten() {
        let t0 = Instant::now();
        let mut cover = KeyframeCover::new();
        cover.on_keyframe_sent(10, t0);
        cover.on_keyframe_sent(40, t0 + ms(500));
        let w = ms(100);
        // Only IDR 40 is in the window; it is newer than 20.
        assert!(cover.covers(&after(20), t0, w, t0 + ms(550)));
        assert!(!cover.covers(&after(45), t0, w, t0 + ms(550)));
        for i in 0..KEPT_KEYFRAMES as u32 {
            cover.on_keyframe_sent(100 + i, t0 + ms(600));
        }
        assert_eq!(cover.sent.len(), KEPT_KEYFRAMES);
        assert!(cover.sent.iter().all(|k| k.frame_id >= 100));
    }

    #[test]
    fn the_window_follows_the_rtt_within_limits() {
        assert_eq!(cover_window(Duration::ZERO), MIN_COVER_WINDOW);
        assert_eq!(cover_window(ms(40)), MIN_COVER_WINDOW);
        assert_eq!(cover_window(ms(60)), ms(120));
        assert_eq!(cover_window(ms(400)), MAX_COVER_WINDOW);
        assert_eq!(cover_window(Duration::MAX), MAX_COVER_WINDOW);
    }

    #[test]
    fn the_floor_can_be_set_and_is_capped_at_the_longest_window() {
        assert_eq!(cover_window_with(Duration::ZERO, ms(300)), ms(300));
        assert_eq!(cover_window_with(ms(200), ms(300)), ms(400));
        assert_eq!(cover_window_with(ms(10), Duration::ZERO), ms(20));
        assert_eq!(
            cover_window_with(Duration::ZERO, Duration::ZERO),
            Duration::ZERO
        );
        assert_eq!(
            cover_window_with(Duration::ZERO, Duration::from_secs(9)),
            MAX_COVER_WINDOW
        );
        assert_eq!(cover_window_with(Duration::MAX, ms(1)), MAX_COVER_WINDOW);
    }
}
