//! The host's video pipeline on its own thread.
//!
//! [`HostVideoThread`] owns a [`HostVideo`] and a [`VideoSource`] and runs
//! them on the clock: it sleeps until each tick, polls the source, encodes
//! and sends the [`VideoEvent`]s down a bounded channel. Commands
//! ([`VideoCommand`]) come in on another channel and are applied before each
//! tick, so the network side (S3) can ask for keyframes and the host can
//! change the preset without sharing the pipeline.
//!
//! * The event channel holds [`EVENT_QUEUE`] events. A consumer that falls
//!   behind blocks the thread, and the pacer then skips ticks instead of
//!   queueing frames without bound.
//! * A command is seen at the next tick, also one that comes while the
//!   thread sleeps towards it: on the system clock within one frame period;
//!   on a [`ManualClock`](crate::ManualClock) once the test advances the time
//!   to that tick.
//! * The thread ends on [`VideoCommand::Stop`], when the handle or the event
//!   receiver is dropped, or when the capture ends with an error, which
//!   [`HostVideoThread::stop`] returns. Dropping the handle stops and joins
//!   the thread. On a manual clock the thread only sees the stop at its next
//!   tick, so a test advances the time until [`HostVideoThread::is_finished`]
//!   before stopping or dropping it.
//! * Stopping never waits forever: on the system clock the thread ends
//!   within one frame period, and after [`STOP_TIMEOUT`] (a clock that never
//!   reaches the next tick, an encoder stuck in a driver) it is left to end
//!   on its own and [`ThreadError::DidNotStop`] is returned, so a stuck
//!   pipeline cannot hang the program that shuts it down.

use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use thiserror::Error;

use v6cast_media::capture::CaptureError;
use v6cast_media::{FrameRate, Preset};

use crate::clock::SharedClock;
use crate::host_video::{HostVideo, HostVideoStats, VideoEvent};
use crate::pacer::PacerStats;
use crate::source::VideoSource;

/// Events buffered between the pipeline thread and its consumer.
pub const EVENT_QUEUE: usize = 8;

/// What the pipeline thread can be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCommand {
    /// A viewer or the fan-out wants a keyframe.
    RequestKeyframe,
    /// Change the preset and frame rate (host only).
    SetProfile(Preset, FrameRate),
    /// Change the target bitrate in bit/s; `None` for the preset's default
    /// (see [`HostVideo::set_bitrate`]).
    SetBitrate(Option<u32>),
    Stop,
}

/// Longest wait for the pipeline thread to stop.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Why the pipeline thread did not end cleanly.
#[derive(Debug, Error)]
pub enum ThreadError {
    #[error("the capture ended: {0}")]
    Capture(#[from] CaptureError),
    #[error("the host video thread panicked")]
    Panicked,
    #[error("the host video thread did not stop within {0:?}; it was left to end on its own")]
    DidNotStop(Duration),
}

/// How the pipeline thread ended.
pub type ThreadResult = Result<HostVideoStats, ThreadError>;

/// The pipeline's counters and bitrate, as of its last tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoSnapshot {
    pub video: HostVideoStats,
    pub pacer: PacerStats,
    /// The encoder's bitrate (or the next encoder's), bit/s.
    pub bitrate_bps: u32,
}

/// Where the pipeline thread leaves its [`VideoSnapshot`].
pub type SharedSnapshot = Arc<Mutex<VideoSnapshot>>;

/// A running host video pipeline. See the module docs.
pub struct HostVideoThread {
    commands: Sender<VideoCommand>,
    events: Receiver<VideoEvent>,
    snapshot: SharedSnapshot,
    thread: Option<JoinHandle<ThreadResult>>,
}

impl HostVideoThread {
    pub fn spawn(
        video: HostVideo,
        source: Box<dyn VideoSource>,
        clock: SharedClock,
    ) -> std::io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::sync_channel(EVENT_QUEUE);
        let snapshot = Arc::new(Mutex::new(snapshot_of(&video)));
        let shared = Arc::clone(&snapshot);
        let thread = std::thread::Builder::new()
            .name("v6cast-host-video".into())
            .spawn(move || run(video, source, clock, command_rx, event_tx, shared))?;
        Ok(Self {
            commands,
            events,
            snapshot,
            thread: Some(thread),
        })
    }

    /// The pipeline's counters as of its last tick.
    pub fn snapshot(&self) -> VideoSnapshot {
        *self.snapshot.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The same, for another thread.
    pub fn shared_snapshot(&self) -> SharedSnapshot {
        Arc::clone(&self.snapshot)
    }

    /// A sender for commands, for other threads.
    pub fn commands(&self) -> Sender<VideoCommand> {
        self.commands.clone()
    }

    pub fn send(&self, command: VideoCommand) {
        // The thread may have ended already; stop() reports how.
        let _ = self.commands.send(command);
    }

    pub fn events(&self) -> &Receiver<VideoEvent> {
        &self.events
    }

    /// The thread has ended (stopped or failed).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Stops the thread, waits for it (up to [`STOP_TIMEOUT`]) and returns
    /// how it ended.
    pub fn stop(self) -> ThreadResult {
        self.stop_within(STOP_TIMEOUT)
    }

    /// Like [`HostVideoThread::stop`], waiting at most `timeout`.
    pub fn stop_within(mut self, timeout: Duration) -> ThreadResult {
        self.finish(timeout)
    }

    fn finish(&mut self, timeout: Duration) -> ThreadResult {
        let _ = self.commands.send(VideoCommand::Stop);
        let Some(thread) = self.thread.take() else {
            return Ok(HostVideoStats::default());
        };
        let give_up = Instant::now() + timeout;
        while !thread.is_finished() {
            if Instant::now() >= give_up {
                tracing::warn!("the host video thread did not stop within {timeout:?}");
                return Err(ThreadError::DidNotStop(timeout));
            }
            // Keep the channel drained so a thread waiting to send can go on.
            while self.events.try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(1));
        }
        match thread.join() {
            Ok(result) => result,
            Err(_) => Err(ThreadError::Panicked),
        }
    }
}

impl Drop for HostVideoThread {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.finish(STOP_TIMEOUT);
        }
    }
}

fn run(
    mut video: HostVideo,
    mut source: Box<dyn VideoSource>,
    clock: SharedClock,
    commands: Receiver<VideoCommand>,
    events: SyncSender<VideoEvent>,
    snapshot: SharedSnapshot,
) -> ThreadResult {
    source.set_frame_rate(video.profile().1);
    loop {
        *snapshot.lock().unwrap_or_else(|p| p.into_inner()) = snapshot_of(&video);
        if !apply_commands(&commands, &mut video, source.as_mut(), &clock) {
            return Ok(video.stats());
        }
        clock.sleep_until(video.next_tick_at());
        // Again after the sleep: a command that came meanwhile (a keyframe
        // request) is served at this tick, not the next one.
        if !apply_commands(&commands, &mut video, source.as_mut(), &clock) {
            return Ok(video.stats());
        }
        video
            .poll_source(source.as_mut())
            .map_err(ThreadError::Capture)?;
        for event in video.tick(clock.now()) {
            if events.send(event).is_err() {
                return Ok(video.stats());
            }
        }
        if let Some((preset, rate)) = video.take_lowering() {
            video.set_profile(preset, rate, source.as_mut(), clock.now());
        }
    }
}

fn snapshot_of(video: &HostVideo) -> VideoSnapshot {
    VideoSnapshot {
        video: video.stats(),
        pacer: video.pacer_stats(),
        bitrate_bps: video.bitrate(),
    }
}

/// Applies the waiting commands. `false` when the thread must stop.
fn apply_commands(
    commands: &Receiver<VideoCommand>,
    video: &mut HostVideo,
    source: &mut dyn VideoSource,
    clock: &SharedClock,
) -> bool {
    loop {
        match commands.try_recv() {
            Ok(VideoCommand::RequestKeyframe) => video.request_keyframe(),
            Ok(VideoCommand::SetProfile(preset, rate)) => {
                video.set_profile(preset, rate, source, clock.now());
            }
            Ok(VideoCommand::SetBitrate(bps)) => video.set_bitrate(bps),
            Ok(VideoCommand::Stop) | Err(TryRecvError::Disconnected) => return false,
            Err(TryRecvError::Empty) => return true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use v6cast_media::capture::{CapturedFrame, OutputSize};

    use super::*;
    use crate::host_video::tests::{host_config, r, FakeEncoders};
    use crate::host_video::EncodedVideo;
    use crate::source::{output_for, Segment, SyntheticSource};
    use crate::{Clock, ManualClock, SystemClock};

    const WAIT: Duration = Duration::from_secs(5);

    fn spawn_on(
        clock: SharedClock,
        preset: Preset,
        rate: FrameRate,
        script: Vec<Segment>,
    ) -> HostVideoThread {
        let epoch = clock.epoch_now();
        let video = HostVideo::new(
            &host_config(preset, rate),
            epoch,
            Box::new(FakeEncoders::default()),
            clock.now(),
        );
        let source = SyntheticSource::new(Arc::clone(&clock), epoch, script, output_for(preset));
        HostVideoThread::spawn(video, Box::new(source), clock).unwrap()
    }

    /// Waits for the next frame, collecting the events before it.
    fn next_frame(thread: &HostVideoThread, before: &mut Vec<VideoEvent>) -> EncodedVideo {
        loop {
            match thread.events().recv_timeout(WAIT).expect("an event") {
                VideoEvent::Frame(f) => return f,
                other => before.push(other),
            }
        }
    }

    /// Stops a thread that runs on a manual clock: it sees the stop at its
    /// next tick, so move the time once, by a period, and wait. (Moving it
    /// on and on would make the synthetic source draw a frame for every
    /// poll.)
    fn stop(thread: HostVideoThread, clock: &ManualClock, period: Duration) -> ThreadResult {
        thread.send(VideoCommand::Stop);
        clock.advance(period);
        let give_up = Instant::now() + WAIT;
        while !thread.is_finished() {
            assert!(Instant::now() < give_up, "the thread did not stop");
            while thread.events().try_recv().is_ok() {}
            std::thread::yield_now();
        }
        thread.stop()
    }

    #[test]
    fn the_thread_encodes_one_frame_per_tick_of_the_clock() {
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let thread = spawn_on(shared, Preset::Native, FrameRate::Fps30, script);
        let period = Duration::from_nanos(33_333_334);
        let mut other = Vec::new();
        let mut keyframes = Vec::new();
        for n in 0..30u64 {
            if n > 0 {
                clock.advance(period);
            }
            if n == 10 {
                thread.send(VideoCommand::RequestKeyframe);
            }
            let f = next_frame(&thread, &mut other);
            assert_eq!(f.tick, n, "one frame per tick, none early");
            if f.keyframe {
                keyframes.push(n);
            }
        }
        assert_eq!(
            keyframes,
            vec![0, 15],
            "the request is served after the spacing"
        );
        assert!(matches!(other[..], [VideoEvent::Config(_)]), "{other:?}");
        let stats = stop(thread, &clock, period).unwrap();
        assert!(stats.frames >= 30);
    }

    #[test]
    fn a_bitrate_command_reaches_the_encoder_and_the_snapshot() {
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let thread = spawn_on(shared, Preset::Native, FrameRate::Fps30, script);
        let period = Duration::from_nanos(33_333_334);
        let mut other = Vec::new();
        next_frame(&thread, &mut other);
        thread.send(VideoCommand::SetBitrate(Some(9_000_000)));
        // The snapshot is taken before each tick, after the commands.
        for _ in 0..2 {
            clock.advance(period);
            next_frame(&thread, &mut other);
        }
        let snap = thread.snapshot();
        assert_eq!(snap.bitrate_bps, 9_000_000);
        assert_eq!(snap.video.bitrate_changes, 1);
        assert!(snap.video.frames >= 2);
        assert_eq!(snap.pacer.ticks, snap.video.frames);
        // The thread may have ticked again since: compare what holds.
        assert_eq!(
            thread.shared_snapshot().lock().unwrap().bitrate_bps,
            9_000_000
        );
        stop(thread, &clock, period).unwrap();
    }

    #[test]
    fn a_request_made_while_the_thread_sleeps_is_served_at_the_next_tick() {
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let thread = spawn_on(shared, Preset::Native, FrameRate::Fps30, script);
        let period = Duration::from_nanos(33_333_334);
        let mut other = Vec::new();
        // Tick 0 is the stream's IDR; go past the 500 ms spacing.
        for n in 0..=20u64 {
            if n > 0 {
                clock.advance(period);
            }
            assert_eq!(next_frame(&thread, &mut other).tick, n);
        }
        // The thread is asleep, waiting for tick 21, when the request comes.
        let give_up = Instant::now() + WAIT;
        while clock.sleepers() == 0 {
            assert!(Instant::now() < give_up, "the thread never slept");
            std::thread::yield_now();
        }
        thread.send(VideoCommand::RequestKeyframe);
        clock.advance(period);
        let f = next_frame(&thread, &mut other);
        assert_eq!((f.tick, f.keyframe), (21, true), "served at the next tick");
        stop(thread, &clock, period).unwrap();
    }

    /// Moves the time by `step` until the thread sends a frame, and returns
    /// the events up to and including it. Unlike a fixed number of steps,
    /// this does not depend on when the thread applies a command.
    fn advance_until_frame(
        thread: &HostVideoThread,
        clock: &ManualClock,
        step: Duration,
    ) -> Vec<VideoEvent> {
        let give_up = Instant::now() + WAIT;
        let mut events = Vec::new();
        loop {
            assert!(Instant::now() < give_up, "no frame came");
            match thread.events().recv_timeout(Duration::from_millis(10)) {
                Ok(e @ VideoEvent::Frame(_)) => {
                    events.push(e);
                    return events;
                }
                Ok(e) => events.push(e),
                Err(_) => clock.advance(step),
            }
        }
    }

    #[test]
    fn a_profile_command_changes_the_cadence() {
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
        let thread = spawn_on(shared, Preset::P1080, FrameRate::Fps30, script);
        let step = Duration::from_millis(4);
        let mut events = advance_until_frame(&thread, &clock, step);
        thread.send(VideoCommand::SetProfile(Preset::P720, FrameRate::Fps60));
        for _ in 0..8 {
            events.extend(advance_until_frame(&thread, &clock, step));
        }
        let configs: Vec<(u16, FrameRate)> = events
            .iter()
            .filter_map(|e| match e {
                VideoEvent::Config(c) => Some((c.width, c.frame_rate)),
                _ => None,
            })
            .collect();
        assert_eq!(
            configs,
            vec![(1920, FrameRate::Fps30), (1280, FrameRate::Fps60)]
        );
        let ts: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                VideoEvent::Frame(f) => Some(f.timestamp_us),
                _ => None,
            })
            .collect();
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "{ts:?}");
        // From the 60 fps stream on, every frame is on the 60 fps grid.
        let switch = events
            .iter()
            .rposition(|e| matches!(e, VideoEvent::Config(_)))
            .unwrap();
        let after: Vec<u64> = events[switch..]
            .iter()
            .filter_map(|e| match e {
                VideoEvent::Frame(f) => Some(f.timestamp_us),
                _ => None,
            })
            .collect();
        assert!(after.len() >= 5, "{after:?}");
        for t in after {
            let index = (t * 60 + 500_000) / 1_000_000;
            assert_eq!(index * 1_000_000 / 60, t, "{t} is not a 60 fps tick");
        }
        stop(thread, &clock, Duration::from_millis(17)).unwrap();
    }

    #[test]
    fn a_thread_that_cannot_reach_its_tick_does_not_hang_the_stop() {
        // On a manual clock nobody moves, the thread sleeps until its next
        // tick forever; stopping gives up instead of waiting with it.
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let script = vec![Segment::still(Duration::ZERO, r(320, 192))];
        let thread = spawn_on(shared, Preset::Native, FrameRate::Fps30, script);
        let mut before = Vec::new();
        next_frame(&thread, &mut before);
        // Wait until it sleeps; before that it would see the stop and end.
        let give_up = Instant::now() + WAIT;
        while clock.sleepers() == 0 {
            assert!(Instant::now() < give_up, "the thread never slept");
            std::thread::yield_now();
        }
        let started = Instant::now();
        let result = thread.stop_within(Duration::from_millis(100));
        assert!(
            matches!(result, Err(ThreadError::DidNotStop(_))),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        // Let the detached thread see its stop and end.
        clock.advance(Duration::from_millis(40));
    }

    #[test]
    fn a_capture_that_ends_stops_the_thread_with_its_error() {
        struct Gone;
        impl VideoSource for Gone {
            fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
                Err(CaptureError::Closed)
            }
            fn set_output(&mut self, _output: OutputSize) {}
        }
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let video = HostVideo::new(
            &host_config(Preset::P720, FrameRate::Fps30),
            clock.epoch_now(),
            Box::new(FakeEncoders::default()),
            clock.now(),
        );
        let thread = HostVideoThread::spawn(video, Box::new(Gone), shared).unwrap();
        let give_up = Instant::now() + WAIT;
        while !thread.is_finished() {
            assert!(Instant::now() < give_up);
            std::thread::yield_now();
        }
        assert!(matches!(
            thread.stop(),
            Err(ThreadError::Capture(CaptureError::Closed))
        ));
    }

    #[test]
    fn the_source_learns_the_frame_rate_at_start_and_on_a_change() {
        struct Rates(Arc<Mutex<Vec<FrameRate>>>);
        impl VideoSource for Rates {
            fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
                Ok(None)
            }
            fn set_output(&mut self, _output: OutputSize) {}
            fn set_frame_rate(&mut self, rate: FrameRate) {
                self.0.lock().unwrap().push(rate);
            }
        }
        let rates = Arc::new(Mutex::new(Vec::new()));
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let video = HostVideo::new(
            &host_config(Preset::P720, FrameRate::Fps30),
            clock.epoch_now(),
            Box::new(FakeEncoders::default()),
            clock.now(),
        );
        let source = Box::new(Rates(Arc::clone(&rates)));
        let thread = HostVideoThread::spawn(video, source, shared).unwrap();
        // A preset change alone does not repeat the rate.
        thread.send(VideoCommand::SetProfile(Preset::P1080, FrameRate::Fps30));
        thread.send(VideoCommand::SetProfile(Preset::P1080, FrameRate::Fps60));
        let give_up = Instant::now() + WAIT;
        while rates.lock().unwrap().len() < 2 {
            assert!(Instant::now() < give_up, "{:?}", rates.lock().unwrap());
            clock.advance(Duration::from_millis(40));
            std::thread::yield_now();
        }
        drop(thread);
        assert_eq!(
            *rates.lock().unwrap(),
            vec![FrameRate::Fps30, FrameRate::Fps60]
        );
    }

    #[test]
    fn on_the_system_clock_frames_flow_and_drop_stops_the_thread() {
        let shared: SharedClock = Arc::new(SystemClock);
        let script = vec![Segment::still(Duration::ZERO, r(320, 192))];
        let thread = spawn_on(shared, Preset::Native, FrameRate::Fps30, script);
        let mut other = Vec::new();
        let first = next_frame(&thread, &mut other);
        let second = next_frame(&thread, &mut other);
        // A busy machine may skip a tick; the order is what counts here.
        assert!(second.tick > first.tick);
        let started = Instant::now();
        drop(thread);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "joined within a frame or so"
        );
    }
}
