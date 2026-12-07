//! PipeWire side of audio playback: one output stream, which PipeWire links
//! to the default sink, on its own thread and main loop. The process
//! callback asks the source for exactly the frames PipeWire requests, after
//! telling it the stream's delay to the device.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use pipewire as pw;
use pw::properties::properties;
use pw::spa;

use super::linux::format_pod;
use super::playback::PlayoutSource;
use super::{AudioError, CHANNELS, SAMPLE_RATE};

fn pw_err(e: pw::Error) -> AudioError {
    AudioError::PipeWire(e.to_string())
}

/// Bytes of one interleaved stereo float frame.
const STRIDE: usize = CHANNELS as usize * 4;
/// The latency asked for: 10 ms periods. PipeWire may pick another.
const LATENCY: &str = "480/48000";

pub(crate) struct PlaybackSession {
    stop: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl PlaybackSession {
    pub(crate) fn start(source: Box<dyn PlayoutSource>) -> Result<Self, AudioError> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("v6cast-playback".into())
            .spawn(move || {
                if let Err(e) = run(source, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| AudioError::PipeWire(e.to_string()))?;
        let stop = match ready_rx.recv() {
            Ok(Ok(stop)) => stop,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(AudioError::PipeWire("playback thread ended".into()));
            }
        };
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct State {
    source: Box<dyn PlayoutSource>,
    /// Samples for one callback, kept between callbacks.
    scratch: Vec<f32>,
}

/// How long until the next sample written is heard: the stream's delay to
/// the device (all filters on the path) plus what is still queued in it.
fn delay(time: &pw::stream::Time) -> Option<Duration> {
    let rate = time.rate();
    if rate.denom == 0 {
        return None;
    }
    let device = time.delay().max(0) as f64 * f64::from(rate.num) / f64::from(rate.denom);
    let queued = (time.queued() as usize / STRIDE) as f64 / f64::from(SAMPLE_RATE);
    Some(Duration::from_secs_f64(device + queued))
}

type Ready = Result<pw::channel::Sender<()>, AudioError>;

fn run(source: Box<dyn PlayoutSource>, ready: &mpsc::Sender<Ready>) -> Result<(), AudioError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(pw_err)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(pw_err)?;
    let core = context.connect_rc(None).map_err(pw_err)?;
    let format = format_pod()?;
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Movie",
        *pw::keys::NODE_NAME => "v6cast-playback",
        *pw::keys::NODE_LATENCY => LATENCY,
        *pw::keys::APP_NAME => "v6cast",
    };
    let stream =
        pw::stream::StreamRc::new(core.clone(), "v6cast-playback", props).map_err(pw_err)?;
    let state = State {
        source,
        scratch: Vec::new(),
    };
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .process(|stream, state| {
            if let Some(delay) = stream.time().ok().and_then(|t| delay(&t)) {
                state.source.heard_after(delay);
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let frames = {
                let Some(bytes) = data.data() else { return };
                let room = bytes.len() / STRIDE;
                let frames = if requested > 0 {
                    room.min(requested)
                } else {
                    room
                };
                let samples = frames * CHANNELS as usize;
                if state.scratch.len() < samples {
                    state.scratch.resize(samples, 0.0);
                }
                let out = &mut state.scratch[..samples];
                state.source.fill(out);
                for (dst, s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(out.iter()) {
                    dst.copy_from_slice(&s.to_le_bytes());
                }
                frames
            };
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = STRIDE as i32;
            *chunk.size_mut() = (frames * STRIDE) as u32;
        })
        .register()
        .map_err(pw_err)?;
    let mut params =
        [spa::pod::Pod::from_bytes(&format)
            .ok_or(AudioError::PipeWire("bad format pod".into()))?];
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(pw_err)?;

    let (stop_tx, stop_rx) = pw::channel::channel::<()>();
    let quit = mainloop.clone();
    let _stop = stop_rx.attach(mainloop.loop_(), move |()| quit.quit());
    ready
        .send(Ok(stop_tx))
        .map_err(|_| AudioError::PipeWire("caller went away".into()))?;
    mainloop.run();
    drop(stream);
    Ok(())
}
