//! WASAPI side of audio playback: a shared-mode render stream on the default
//! output device, fed from one thread whenever Windows signals room in the
//! buffer (every 10 ms at the latest). Before each fill the source is told
//! the frames still waiting in the buffer plus the stream's latency.
//!
//! It asks Windows for 48 kHz stereo 32-bit float with
//! `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`, so Windows converts to the device's
//! format; if that is refused, the device's own format is taken when it is
//! 48 kHz float, the stereo samples going to its first two channels. When
//! the device goes away (headphones unplugged), the stream is opened again
//! on the new default device.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::WaitForSingleObject;

use super::playback::PlayoutSource;
use super::win::{
    mix_layout, wanted_format, wasapi, ComThread, Event, Layout, CONVERT_FLAGS, POLL, REOPEN,
};
use super::{AudioError, CHANNELS, SAMPLE_RATE};

/// The stream's buffer, in 100 ns units: 20 ms, refilled every 10 ms.
const BUFFER_100NS: i64 = 200_000;

pub(crate) struct PlaybackSession {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PlaybackSession {
    pub(crate) fn start(source: Box<dyn PlayoutSource>) -> Result<Self, AudioError> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("v6cast-playback".into())
            .spawn(move || run(source, &ready_tx, &thread_stop))
            .map_err(|e| AudioError::Wasapi(e.to_string()))?;
        let mut session = Self {
            stop,
            thread: Some(thread),
        };
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(session),
            Ok(Err(e)) => {
                session.shut_down();
                Err(e)
            }
            Err(_) => {
                session.shut_down();
                Err(AudioError::Wasapi("the playback thread ended".into()))
            }
        }
    }

    fn shut_down(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        self.shut_down();
    }
}

fn run(
    mut source: Box<dyn PlayoutSource>,
    ready: &mpsc::Sender<Result<(), AudioError>>,
    stop: &AtomicBool,
) {
    let _com = ComThread::init();
    let mut stream = match RenderStream::open(&mut *source) {
        Ok(stream) => stream,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    tracing::info!(
        "audio playback: {} channels, {} ms buffer",
        stream.layout.channels,
        BUFFER_100NS / 10_000
    );
    while !stop.load(Ordering::Relaxed) {
        stream.wait();
        if let Err(e) = stream.feed(&mut *source) {
            tracing::warn!("audio playback stopped ({e}); opening it again");
            drop(stream);
            stream = loop {
                std::thread::sleep(REOPEN);
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match RenderStream::open(&mut *source) {
                    Ok(stream) => break stream,
                    Err(e) => tracing::debug!("audio playback not back yet: {e}"),
                }
            };
        }
    }
}

/// An open render stream.
struct RenderStream {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: Event,
    layout: Layout,
    /// Frames the buffer holds.
    size: u32,
    /// The stream's latency after the buffer (the audio engine's).
    latency: Duration,
    /// Stereo samples for a device with another layout.
    scratch: Vec<f32>,
}

impl RenderStream {
    /// Opens the stream, fills its buffer from `source` and starts it.
    fn open(source: &mut dyn PlayoutSource) -> Result<Self, AudioError> {
        let event = Event::new()?;
        let (client, layout) = open_default()?;
        // SAFETY: COM calls on an initialized client; the event outlives the
        // stream (it is dropped after the client in `RenderStream`).
        let (render, size, latency) = unsafe {
            client
                .SetEventHandle(event.0)
                .map_err(|e| wasapi("SetEventHandle", &e))?;
            let size = client
                .GetBufferSize()
                .map_err(|e| wasapi("GetBufferSize", &e))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| wasapi("GetService(IAudioRenderClient)", &e))?;
            // In 100 ns units; unknown counts as none.
            let latency = client.GetStreamLatency().unwrap_or(0).max(0);
            (render, size, Duration::from_nanos(latency as u64 * 100))
        };
        let mut stream = Self {
            client,
            render,
            event,
            layout,
            size,
            latency,
            scratch: Vec::new(),
        };
        // A full buffer before the start, as Windows asks.
        stream.feed(source)?;
        // SAFETY: COM call on an initialized client.
        unsafe { stream.client.Start() }.map_err(|e| wasapi("Start", &e))?;
        Ok(stream)
    }

    /// Waits until Windows signals room, or [`POLL`] at most.
    fn wait(&self) {
        // SAFETY: a valid event handle.
        let _ = unsafe { WaitForSingleObject(self.event.0, POLL.as_millis() as u32) };
    }

    /// Fills the free part of the buffer from `source`.
    fn feed(&mut self, source: &mut dyn PlayoutSource) -> Result<(), AudioError> {
        // SAFETY: COM call on an initialized client.
        let padding = unsafe { self.client.GetCurrentPadding() }
            .map_err(|e| wasapi("GetCurrentPadding", &e))?;
        let frames = self.size.saturating_sub(padding);
        if frames == 0 {
            return Ok(());
        }
        // SAFETY: at most the free frames are asked for; the buffer is
        // released below before the next GetBuffer.
        let data = unsafe { self.render.GetBuffer(frames) }.map_err(|e| wasapi("GetBuffer", &e))?;
        let n = frames as usize;
        if !data.is_null() {
            let queued = Duration::from_secs_f64(f64::from(padding) / f64::from(SAMPLE_RATE));
            source.heard_after(queued + self.latency);
            let channels = self.layout.channels;
            // SAFETY: WASAPI hands `frames` writable frames of the stream's
            // format (32-bit float, `channels` per frame), valid until
            // ReleaseBuffer.
            let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), n * channels) };
            if self.layout == Layout::STEREO {
                source.fill(out);
            } else {
                let stereo = n * CHANNELS as usize;
                self.scratch.resize(stereo, 0.0);
                source.fill(&mut self.scratch);
                spread(&self.scratch, out, channels);
            }
        }
        // SAFETY: releases exactly the frames GetBuffer returned.
        unsafe { self.render.ReleaseBuffer(frames, 0) }.map_err(|e| wasapi("ReleaseBuffer", &e))?;
        Ok(())
    }
}

impl Drop for RenderStream {
    fn drop(&mut self) {
        // SAFETY: COM call on the client this stream started.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Stereo `src` into frames of `channels`: left and right on the first two,
/// silence on the others; their mean on a single one.
fn spread(src: &[f32], dst: &mut [f32], channels: usize) {
    for (frame, lr) in dst.chunks_exact_mut(channels).zip(src.as_chunks::<2>().0) {
        if channels == 1 {
            frame[0] = (lr[0] + lr[1]) * 0.5;
        } else {
            frame[..2].copy_from_slice(lr);
            frame[2..].fill(0.0);
        }
    }
}

fn open_default() -> Result<(IAudioClient, Layout), AudioError> {
    const FLAGS: u32 = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    // SAFETY: COM calls on this thread's multithreaded apartment.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| wasapi("MMDeviceEnumerator", &e))?;
        let device = devices
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| wasapi("no output device (GetDefaultAudioEndpoint)", &e))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| wasapi("Activate(IAudioClient)", &e))?;
        let format = wanted_format();
        let converted = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            FLAGS | CONVERT_FLAGS,
            BUFFER_100NS,
            0,
            &format,
            None,
        );
        match converted {
            Ok(()) => Ok((client, Layout::STEREO)),
            Err(first) => {
                // A client that failed Initialize cannot be used again.
                let client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| wasapi("Activate(IAudioClient)", &e))?;
                let layout = mix_layout(&client).ok_or_else(|| wasapi("Initialize", &first))?;
                let mix = client
                    .GetMixFormat()
                    .map_err(|e| wasapi("GetMixFormat", &e))?;
                let result =
                    client.Initialize(AUDCLNT_SHAREMODE_SHARED, FLAGS, BUFFER_100NS, 0, mix, None);
                CoTaskMemFree(Some(mix.cast()));
                result.map_err(|e| wasapi("Initialize", &e))?;
                Ok((client, layout))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_goes_to_the_first_two_channels_or_to_one() {
        let src = [0.5, -0.5, 1.0, 0.0];
        let mut six = [9.0; 12];
        spread(&src, &mut six, 6);
        assert_eq!(
            six,
            [0.5, -0.5, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        let mut mono = [9.0; 2];
        spread(&src, &mut mono, 1);
        assert_eq!(mono, [0.0, 0.5]);
    }
}
