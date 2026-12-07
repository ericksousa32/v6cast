//! Which received frames a viewer may decode, and when it asks for an IDR.
//!
//! H.264 P-frames refer to the frames before them, so after a lost frame the
//! decoder must not get anything but an IDR: it would draw garbage, or fail,
//! until the next one. The [`FrameGate`] watches the frame ids the
//! reassembler delivers (consecutive on the wire, wrapping) and:
//!
//! * passes a frame that follows the last one passed, and any IDR;
//! * on a gap (a frame id skipped, or a frame the viewer could not decode or
//!   queue, see [`FrameGate::mark_lost`]) drops every frame until an IDR, and
//!   asks for one at once with a `KeyframeRequest` carrying the last frame it
//!   received complete;
//! * while it waits, asks again every [`retry_interval`] (three round trips,
//!   250 ms to 1 s). The host drops a request that an IDR it sent less than
//!   about two round trips ago answers (`keyframe_cover`), so a retry has to
//!   come later than that to be served when that IDR was lost.
//!
//! A gate starts waiting, without asking: the host's fan-out holds a new
//! viewer's video until an IDR and asks the encoder for one itself. If none
//! comes within a retry interval the gate asks too.
//!
//! The request carries the newest frame received complete, also one the gate
//! dropped: an IDR newer than that frame may still be on its way (frames
//! arrive in order), an older one will not come.

use std::time::{Duration, Instant};

use v6cast_protocol::KeyframeRequest;

/// Shortest time between two keyframe requests of one viewer.
pub const MIN_RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Longest: the host sends an IDR every 2 s anyway.
pub const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Time between keyframe requests on a path with this round trip time: three
/// round trips, within [`MIN_RETRY_INTERVAL`]..=[`MAX_RETRY_INTERVAL`]. The
/// host's cover window is two round trips, at most 500 ms, so a retry falls
/// outside it.
pub fn retry_interval(rtt: Duration) -> Duration {
    rtt.saturating_mul(3)
        .clamp(MIN_RETRY_INTERVAL, MAX_RETRY_INTERVAL)
}

/// `a` comes right after `b` on the wrapping frame-id line.
fn follows(a: u32, b: u32) -> bool {
    a == b.wrapping_add(1)
}

/// What to do with a received frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// Give it to the decoder.
    pub decode: bool,
    /// Send this to the host.
    pub request: Option<KeyframeRequest>,
}

/// Counters since the gate started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateStats {
    pub passed: u64,
    /// Frames dropped while waiting for an IDR.
    pub dropped: u64,
    /// Gaps in the frame ids, and frames marked lost.
    pub gaps: u64,
    pub requests: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Frames follow each other; `last` was passed.
    Flowing { last: u32 },
    /// Waiting for an IDR; the last request went out at `asked_at` (or the
    /// wait started then, for a gate that has not asked yet).
    Waiting { asked_at: Instant },
}

/// See the module docs.
#[derive(Debug, Clone)]
pub struct FrameGate {
    state: State,
    /// Newest frame received complete, passed or not.
    newest: Option<u32>,
    stats: GateStats,
}

impl FrameGate {
    /// A gate waiting for the first IDR, which the host sends on its own.
    pub fn new(now: Instant) -> Self {
        Self {
            state: State::Waiting { asked_at: now },
            newest: None,
            stats: GateStats::default(),
        }
    }

    pub fn stats(&self) -> GateStats {
        self.stats
    }

    /// Whether the gate drops frames until an IDR.
    pub fn is_waiting(&self) -> bool {
        matches!(self.state, State::Waiting { .. })
    }

    /// A frame the reassembler delivered complete, at `now`, on a path with
    /// round trip `rtt`. Frame ids must come in the reassembler's order.
    pub fn on_frame(
        &mut self,
        frame_id: u32,
        keyframe: bool,
        now: Instant,
        rtt: Duration,
    ) -> Verdict {
        self.newest = Some(frame_id);
        match self.state {
            _ if keyframe => {
                self.state = State::Flowing { last: frame_id };
                self.pass()
            }
            State::Flowing { last } if follows(frame_id, last) => {
                self.state = State::Flowing { last: frame_id };
                self.pass()
            }
            State::Flowing { .. } => {
                self.stats.gaps += 1;
                self.stats.dropped += 1;
                Verdict {
                    decode: false,
                    request: Some(self.ask(now)),
                }
            }
            State::Waiting { .. } => {
                self.stats.dropped += 1;
                Verdict {
                    decode: false,
                    request: self.poll(now, rtt),
                }
            }
        }
    }

    /// The last frame passed did not reach the decoder, or the decoder failed
    /// on it: wait for an IDR. Asks at once, unless the gate was already
    /// waiting (it then asks when the retry is due).
    pub fn mark_lost(&mut self, now: Instant, rtt: Duration) -> Option<KeyframeRequest> {
        match self.state {
            State::Flowing { .. } => {
                self.stats.gaps += 1;
                Some(self.ask(now))
            }
            State::Waiting { .. } => self.poll(now, rtt),
        }
    }

    /// When the next request is due, if the gate waits.
    pub fn retry_at(&self, rtt: Duration) -> Option<Instant> {
        match self.state {
            State::Waiting { asked_at } => Some(asked_at + retry_interval(rtt)),
            State::Flowing { .. } => None,
        }
    }

    /// A request, if the gate waits and the retry is due at `now`.
    pub fn poll(&mut self, now: Instant, rtt: Duration) -> Option<KeyframeRequest> {
        let due = self.retry_at(rtt)?;
        (now >= due).then(|| self.ask(now))
    }

    fn pass(&mut self) -> Verdict {
        self.stats.passed += 1;
        Verdict {
            decode: true,
            request: None,
        }
    }

    fn ask(&mut self, now: Instant) -> KeyframeRequest {
        self.state = State::Waiting { asked_at: now };
        self.stats.requests += 1;
        KeyframeRequest {
            last_complete_frame_id: self.newest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(20);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn asked(after: Option<u32>) -> Option<KeyframeRequest> {
        Some(KeyframeRequest {
            last_complete_frame_id: after,
        })
    }

    const PASS: Verdict = Verdict {
        decode: true,
        request: None,
    };
    const DROP: Verdict = Verdict {
        decode: false,
        request: None,
    };

    /// A gate that got IDR `id` at `t0`.
    fn flowing(t0: Instant, id: u32) -> FrameGate {
        let mut gate = FrameGate::new(t0);
        assert_eq!(gate.on_frame(id, true, t0, RTT), PASS);
        gate
    }

    #[test]
    fn it_waits_for_the_first_idr_without_asking() {
        let t0 = Instant::now();
        let mut gate = FrameGate::new(t0);
        assert!(gate.is_waiting());
        // A P-frame first (the host's IDR is still coming): dropped, no ask.
        assert_eq!(gate.on_frame(7, false, t0 + ms(10), RTT), DROP);
        assert_eq!(gate.on_frame(8, true, t0 + ms(20), RTT), PASS);
        assert_eq!(gate.on_frame(9, false, t0 + ms(30), RTT), PASS);
        assert!(!gate.is_waiting());
        let s = gate.stats();
        assert_eq!((s.passed, s.dropped, s.gaps, s.requests), (2, 1, 0, 0));
    }

    #[test]
    fn with_no_idr_at_all_it_asks_after_a_retry_interval() {
        let t0 = Instant::now();
        let mut gate = FrameGate::new(t0);
        let due = t0 + MIN_RETRY_INTERVAL;
        assert_eq!(gate.retry_at(RTT), Some(due));
        assert_eq!(gate.poll(due - ms(1), RTT), None);
        assert_eq!(gate.poll(due, RTT), asked(None));
        assert_eq!(gate.retry_at(RTT), Some(due + MIN_RETRY_INTERVAL));
    }

    #[test]
    fn a_gap_asks_at_once_and_drops_until_an_idr() {
        let t0 = Instant::now();
        let mut gate = flowing(t0, 100);
        assert_eq!(gate.on_frame(101, false, t0, RTT), PASS);
        // 102 lost.
        let v = gate.on_frame(103, false, t0 + ms(1), RTT);
        assert!(!v.decode);
        assert_eq!(v.request, asked(Some(103)));
        assert!(gate.is_waiting());
        // Until the retry is due, frames are dropped without asking again.
        assert_eq!(gate.on_frame(104, false, t0 + ms(2), RTT), DROP);
        assert_eq!(gate.on_frame(105, true, t0 + ms(3), RTT), PASS);
        assert_eq!(gate.on_frame(106, false, t0 + ms(4), RTT), PASS);
        let s = gate.stats();
        assert_eq!((s.passed, s.dropped, s.gaps, s.requests), (4, 2, 1, 1));
    }

    #[test]
    fn while_waiting_it_asks_again_with_the_newest_frame() {
        let t0 = Instant::now();
        let mut gate = flowing(t0, 10);
        assert_eq!(gate.on_frame(12, false, t0, RTT).request, asked(Some(12)));
        let retry = retry_interval(RTT);
        assert_eq!(gate.on_frame(13, false, t0 + retry - ms(1), RTT), DROP);
        // Due: the frame that makes it due carries the ask.
        let v = gate.on_frame(14, false, t0 + retry, RTT);
        assert_eq!(
            v,
            Verdict {
                decode: false,
                request: asked(Some(14))
            }
        );
        // Or the timer, with no frame.
        assert_eq!(gate.poll(t0 + retry * 2, RTT), asked(Some(14)));
        assert_eq!(gate.stats().requests, 3);
    }

    #[test]
    fn an_idr_after_a_gap_is_passed_without_asking() {
        let t0 = Instant::now();
        let mut gate = flowing(t0, 10);
        // 11..=19 lost, 20 is an IDR (the host's periodic one).
        assert_eq!(gate.on_frame(20, true, t0, RTT), PASS);
        assert_eq!(gate.stats().requests, 0);
        assert_eq!(gate.on_frame(21, false, t0, RTT), PASS);
    }

    #[test]
    fn a_lost_frame_asks_once_then_waits_for_the_retry() {
        let t0 = Instant::now();
        let mut gate = flowing(t0, 50);
        assert_eq!(gate.mark_lost(t0, RTT), asked(Some(50)));
        assert_eq!(gate.mark_lost(t0 + ms(1), RTT), None);
        // The next frame follows the lost one but is still dropped.
        assert_eq!(gate.on_frame(51, false, t0 + ms(2), RTT), DROP);
        let retry = retry_interval(RTT);
        assert_eq!(gate.mark_lost(t0 + retry, RTT), asked(Some(51)));
        assert_eq!(gate.on_frame(52, true, t0 + retry, RTT), PASS);
        assert_eq!(gate.stats().gaps, 1);
    }

    #[test]
    fn frame_ids_wrap() {
        let t0 = Instant::now();
        let mut gate = flowing(t0, u32::MAX - 1);
        assert_eq!(gate.on_frame(u32::MAX, false, t0, RTT), PASS);
        assert_eq!(gate.on_frame(0, false, t0, RTT), PASS);
        assert_eq!(gate.on_frame(1, false, t0, RTT), PASS);
        assert_eq!(gate.on_frame(3, false, t0, RTT).request, asked(Some(3)));
    }

    #[test]
    fn the_retry_follows_the_rtt_within_limits() {
        assert_eq!(retry_interval(Duration::ZERO), MIN_RETRY_INTERVAL);
        assert_eq!(retry_interval(ms(50)), MIN_RETRY_INTERVAL);
        assert_eq!(retry_interval(ms(100)), ms(300));
        assert_eq!(retry_interval(ms(200)), ms(600));
        assert_eq!(retry_interval(Duration::MAX), MAX_RETRY_INTERVAL);
        // Always later than the host's cover window, 2 RTT within 100..=500 ms.
        for rtt in [0, 10, 50, 100, 166, 250, 400, 1000].map(ms) {
            let cover = rtt.saturating_mul(2).clamp(ms(100), ms(500));
            assert!(retry_interval(rtt) > cover, "rtt {rtt:?}");
        }
    }
}
