//! The application's sound effects: one when this computer starts sharing,
//! one when someone joins a session (this computer included), one when
//! someone leaves it or it ends.
//!
//! The sounds are Ogg Opus files built into the program, loudness-matched
//! (-23.7 LUFS) and short. A thread of their own decodes them on the first
//! cue, opens the default output when there is something to play and closes
//! it after a few quiet seconds, so the program holds no audio device while
//! nothing sounds. Without an output (none in this build, or none that
//! opens) the cues pass in silence.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use v6cast_media::audio::ogg::decode_ogg_opus;
use v6cast_media::audio::playback::{AudioPlayer, PlayoutSource};

/// What happened, as a sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cue {
    /// This computer started sharing.
    Started,
    /// Someone joined: a viewer of this computer's share, another viewer of
    /// the host being watched, or this computer joining one.
    Joined,
    /// Someone left, or the session ended: this computer stopped sharing or
    /// watching, a viewer left, or the host being watched stopped.
    Left,
}

impl Cue {
    fn file(self) -> &'static [u8] {
        match self {
            Cue::Started => include_bytes!("../assets/sounds/start.opus"),
            Cue::Joined => include_bytes!("../assets/sounds/join.opus"),
            Cue::Left => include_bytes!("../assets/sounds/leave.opus"),
        }
    }
}

/// The output closes after this long with nothing to play.
const CLOSE_AFTER: Duration = Duration::from_secs(5);
/// Sounds at once; more are dropped (a crowd joining at once).
const MAX_VOICES: usize = 4;

/// Plays the cues. Cheap to make: the thread starts on the first cue.
pub struct Sounds {
    shared: Arc<Shared>,
    thread: Option<Sender<Cue>>,
}

struct Shared {
    voices: Mutex<Vec<Voice>>,
    /// Cues sent and not yet playing (or dropped).
    pending: AtomicUsize,
}

struct Voice {
    samples: Arc<[f32]>,
    at: usize,
}

impl Default for Sounds {
    fn default() -> Self {
        Self::new()
    }
}

impl Sounds {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                voices: Mutex::new(Vec::new()),
                pending: AtomicUsize::new(0),
            }),
            thread: None,
        }
    }

    /// Plays `cue` over whatever else sounds. Does not wait.
    pub fn play(&mut self, cue: Cue) {
        let thread = self.thread.get_or_insert_with(|| spawn(&self.shared));
        self.shared.pending.fetch_add(1, Ordering::SeqCst);
        if thread.send(cue).is_err() {
            self.shared.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Waits until every cue played, `limit` at most: as the program
    /// closes, so its last sound is heard.
    pub fn wait_quiet(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline && self.busy() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn busy(&self) -> bool {
        self.shared.pending.load(Ordering::SeqCst) > 0 || !lock(&self.shared.voices).is_empty()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn spawn(shared: &Arc<Shared>) -> Sender<Cue> {
    let (tx, rx) = mpsc::channel::<Cue>();
    let shared = Arc::clone(shared);
    let started = std::thread::Builder::new()
        .name("v6cast-sounds".into())
        .spawn(move || {
            let mut clips = Clips::default();
            let mut player: Option<AudioPlayer> = None;
            let mut quiet_since = Instant::now();
            loop {
                let cue = if player.is_some() {
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(cue) => Some(cue),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    match rx.recv() {
                        Ok(cue) => Some(cue),
                        Err(_) => return,
                    }
                };
                let Some(cue) = cue else {
                    if !lock(&shared.voices).is_empty() {
                        quiet_since = Instant::now();
                    } else if quiet_since.elapsed() >= CLOSE_AFTER {
                        player = None;
                    }
                    continue;
                };
                if let Some(samples) = clips.get(cue) {
                    if player.is_none() {
                        match AudioPlayer::start(Box::new(Mixer(Arc::clone(&shared)))) {
                            Ok(opened) => player = Some(opened),
                            Err(e) => clips.no_output(&e),
                        }
                    }
                    if player.is_some() {
                        let mut voices = lock(&shared.voices);
                        if voices.len() < MAX_VOICES {
                            voices.push(Voice { samples, at: 0 });
                        }
                    }
                }
                quiet_since = Instant::now();
                shared.pending.fetch_sub(1, Ordering::SeqCst);
            }
        });
    if let Err(e) = started {
        crate::log_error("the sounds did not start", &e);
    }
    tx
}

/// The decoded sounds, each decoded on its first cue.
#[derive(Default)]
struct Clips {
    decoded: Vec<(Cue, Option<Arc<[f32]>>)>,
    /// Said once that no output opened.
    told: bool,
}

impl Clips {
    fn get(&mut self, cue: Cue) -> Option<Arc<[f32]>> {
        if let Some((_, clip)) = self.decoded.iter().find(|(c, _)| *c == cue) {
            return clip.clone();
        }
        let clip = match decode_ogg_opus(cue.file()) {
            Ok(samples) => Some(Arc::from(samples)),
            Err(e) => {
                crate::log_error("a sound did not decode", &e);
                None
            }
        };
        self.decoded.push((cue, clip.clone()));
        clip
    }

    fn no_output(&mut self, error: &dyn std::fmt::Display) {
        if !std::mem::replace(&mut self.told, true) {
            crate::log_error("the sounds have no output", error);
        }
    }
}

/// Sums the sounds playing, on the output's thread.
struct Mixer(Arc<Shared>);

impl PlayoutSource for Mixer {
    fn fill(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        // Never wait on the output's thread: a busy lock is a moment of
        // silence.
        let Ok(mut voices) = self.0.voices.try_lock() else {
            return;
        };
        mix(&mut voices, out);
    }
}

/// Adds every voice into `out` (silence to start with) and drops those
/// that ended.
fn mix(voices: &mut Vec<Voice>, out: &mut [f32]) {
    for voice in voices.iter_mut() {
        let left = &voice.samples[voice.at.min(voice.samples.len())..];
        let n = left.len().min(out.len());
        for (o, s) in out.iter_mut().zip(&left[..n]) {
            *o += s;
        }
        voice.at += n;
    }
    voices.retain(|v| v.at < v.samples.len());
    for o in out.iter_mut() {
        *o = o.clamp(-1.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sound_decodes_short_and_audible() {
        for cue in [Cue::Started, Cue::Joined, Cue::Left] {
            let samples = decode_ogg_opus(cue.file()).unwrap();
            let seconds = samples.len() as f64 / 2.0 / 48_000.0;
            assert!((0.3..1.5).contains(&seconds), "{cue:?}: {seconds} s");
            let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((0.1..1.0).contains(&peak), "{cue:?}: peak {peak}");
        }
    }

    fn voice(samples: &[f32]) -> Voice {
        Voice {
            samples: Arc::from(samples),
            at: 0,
        }
    }

    #[test]
    fn voices_are_summed_and_dropped_once_played() {
        let mut voices = vec![voice(&[0.25; 4]), voice(&[0.5; 8])];
        let mut out = [0.0; 6];
        mix(&mut voices, &mut out);
        assert_eq!(out, [0.75, 0.75, 0.75, 0.75, 0.5, 0.5]);
        assert_eq!(voices.len(), 1, "the short one ended");
        let mut out = [0.0; 6];
        mix(&mut voices, &mut out);
        assert_eq!(out, [0.5, 0.5, 0.0, 0.0, 0.0, 0.0]);
        assert!(voices.is_empty());
    }

    #[test]
    fn a_loud_sum_is_clipped() {
        let mut voices = vec![voice(&[0.8; 2]), voice(&[0.8; 2])];
        let mut out = [0.0; 2];
        mix(&mut voices, &mut out);
        assert_eq!(out, [1.0, 1.0]);
    }

    #[test]
    fn waiting_with_nothing_to_play_returns_at_once() {
        let sounds = Sounds::new();
        let at = Instant::now();
        sounds.wait_quiet(Duration::from_secs(2));
        assert!(at.elapsed() < Duration::from_millis(100));
    }
}
