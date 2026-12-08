//! The preview before the start (Windows): a real capture of the picked
//! source, small and slow, whose frames reach the window as the live
//! preview's do ([`Wake::Preview`], tagged with a number of their own).
//!
//! It shows what the viewers will get, cursor included. A window is
//! captured with Windows Graphics Capture, so Windows 10 draws its yellow
//! border around it while the preview runs; Windows 11 is asked for none.
//! A monitor goes through Desktop Duplication, which draws nothing.
//!
//! The capture is opened and closed on its own thread. Two captures of the
//! same monitor may clash, so a new capture (another preview, or the
//! session's) first waits for the last one to be closed ([`Closing`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use v6cast_media::capture::{CaptureError, CaptureRequest, ScreenCapture};
use v6cast_media::{FrameRate, Preset};
use v6cast_runtime::source::output_for;

use crate::share::{Choice, PREVIEW_EVERY};
use crate::watch::{Notify, Wake};

/// How long a pick must stay before its preview opens: clicking through
/// the list does not open a capture for each row.
pub const SETTLE: Duration = Duration::from_millis(250);
/// The size the preview is captured at: the smallest preset.
const SIZE: Preset = Preset::P720;
/// How long the thread waits for a frame before looking at the stop flag.
const WAIT: Duration = Duration::from_millis(100);
/// How long a preview that could not open, or ended, waits before it is
/// tried again (the shared monitor may still be held by a session that is
/// stopping).
pub const RETRY: Duration = Duration::from_secs(2);

/// The thread of a preview being closed. Waited on, on another thread,
/// before the next capture opens.
pub type Closing = JoinHandle<()>;

/// A preview capture running on its own thread.
pub struct SetupPreview {
    pub choice: Choice,
    pub generation: u64,
    /// A picture of it reached the window.
    pub showing: bool,
    pub opened_at: Instant,
    stop: Arc<AtomicBool>,
    /// The capture could not open, or ended.
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SetupPreview {
    /// Opens a capture of `choice` once `after` (the last capture) is
    /// closed, and sends its frames as preview number `generation`.
    pub fn start(choice: Choice, generation: u64, notify: Notify, after: Option<Closing>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let (thread_stop, thread_ended) = (Arc::clone(&stop), Arc::clone(&ended));
        let thread = std::thread::Builder::new()
            .name("v6cast-setup-preview".into())
            .spawn(move || {
                if let Some(after) = after {
                    let _ = after.join();
                }
                run(choice, generation, &notify, &thread_stop);
                thread_ended.store(true, Ordering::Relaxed);
                notify(Wake::Redraw);
            })
            .ok();
        if thread.is_none() {
            ended.store(true, Ordering::Relaxed);
        }
        Self {
            choice,
            generation,
            showing: false,
            opened_at: Instant::now(),
            stop,
            ended,
            thread,
        }
    }

    /// One with no thread, for tests.
    #[cfg(test)]
    pub(crate) fn idle(choice: Choice, generation: u64, ended: bool, opened_at: Instant) -> Self {
        Self {
            choice,
            generation,
            showing: false,
            opened_at,
            stop: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(AtomicBool::new(ended)),
            thread: None,
        }
    }

    /// The capture could not open, or ended (the screen shows the drawing).
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// Stops it. The thread closes the capture by itself; it is handed back
    /// to be waited on before the next capture opens.
    pub fn stop(mut self) -> Option<Closing> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take()
    }
}

impl Drop for SetupPreview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(choice: Choice, generation: u64, notify: &Notify, stop: &AtomicBool) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let mut request = CaptureRequest::new(choice.kind, output_for(SIZE));
    request.source_id = choice.id;
    let capture = match ScreenCapture::start(request) {
        Ok(capture) => capture,
        Err(e) => {
            // The screen keeps its drawing.
            crate::log_error("opening the preview", &e);
            return;
        }
    };
    // Windows sends a frame for each pointer move: convert no more than
    // the preview could use.
    capture.set_max_rate(Some(FrameRate::Fps30));
    let mut last: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        match capture.recv_timeout(WAIT) {
            Ok(captured) => {
                let now = Instant::now();
                if last.is_none_or(|at| now.saturating_duration_since(at) >= PREVIEW_EVERY) {
                    last = Some(now);
                    notify(Wake::Preview(generation, captured.frame));
                }
            }
            Err(CaptureError::Timeout) => {}
            Err(e) => {
                // The window closed: the list drops it soon after.
                crate::log_error("the preview ended", &e);
                break;
            }
        }
    }
}

/// Whether the preview should run, and for what: the share screen is on
/// view, before the start, with a listed source picked that can send
/// pictures (not a minimized window).
pub fn wanted(
    on_view: bool,
    setup: bool,
    picked: Option<&v6cast_media::capture::SourceEntry>,
) -> bool {
    on_view && setup && picked.is_some_and(|entry| !entry.minimized)
}

/// What to do with the preview this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Leave it as it is.
    Keep,
    /// Stop the one running (if any); open none.
    Close,
    /// Wait: the pick has not settled yet. Look again after the time.
    Wait(Duration),
    /// Close the one running (if any) and open one for the pick.
    Open,
}

/// Decides the preview's next step. `running`: the choice the current
/// preview shows; `target`: the one wanted (`None`: none);
/// `since`: when `target` was first wanted.
pub fn step(running: Option<Choice>, target: Option<Choice>, since: Instant, now: Instant) -> Step {
    match (running, target) {
        (r, t) if r == t => Step::Keep,
        (_, None) => Step::Close,
        (_, Some(_)) => {
            let waited = now.saturating_duration_since(since);
            if waited >= SETTLE {
                Step::Open
            } else {
                Step::Wait(SETTLE - waited)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use v6cast_media::capture::{CaptureSource, SourceEntry, SourceId};

    fn choice(id: u64) -> Choice {
        Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(id)),
        }
    }

    #[test]
    fn a_pick_opens_once_it_settles() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(step(None, None, t0, t0), Step::Keep);
        assert_eq!(step(None, Some(choice(1)), t0, t0), Step::Wait(SETTLE));
        assert_eq!(
            step(None, Some(choice(1)), t0, t0 + ms(100)),
            Step::Wait(SETTLE - ms(100))
        );
        assert_eq!(step(None, Some(choice(1)), t0, t0 + SETTLE), Step::Open);
        assert_eq!(step(Some(choice(1)), Some(choice(1)), t0, t0), Step::Keep);
        assert_eq!(
            step(Some(choice(1)), Some(choice(2)), t0, t0 + SETTLE),
            Step::Open
        );
        assert_eq!(step(Some(choice(1)), None, t0, t0), Step::Close);
    }

    #[test]
    fn only_a_source_that_sends_is_previewed() {
        let mut entry = SourceEntry {
            id: SourceId(1),
            kind: CaptureSource::Window,
            name: "Notes".into(),
            model: None,
            size: None,
            primary: false,
            minimized: false,
        };
        assert!(wanted(true, true, Some(&entry)));
        assert!(!wanted(false, true, Some(&entry)), "another screen");
        assert!(!wanted(true, false, Some(&entry)), "sharing");
        assert!(!wanted(true, true, None), "the dialog (Linux)");
        entry.minimized = true;
        assert!(!wanted(true, true, Some(&entry)), "minimized");
    }
}
