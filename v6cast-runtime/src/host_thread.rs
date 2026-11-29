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
//! * A command is seen at the next tick: on the system clock within one frame
//!   period; on a [`ManualClock`](crate::ManualClock) once the test advances
//!   the time to that tick.
//! * The thread ends on [`VideoCommand::Stop`], when the handle or the event
//!   receiver is dropped, or when the capture ends with an error, which
//!   [`HostVideoThread::stop`] returns. Dropping the handle stops and joins
//!   the thread. On a manual clock the thread only sees the stop at its next
//!   tick, so a test advances the time until [`HostVideoThread::is_finished`]
//!   before stopping or dropping it.

use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread::JoinHandle;

use v6cast_media::capture::CaptureError;
use v6cast_media::{FrameRate, Preset};

use crate::clock::SharedClock;
use crate::host_video::{HostVideo, HostVideoStats, VideoEvent};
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
    Stop,
}

/// How the pipeline thread ended.
pub type ThreadResult = Result<HostVideoStats, CaptureError>;

/// A running host video pipeline. See the module docs.
pub struct HostVideoThread {
    commands: Sender<VideoCommand>,
    events: Receiver<VideoEvent>,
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
        let thread = std::thread::Builder::new()
            .name("v6cast-host-video".into())
            .spawn(move || run(video, source, clock, command_rx, event_tx))?;
        Ok(Self {
            commands,
            events,
            thread: Some(thread),
        })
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

    /// Stops the thread, waits for it and returns how it ended.
    pub fn stop(mut self) -> ThreadResult {
        self.finish()
    }

    fn finish(&mut self) -> ThreadResult {
        let _ = self.commands.send(VideoCommand::Stop);
        // Unblock a thread waiting to send an event.
        while self.events.try_recv().is_ok() {}
        let Some(thread) = self.thread.take() else {
            return Ok(HostVideoStats::default());
        };
        loop {
            if thread.is_finished() {
                break;
            }
            // Keep the channel drained while it reaches its next tick.
            while self.events.try_recv().is_ok() {}
            std::thread::yield_now();
        }
        thread
            .join()
            .unwrap_or_else(|_| Err(CaptureError::PipeWire("host video thread panicked".into())))
    }
}

impl Drop for HostVideoThread {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.finish();
        }
    }
}

fn run(
    mut video: HostVideo,
    mut source: Box<dyn VideoSource>,
    clock: SharedClock,
    commands: Receiver<VideoCommand>,
    events: SyncSender<VideoEvent>,
) -> ThreadResult {
    loop {
        loop {
            match commands.try_recv() {
                Ok(VideoCommand::RequestKeyframe) => video.request_keyframe(),
                Ok(VideoCommand::SetProfile(preset, rate)) => {
                    video.set_profile(preset, rate, source.as_mut(), clock.now());
                }
                Ok(VideoCommand::Stop) | Err(TryRecvError::Disconnected) => {
                    return Ok(video.stats());
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        clock.sleep_until(video.next_tick_at());
        video.poll_source(source.as_mut())?;
        for event in video.tick(clock.now()) {
            if events.send(event).is_err() {
                return Ok(video.stats());
            }
        }
    }
}
