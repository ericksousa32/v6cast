//! The viewer's decoder, on its own thread, and the pictures it leaves for
//! whoever draws them.
//!
//! ```text
//! network task --ReceivedFrame--> decode thread --Picture--> Pictures --> renderer
//!       ^                               |
//!       +------ decode failed ----------+
//! ```
//!
//! * Frames come on a bounded channel ([`DECODE_QUEUE`]). The network task
//!   never waits for it: a frame that does not fit is lost, and its
//!   [`FrameGate`](crate::FrameGate) then waits for an IDR.
//! * Only frames the gate passed come here, in order. A frame the decoder
//!   fails on breaks the pictures after it, so the thread then skips every
//!   frame up to the next IDR and reports the failure, for the gate to ask
//!   the host for one.
//! * The decoder reads the stream size from the SPS: a new size needs no
//!   word from the control stream, so an IDR that overtakes its
//!   `StreamConfig`, or old-size frames read after it, decode as they are.
//!   Each [`Picture`] carries its own size.
//! * [`Pictures`] keeps only the newest picture: a renderer slower than the
//!   stream shows the latest and the ones it missed are counted
//!   ([`Pictures::replaced`]), so latency never builds up.
//! * The thread ends when the frame sender is dropped. Stopping never waits
//!   forever (a decoder stuck in a driver): after the limit it is left to end
//!   on its own and [`DecodeThreadError::DidNotStop`] is returned.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use thiserror::Error;
use v6cast_media::codec::h264;
use v6cast_media::{Backend, VideoDecoder, YuvFrame};

/// Frames buffered between the network and the decoder: a few frames of
/// headroom for a decoder that hiccups, little enough not to add latency.
pub const DECODE_QUEUE: usize = 8;
/// Longest wait for the decode thread to stop.
pub const DECODE_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// A frame the gate passed, for the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedFrame {
    pub frame_id: u32,
    pub keyframe: bool,
    /// Microseconds since the host's media epoch.
    pub timestamp_us: u64,
    /// Annex B access unit.
    pub data: Vec<u8>,
    /// When its last fragment came in.
    pub received_at: Instant,
}

/// A decoded picture.
#[derive(Debug)]
pub struct Picture {
    pub frame: YuvFrame,
    pub frame_id: u32,
    pub keyframe: bool,
    pub timestamp_us: u64,
    pub received_at: Instant,
    pub decoded_at: Instant,
    /// How long the decoder took on this frame (not counting the wait in the
    /// queue before it).
    pub decode_time: Duration,
    /// Size of the encoded frame.
    pub size_bytes: usize,
    /// The backend that decoded it.
    pub backend: Backend,
}

#[derive(Debug, Default)]
struct Slot {
    latest: Option<Picture>,
    closed: bool,
    published: u64,
    replaced: u64,
}

/// The newest decoded picture. See the module docs.
#[derive(Debug, Default)]
pub struct Pictures {
    slot: Mutex<Slot>,
    ready: Condvar,
}

/// A poisoned lock only means a panic elsewhere; the data stays usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Pictures {
    pub fn new() -> Self {
        Self::default()
    }

    /// The newest picture not taken yet, without waiting.
    pub fn take(&self) -> Option<Picture> {
        lock(&self.slot).latest.take()
    }

    /// The newest picture not taken yet, waiting up to `timeout` for one.
    /// `None` on timeout, or at once when no more will come.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<Picture> {
        let slot = lock(&self.slot);
        let (mut slot, _) = self
            .ready
            .wait_timeout_while(slot, timeout, |s| s.latest.is_none() && !s.closed)
            .unwrap_or_else(|p| p.into_inner());
        slot.latest.take()
    }

    /// No more pictures will come (the decode thread ended).
    pub fn is_closed(&self) -> bool {
        lock(&self.slot).closed
    }

    /// Pictures decoded so far.
    pub fn published(&self) -> u64 {
        lock(&self.slot).published
    }

    /// Pictures replaced by a newer one before anyone took them.
    pub fn replaced(&self) -> u64 {
        lock(&self.slot).replaced
    }

    fn publish(&self, picture: Picture) {
        let mut slot = lock(&self.slot);
        if slot.latest.replace(picture).is_some() {
            slot.replaced += 1;
        }
        slot.published += 1;
        drop(slot);
        self.ready.notify_all();
    }

    fn close(&self) {
        lock(&self.slot).closed = true;
        self.ready.notify_all();
    }
}

/// Counters of the decode thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecodeStats {
    /// Frames given to the decoder.
    pub frames: u64,
    pub pictures: u64,
    /// Frames the decoder took without giving a picture yet.
    pub pending: u64,
    pub errors: u64,
    /// Frames skipped after an error, waiting for an IDR.
    pub skipped: u64,
    /// The decoder's backend after the last frame.
    pub backend: Option<Backend>,
    pub last_error: Option<String>,
    /// Frames decoded without an error, by shape (their NAL units, as
    /// [`h264::describe_nal_units`] puts them), with how many of them gave no
    /// picture in their own call: to find what a decoder that holds pictures
    /// waits for. At most [`MAX_SHAPES`] shapes; the rest count as `other`.
    pub shapes: BTreeMap<String, ShapeCount>,
}

/// Most frame shapes counted in [`DecodeStats::shapes`].
pub const MAX_SHAPES: usize = 24;

/// Frames of one shape, see [`DecodeStats::shapes`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShapeCount {
    pub frames: u64,
    /// Those that gave no picture in their own call.
    pub held: u64,
}

impl DecodeStats {
    fn count_shape(&mut self, shape: String, held: bool) {
        let key = if self.shapes.len() < MAX_SHAPES || self.shapes.contains_key(&shape) {
            shape
        } else {
            "other".to_string()
        };
        let count = self.shapes.entry(key).or_default();
        count.frames += 1;
        count.held += u64::from(held);
    }
}

/// Why the decode thread did not end cleanly.
#[derive(Debug, Error)]
pub enum DecodeThreadError {
    #[error("the viewer decode thread panicked")]
    Panicked,
    #[error("the viewer decode thread did not stop within {0:?}; it was left to end on its own")]
    DidNotStop(Duration),
}

/// Called with the id of a frame the decoder failed on.
pub type FailureSink = Box<dyn FnMut(u32) + Send>;

/// A running decode thread. See the module docs.
pub struct ViewerVideoThread {
    thread: Option<JoinHandle<()>>,
    stats: Arc<Mutex<DecodeStats>>,
    pictures: Arc<Pictures>,
}

impl std::fmt::Debug for ViewerVideoThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerVideoThread")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl ViewerVideoThread {
    /// Starts decoding with `decoder`. Returns the thread and the sender of
    /// its frames; dropping the sender ends the thread.
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        on_failure: FailureSink,
    ) -> std::io::Result<(Self, SyncSender<ReceivedFrame>)> {
        let (frames, frame_rx) = mpsc::sync_channel(DECODE_QUEUE);
        let stats = Arc::new(Mutex::new(DecodeStats::default()));
        let pictures = Arc::new(Pictures::new());
        let thread = {
            let (stats, pictures) = (Arc::clone(&stats), Arc::clone(&pictures));
            std::thread::Builder::new()
                .name("v6cast-viewer-video".into())
                .spawn(move || run(decoder, frame_rx, on_failure, &stats, &pictures))?
        };
        Ok((
            Self {
                thread: Some(thread),
                stats,
                pictures,
            },
            frames,
        ))
    }

    pub fn pictures(&self) -> &Arc<Pictures> {
        &self.pictures
    }

    pub fn stats(&self) -> DecodeStats {
        lock(&self.stats).clone()
    }

    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Waits up to `timeout` for the thread to end (its frame sender must be
    /// dropped first) and returns its counters.
    pub fn join_within(mut self, timeout: Duration) -> Result<DecodeStats, DecodeThreadError> {
        self.finish(timeout)
    }

    fn finish(&mut self, timeout: Duration) -> Result<DecodeStats, DecodeThreadError> {
        let Some(thread) = self.thread.take() else {
            return Ok(self.stats());
        };
        let give_up = Instant::now() + timeout;
        while !thread.is_finished() {
            if Instant::now() >= give_up {
                tracing::warn!("the viewer decode thread did not stop within {timeout:?}");
                return Err(DecodeThreadError::DidNotStop(timeout));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        thread.join().map_err(|_| DecodeThreadError::Panicked)?;
        Ok(self.stats())
    }
}

impl Drop for ViewerVideoThread {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.finish(DECODE_STOP_TIMEOUT);
        }
    }
}

/// Closes the pictures when the thread ends, also on a panic, so a renderer
/// waiting on them is told.
struct CloseOnExit<'a>(&'a Pictures);

impl Drop for CloseOnExit<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn run(
    mut decoder: Box<dyn VideoDecoder>,
    frames: Receiver<ReceivedFrame>,
    mut on_failure: FailureSink,
    stats: &Mutex<DecodeStats>,
    pictures: &Pictures,
) {
    let _close = CloseOnExit(pictures);
    let mut broken = false;
    while let Ok(frame) = frames.recv() {
        if broken && !frame.keyframe {
            lock(stats).skipped += 1;
            continue;
        }
        let started = Instant::now();
        let result = decoder.decode(&frame.data);
        let decode_time = started.elapsed();
        let backend = decoder.backend();
        let mut s = lock(stats);
        s.frames += 1;
        s.backend = Some(backend);
        match result {
            Ok(picture) => {
                broken = false;
                s.count_shape(h264::describe_nal_units(&frame.data), picture.is_none());
                let Some(yuv) = picture else {
                    s.pending += 1;
                    continue;
                };
                s.pictures += 1;
                drop(s);
                pictures.publish(Picture {
                    frame: yuv,
                    frame_id: frame.frame_id,
                    keyframe: frame.keyframe,
                    timestamp_us: frame.timestamp_us,
                    received_at: frame.received_at,
                    decoded_at: Instant::now(),
                    decode_time,
                    size_bytes: frame.data.len(),
                    backend,
                });
            }
            Err(e) => {
                tracing::debug!("frame {} did not decode: {e}", frame.frame_id);
                broken = true;
                s.errors += 1;
                s.last_error = Some(e.to_string());
                drop(s);
                on_failure(frame.frame_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use v6cast_media::codec::{open_decoder, open_encoder, BackendPreference, EncoderConfig};
    use v6cast_media::{CodecError, Preset, Resolution, VideoEncoder, VideoProfile};
    use v6cast_protocol::FrameRate;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// Decodes `[n, size_w, size_h]` into a picture of that size; fails on
    /// `[0xff, ..]`; gives nothing for `[0xee, ..]`.
    struct Fake;

    impl VideoDecoder for Fake {
        fn backend(&self) -> Backend {
            Backend::Software
        }
        fn decode(&mut self, au: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
            match au[0] {
                0xff => Err(CodecError::Unavailable("fake failure")),
                0xee => Ok(None),
                _ => {
                    let size = Resolution::new(u32::from(au[1]) * 2, u32::from(au[2]) * 2);
                    Ok(Some(YuvFrame::black(size).unwrap()))
                }
            }
        }
    }

    fn frame(id: u32, keyframe: bool, data: Vec<u8>) -> ReceivedFrame {
        ReceivedFrame {
            frame_id: id,
            keyframe,
            timestamp_us: u64::from(id) * 1000,
            data,
            received_at: Instant::now(),
        }
    }

    fn failures() -> (FailureSink, Arc<Mutex<Vec<u32>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let got = Arc::clone(&got);
            Box::new(move |id| got.lock().unwrap().push(id))
        };
        (sink, got)
    }

    fn next(pictures: &Pictures) -> Picture {
        pictures.wait_timeout(WAIT).expect("a picture")
    }

    #[test]
    fn pictures_come_out_in_order_with_their_frame() {
        let (sink, failed) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(Fake), sink).unwrap();
        let pictures = Arc::clone(thread.pictures());
        tx.send(frame(1, true, vec![1, 8, 8])).unwrap();
        let p = next(&pictures);
        assert_eq!((p.frame_id, p.keyframe, p.timestamp_us), (1, true, 1000));
        assert_eq!(p.size_bytes, 3);
        assert!(p.decoded_at.saturating_duration_since(p.received_at) >= p.decode_time);
        assert_eq!(p.frame.resolution(), Resolution::new(16, 16));
        assert!(p.decoded_at >= p.received_at);
        // A new size needs nothing but the frame.
        tx.send(frame(2, true, vec![2, 20, 10])).unwrap();
        assert_eq!(next(&pictures).frame.resolution(), Resolution::new(40, 20));
        drop(tx);
        let stats = thread.join_within(WAIT).unwrap();
        assert_eq!((stats.frames, stats.pictures, stats.errors), (2, 2, 0));
        assert_eq!(stats.backend, Some(Backend::Software));
        assert!(failed.lock().unwrap().is_empty());
        assert!(pictures.is_closed());
        assert!(pictures.wait_timeout(WAIT).is_none(), "closed: no wait");
    }

    #[test]
    fn after_a_failure_it_skips_to_the_next_idr_and_says_so() {
        let (sink, failed) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(Fake), sink).unwrap();
        let pictures = Arc::clone(thread.pictures());
        for f in [
            frame(1, true, vec![1, 8, 8]),
            frame(2, false, vec![0xff]),
            frame(3, false, vec![3, 8, 8]),
            frame(4, false, vec![4, 8, 8]),
            frame(5, true, vec![5, 8, 8]),
        ] {
            tx.send(f).unwrap();
        }
        drop(tx);
        let stats = thread.join_within(WAIT).unwrap();
        assert_eq!(*failed.lock().unwrap(), vec![2]);
        assert_eq!((stats.frames, stats.pictures), (3, 2));
        assert_eq!((stats.errors, stats.skipped), (1, 2));
        assert!(stats.last_error.unwrap().contains("fake failure"));
        assert_eq!(pictures.take().unwrap().frame_id, 5);
    }

    #[test]
    fn a_frame_without_a_picture_is_counted_pending() {
        let (sink, _) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(Fake), sink).unwrap();
        tx.send(frame(1, true, vec![0xee])).unwrap();
        drop(tx);
        let stats = thread.join_within(WAIT).unwrap();
        assert_eq!((stats.frames, stats.pictures, stats.pending), (1, 0, 1));
    }

    #[test]
    fn frames_are_counted_by_shape() {
        let (sink, _) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(Fake), sink).unwrap();
        tx.send(frame(1, true, vec![0xee, 0, 0, 1, 0x41, 7]))
            .unwrap();
        tx.send(frame(2, false, vec![1, 8, 8, 0, 0, 1, 0x41, 7]))
            .unwrap();
        drop(tx);
        let stats = thread.join_within(WAIT).unwrap();
        let p_slice = ShapeCount { frames: 2, held: 1 };
        assert_eq!(stats.shapes.get("1"), Some(&p_slice));
    }

    #[test]
    fn shapes_beyond_the_limit_count_as_other() {
        let mut s = DecodeStats::default();
        for n in 0..MAX_SHAPES + 3 {
            s.count_shape(n.to_string(), false);
        }
        s.count_shape("0".into(), true);
        assert_eq!(s.shapes.len(), MAX_SHAPES + 1);
        assert_eq!(s.shapes["other"].frames, 3);
        assert_eq!(s.shapes["0"], ShapeCount { frames: 2, held: 1 });
    }

    #[test]
    fn only_the_newest_picture_is_kept() {
        let pictures = Pictures::new();
        assert!(pictures.take().is_none());
        assert!(pictures.wait_timeout(Duration::from_millis(5)).is_none());
        for id in 1..=3 {
            pictures.publish(Picture {
                frame: YuvFrame::black(Resolution::new(16, 16)).unwrap(),
                frame_id: id,
                keyframe: id == 1,
                timestamp_us: 0,
                received_at: Instant::now(),
                decoded_at: Instant::now(),
                decode_time: Duration::ZERO,
                size_bytes: 0,
                backend: Backend::Software,
            });
        }
        assert_eq!((pictures.published(), pictures.replaced()), (3, 2));
        assert_eq!(pictures.take().unwrap().frame_id, 3);
        assert!(pictures.take().is_none());
    }

    #[test]
    fn a_waiting_renderer_is_woken_by_a_picture_from_another_thread() {
        let (sink, _) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(Fake), sink).unwrap();
        let pictures = Arc::clone(thread.pictures());
        let waiter = std::thread::spawn(move || pictures.wait_timeout(WAIT).map(|p| p.frame_id));
        std::thread::sleep(Duration::from_millis(20));
        tx.send(frame(9, true, vec![9, 8, 8])).unwrap();
        assert_eq!(waiter.join().unwrap(), Some(9));
    }

    #[test]
    fn a_panicking_decoder_closes_the_pictures_and_is_reported() {
        struct Panics;
        impl VideoDecoder for Panics {
            fn backend(&self) -> Backend {
                Backend::Software
            }
            fn decode(&mut self, _: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
                panic!("decoder bug");
            }
        }
        let (sink, _) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(Panics), sink).unwrap();
        let pictures = Arc::clone(thread.pictures());
        tx.send(frame(1, true, vec![1])).unwrap();
        assert!(pictures.wait_timeout(WAIT).is_none());
        assert!(pictures.is_closed());
        assert!(matches!(
            thread.join_within(WAIT),
            Err(DecodeThreadError::Panicked)
        ));
    }

    #[test]
    fn a_stuck_decoder_does_not_hang_the_join() {
        struct Stuck(Arc<Mutex<()>>);
        impl VideoDecoder for Stuck {
            fn backend(&self) -> Backend {
                Backend::Software
            }
            fn decode(&mut self, _: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
                drop(self.0.lock().unwrap());
                Ok(None)
            }
        }
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let (sink, _) = failures();
        let (thread, tx) =
            ViewerVideoThread::spawn(Box::new(Stuck(Arc::clone(&gate))), sink).unwrap();
        tx.send(frame(1, true, vec![1])).unwrap();
        drop(tx);
        let started = Instant::now();
        assert!(matches!(
            thread.join_within(Duration::from_millis(50)),
            Err(DecodeThreadError::DidNotStop(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(held);
    }

    #[test]
    fn real_h264_decodes_through_the_thread() {
        let size = Resolution::new(320, 192);
        let config = EncoderConfig::new(size, VideoProfile::new(Preset::Native, FrameRate::Fps30));
        let mut encoder = open_encoder(&config, BackendPreference::SoftwareOnly).unwrap();
        let decoder = open_decoder(BackendPreference::SoftwareOnly).unwrap();
        let (sink, failed) = failures();
        let (thread, tx) = ViewerVideoThread::spawn(Box::new(decoder), sink).unwrap();
        let pictures = Arc::clone(thread.pictures());
        let mut sent = 0;
        for i in 0..10u32 {
            let mut yuv = YuvFrame::black(size).unwrap();
            yuv.planes_mut().0.fill((i * 20) as u8);
            if let Some(au) = encoder.encode(&yuv, u64::from(i) * 33_333).unwrap() {
                tx.send(frame(i, au.keyframe, au.data)).unwrap();
                sent += 1;
            }
        }
        drop(tx);
        let stats = thread.join_within(WAIT).unwrap();
        assert!(sent > 0);
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.pictures, sent);
        assert!(failed.lock().unwrap().is_empty());
        let last = pictures.take().unwrap();
        assert_eq!(last.frame.resolution(), size);
        assert_eq!(last.frame_id, 9);
    }
}
