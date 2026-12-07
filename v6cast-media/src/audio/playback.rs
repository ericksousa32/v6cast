//! Audio playback on the default output device.
//!
//! An [`AudioPlayer`] opens an output stream (PipeWire on Linux with the
//! `pipewire` feature, WASAPI shared mode on Windows) and, from the
//! device's own thread, pulls 48 kHz interleaved stereo float samples
//! ([`SAMPLE_RATE`](super::SAMPLE_RATE), [`CHANNELS`](super::CHANNELS)) from
//! a [`PlayoutSource`] whenever the device wants more. The system converts
//! them to the device's format. The source decides what to play: it must
//! answer at once, with silence when it has nothing. Before each fill the
//! backend tells it, when it can, how long until that fill is heard
//! ([`PlayoutSource::heard_after`]).
//!
//! The stream follows no device change: it plays on the device that was the
//! default when it opened. On Windows a stream whose device goes away is
//! opened again on the new default.

use std::time::Duration;

use super::AudioError;

/// What a player plays. Called on the device's thread, often real-time:
/// no blocking, no long work.
pub trait PlayoutSource: Send + 'static {
    /// Fills `out` (interleaved stereo, an even length) with the next
    /// samples.
    fn fill(&mut self, out: &mut [f32]);

    /// Called right before [`fill`](Self::fill) by a backend that knows it:
    /// how long until the first sample of that fill is heard (the samples
    /// already queued in the stream plus the device's own latency).
    fn heard_after(&mut self, delay: Duration) {
        let _ = delay;
    }
}

/// A running output stream. Dropping it stops the stream.
pub struct AudioPlayer {
    #[cfg(any(windows, all(target_os = "linux", feature = "pipewire")))]
    _session: Session,
    backend: &'static str,
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
use super::linux_play::PlaybackSession as Session;
#[cfg(windows)]
use super::win_play::PlaybackSession as Session;

impl std::fmt::Debug for AudioPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPlayer")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl AudioPlayer {
    /// Opens the default output device and starts pulling from `source`.
    /// Returns once the stream runs, or with the reason it could not open
    /// ([`AudioError::Unsupported`] without a backend in this build).
    pub fn start(source: Box<dyn PlayoutSource>) -> Result<Self, AudioError> {
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            Ok(Self {
                _session: Session::start(source)?,
                backend: "PipeWire",
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                _session: Session::start(source)?,
                backend: "WASAPI",
            })
        }
        #[cfg(not(any(windows, all(target_os = "linux", feature = "pipewire"))))]
        {
            let _ = source;
            Err(AudioError::Unsupported)
        }
    }

    /// The audio system playing the stream (`PipeWire`, `WASAPI`).
    pub fn backend(&self) -> &'static str {
        self.backend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Quiet;

    impl PlayoutSource for Quiet {
        fn fill(&mut self, out: &mut [f32]) {
            out.fill(0.0);
        }
    }

    /// CI machines have no sound device: opening must fail cleanly or
    /// work, never panic or hang.
    #[test]
    fn a_player_opens_or_fails_cleanly() {
        match AudioPlayer::start(Box::new(Quiet)) {
            Ok(player) => {
                assert!(!player.backend().is_empty());
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => eprintln!("no playback here: {e}"),
        }
    }
}
