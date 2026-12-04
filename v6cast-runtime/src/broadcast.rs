//! Encoded video to every viewer: fragment once, fan out.
//!
//! [`VideoBroadcaster`] cuts each [`EncodedVideo`] into datagrams of at most
//! [`IPV6_SAFE_DATAGRAM`] bytes (they fit every IPv6 path) and hands them to
//! a [`FanOut`], which copies them to every viewer without blocking: a viewer
//! without room skips the frame and then waits for the next IDR, and a
//! viewer that joined waits for one too. [`SentFrame::report`] says when
//! some viewer waits ([`BroadcastReport::keyframe_wanted`]), so the host can
//! ask the encoder for an IDR.
//!
//! The wire carries the frame id the fragmenter assigns (consecutive,
//! wrapping) and the frame's `timestamp_us`; [`EncodedVideo::tick`] is not
//! sent, it is no ordering key.
//!
//! [`AudioBroadcaster`] does the same for Opus packets, as `MediaKind::Audio`
//! frames of one datagram each. The fan-out never holds audio back for an
//! IDR; a viewer without room just misses the packet.

use std::sync::Arc;

use bytes::Bytes;
use v6cast_net::{BroadcastReport, DatagramSink, FanOut};
use v6cast_protocol::{
    decode_datagram, Fragmenter, MediaFlags, MediaKind, ProtocolError, IPV6_SAFE_DATAGRAM,
};

use v6cast_media::audio::opus::EncodedAudio;

use crate::host_video::EncodedVideo;

/// What happened to one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentFrame {
    /// Id of the frame on the wire.
    pub frame_id: u32,
    pub keyframe: bool,
    pub datagrams: usize,
    pub report: BroadcastReport,
}

/// Counters since the broadcaster started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BroadcastStats {
    pub frames: u64,
    pub keyframes: u64,
    pub datagrams: u64,
    pub bytes: u64,
    /// Frames delivered, summed over viewers.
    pub deliveries: u64,
    /// Frames skipped, summed over viewers.
    pub skips: u64,
    /// Frames that could not be fragmented (empty or too large).
    pub refused: u64,
}

/// Fragments encoded video and fans it out. See the module docs.
pub struct VideoBroadcaster<S: DatagramSink> {
    fanout: Arc<FanOut<S>>,
    fragmenter: Fragmenter,
    stats: BroadcastStats,
}

impl<S: DatagramSink> std::fmt::Debug for VideoBroadcaster<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoBroadcaster")
            .field("viewers", &self.fanout.len())
            .field("stats", &self.stats)
            .finish()
    }
}

impl<S: DatagramSink> VideoBroadcaster<S> {
    pub fn new(fanout: Arc<FanOut<S>>) -> Self {
        Self {
            fanout,
            fragmenter: Fragmenter::new(MediaKind::Video, IPV6_SAFE_DATAGRAM)
                .expect("IPV6_SAFE_DATAGRAM is above MIN_DATAGRAM"),
            stats: BroadcastStats::default(),
        }
    }

    pub fn fanout(&self) -> &Arc<FanOut<S>> {
        &self.fanout
    }

    /// Sends one frame to every viewer, without blocking. Fails, without
    /// using a frame id, for an empty frame or one above the protocol's
    /// frame size limit.
    pub fn send(&mut self, frame: &EncodedVideo) -> Result<SentFrame, ProtocolError> {
        let flags = if frame.keyframe {
            MediaFlags::keyframe()
        } else {
            MediaFlags::default()
        };
        let datagrams: Vec<Bytes> =
            match self
                .fragmenter
                .fragment(&frame.data, flags, frame.timestamp_us)
            {
                Ok(d) => d.into_iter().map(Bytes::from).collect(),
                Err(e) => {
                    self.stats.refused += 1;
                    return Err(e);
                }
            };
        let (header, _) = decode_datagram(&datagrams[0])?;
        let report = self.fanout.broadcast(&datagrams)?;
        let s = &mut self.stats;
        s.frames += 1;
        s.keyframes += u64::from(frame.keyframe);
        s.datagrams += datagrams.len() as u64;
        s.bytes += datagrams.iter().map(|d| d.len() as u64).sum::<u64>();
        s.deliveries += report.delivered as u64;
        s.skips += report.skipped as u64;
        Ok(SentFrame {
            frame_id: header.frame_id,
            keyframe: frame.keyframe,
            datagrams: datagrams.len(),
            report,
        })
    }

    pub fn stats(&self) -> BroadcastStats {
        self.stats
    }
}

/// Counters of the audio sent since the session started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioBroadcastStats {
    pub packets: u64,
    pub bytes: u64,
    /// Packets delivered, summed over viewers.
    pub deliveries: u64,
    /// Packets skipped (no room), summed over viewers.
    pub skips: u64,
    /// Packets that could not be fragmented (empty).
    pub refused: u64,
}

/// Sends Opus packets to every viewer. See the module docs.
pub struct AudioBroadcaster<S: DatagramSink> {
    fanout: Arc<FanOut<S>>,
    fragmenter: Fragmenter,
    stats: AudioBroadcastStats,
}

impl<S: DatagramSink> AudioBroadcaster<S> {
    pub fn new(fanout: Arc<FanOut<S>>) -> Self {
        Self {
            fanout,
            fragmenter: Fragmenter::new(MediaKind::Audio, IPV6_SAFE_DATAGRAM)
                .expect("IPV6_SAFE_DATAGRAM is above MIN_DATAGRAM"),
            stats: AudioBroadcastStats::default(),
        }
    }

    /// Sends one packet to every viewer, without blocking.
    pub fn send(&mut self, packet: &EncodedAudio) -> Result<(), ProtocolError> {
        let datagrams: Vec<Bytes> =
            match self
                .fragmenter
                .fragment(&packet.data, MediaFlags::default(), packet.timestamp_us)
            {
                Ok(d) => d.into_iter().map(Bytes::from).collect(),
                Err(e) => {
                    self.stats.refused += 1;
                    return Err(e);
                }
            };
        let report = self.fanout.broadcast(&datagrams)?;
        let s = &mut self.stats;
        s.packets += 1;
        s.bytes += datagrams.iter().map(|d| d.len() as u64).sum::<u64>();
        s.deliveries += report.delivered as u64;
        s.skips += report.skipped as u64;
        Ok(())
    }

    pub fn stats(&self) -> AudioBroadcastStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;

    use v6cast_media::Backend;
    use v6cast_net::fanout::SinkError;
    use v6cast_protocol::{Push, Reassembler};

    use super::*;

    #[derive(Default)]
    struct Sink {
        space: AtomicUsize,
        closed: AtomicBool,
        got: Mutex<Vec<Bytes>>,
    }

    impl Sink {
        fn open() -> Arc<Self> {
            let s = Self::default();
            s.space.store(usize::MAX, Ordering::Relaxed);
            Arc::new(s)
        }
    }

    impl DatagramSink for Sink {
        fn send_space(&self) -> usize {
            self.space.load(Ordering::Relaxed)
        }
        fn send(&self, datagram: Bytes) -> Result<(), SinkError> {
            self.got.lock().unwrap().push(datagram);
            Ok(())
        }
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }
    }

    fn video(len: usize, keyframe: bool, timestamp_us: u64) -> EncodedVideo {
        EncodedVideo {
            data: (0..len).map(|i| (i % 251) as u8).collect(),
            keyframe,
            timestamp_us,
            tick: 0,
            repeated: false,
            backend: Backend::Software,
        }
    }

    fn reassemble(datagrams: &[Bytes]) -> Vec<v6cast_protocol::Frame> {
        let mut r = Reassembler::default();
        datagrams
            .iter()
            .filter_map(|d| match r.push_datagram(d, Instant::now()) {
                Push::Complete(f) => Some(f),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn frames_reach_every_viewer_intact_with_their_timestamp() {
        let fanout = Arc::new(FanOut::new());
        let (a, b) = (Sink::open(), Sink::open());
        fanout.add(a.clone());
        fanout.add(b.clone());
        let mut tx = VideoBroadcaster::new(fanout);
        let idr = video(20_000, true, 1_000);
        let p = video(300, false, 34_333);
        let first = tx.send(&idr).unwrap();
        let second = tx.send(&p).unwrap();
        assert_eq!((first.report.delivered, second.report.delivered), (2, 2));
        assert!(!second.report.keyframe_wanted);
        assert_eq!(second.frame_id, first.frame_id.wrapping_add(1));
        assert_eq!(
            first.datagrams,
            20_000usize.div_ceil(IPV6_SAFE_DATAGRAM - 28)
        );
        for sink in [&a, &b] {
            let got = sink.got.lock().unwrap();
            assert!(got.iter().all(|d| d.len() <= IPV6_SAFE_DATAGRAM));
            let frames = reassemble(&got);
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].data, idr.data);
            assert!(frames[0].flags.is_keyframe());
            assert_eq!(frames[0].timestamp_us, 1_000);
            assert_eq!(frames[1].data, p.data);
            assert!(!frames[1].flags.is_keyframe());
            assert_eq!(frames[1].timestamp_us, 34_333);
        }
        let s = tx.stats();
        assert_eq!((s.frames, s.keyframes, s.deliveries, s.skips), (2, 1, 4, 0));
        assert_eq!(s.datagrams, (first.datagrams + second.datagrams) as u64);
    }

    #[test]
    fn a_viewer_that_joins_waits_for_an_idr_and_says_so() {
        let fanout = Arc::new(FanOut::new());
        let mut tx = VideoBroadcaster::new(Arc::clone(&fanout));
        let old = Sink::open();
        fanout.add(old.clone());
        tx.send(&video(500, true, 0)).unwrap();
        let late = Sink::open();
        fanout.add(late.clone());
        let sent = tx.send(&video(500, false, 1)).unwrap();
        assert_eq!((sent.report.delivered, sent.report.skipped), (1, 1));
        assert!(sent.report.keyframe_wanted);
        assert!(late.got.lock().unwrap().is_empty());
        let sent = tx.send(&video(500, true, 2)).unwrap();
        assert_eq!(sent.report.delivered, 2);
        assert!(!sent.report.keyframe_wanted);
        assert_eq!(reassemble(&late.got.lock().unwrap()).len(), 1);
    }

    #[test]
    fn audio_reaches_a_viewer_still_waiting_for_an_idr() {
        let fanout = Arc::new(FanOut::new());
        let viewer = Sink::open();
        fanout.add(viewer.clone());
        let mut audio = AudioBroadcaster::new(Arc::clone(&fanout));
        let mut video_tx = VideoBroadcaster::new(fanout);
        // No IDR yet: the video waits, the audio does not.
        let sent = video_tx.send(&video(500, false, 0)).unwrap();
        assert_eq!(sent.report.skipped, 1);
        let packet = EncodedAudio {
            data: vec![0xfc; 160],
            timestamp_us: 20_000,
            silent: false,
        };
        audio.send(&packet).unwrap();
        audio
            .send(&EncodedAudio {
                timestamp_us: 30_000,
                ..packet.clone()
            })
            .unwrap();
        let frames = reassemble(&viewer.got.lock().unwrap());
        assert_eq!(frames.len(), 2);
        assert!(frames
            .iter()
            .all(|f| f.kind == MediaKind::Audio && f.data == packet.data));
        assert_eq!(
            (frames[0].timestamp_us, frames[1].timestamp_us),
            (20_000, 30_000)
        );
        let s = audio.stats();
        assert_eq!((s.packets, s.deliveries, s.skips), (2, 2, 0));
        // An empty packet is refused.
        let empty = EncodedAudio {
            data: Vec::new(),
            ..packet
        };
        assert!(audio.send(&empty).is_err());
        assert_eq!(audio.stats().refused, 1);
    }

    #[test]
    fn a_full_viewer_skips_without_holding_the_others() {
        let fanout = Arc::new(FanOut::new());
        let (fast, slow) = (Sink::open(), Sink::open());
        fanout.add(fast.clone());
        fanout.add(slow.clone());
        let mut tx = VideoBroadcaster::new(fanout);
        tx.send(&video(3000, true, 0)).unwrap();
        slow.space.store(100, Ordering::Relaxed);
        for i in 1..10 {
            let sent = tx.send(&video(3000, false, i)).unwrap();
            assert_eq!((sent.report.delivered, sent.report.skipped), (1, 1));
            assert!(sent.report.keyframe_wanted);
        }
        assert_eq!(reassemble(&fast.got.lock().unwrap()).len(), 10);
        assert_eq!(reassemble(&slow.got.lock().unwrap()).len(), 1);
        assert_eq!(tx.stats().skips, 9);
    }

    #[test]
    fn an_empty_frame_is_refused_without_using_a_frame_id() {
        let fanout = Arc::new(FanOut::new());
        fanout.add(Sink::open());
        let mut tx = VideoBroadcaster::new(fanout);
        let a = tx.send(&video(10, true, 0)).unwrap();
        assert!(tx.send(&video(0, false, 1)).is_err());
        let b = tx.send(&video(10, false, 2)).unwrap();
        assert_eq!(b.frame_id, a.frame_id.wrapping_add(1));
        assert_eq!(tx.stats().refused, 1);
        assert_eq!(tx.stats().frames, 2);
    }

    #[test]
    fn no_viewers_is_fine() {
        let fanout: Arc<FanOut<Sink>> = Arc::new(FanOut::new());
        let mut tx = VideoBroadcaster::new(fanout);
        let sent = tx.send(&video(100, true, 0)).unwrap();
        assert_eq!(sent.report, BroadcastReport::default());
    }
}
