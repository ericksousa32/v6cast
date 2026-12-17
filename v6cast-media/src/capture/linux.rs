//! XDG Desktop Portal (ScreenCast) and PipeWire capture on Linux.
//!
//! One thread per session owns the portal session (kept alive while
//! streaming) and the PipeWire main loop. The portal's D-Bus calls run on
//! one Tokio runtime kept for the whole process ([`portal_runtime`]). Frames leave through a bounded channel; when the
//! consumer is slow, new frames are dropped and counted rather than queued.
//!
//! When the shared window closes, or the desktop ends the portal session,
//! the stream ends with [`CaptureError::NoSource`] and the consumer stops.
//!
//! Only shared-memory buffers in 4-byte RGB formats are negotiated, which every
//! portal backend (GNOME, KDE, wlroots) supports.

use std::cell::Cell;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::PersistMode;
use futures_util::StreamExt;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::video::{VideoFormat, VideoInfoRaw};

use super::{
    to_i420, CaptureCounters, CaptureError, CaptureInfo, CaptureRequest, CaptureSource,
    CapturedFrame, FrameClock, Negotiated, OutputSize, PixelLayout, RawImage,
};
use crate::scale::Resolution;

/// Frames buffered between the capture thread and the consumer.
const QUEUE: usize = 4;

/// What the consumer sees when the shared window or monitor goes away.
const GONE: &str = "the shared window or monitor is gone";

pub(super) struct Session {
    info: CaptureInfo,
    frames: Receiver<Result<CapturedFrame, CaptureError>>,
    counters: Arc<CaptureCounters>,
    /// Output size the stream thread scales to; changed by `set_output`.
    output: Arc<Mutex<OutputSize>>,
    stop: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

type Ready = Result<(CaptureInfo, pw::channel::Sender<()>), CaptureError>;

impl Session {
    pub(super) fn start(request: CaptureRequest) -> Result<Self, CaptureError> {
        let (ready_tx, ready_rx) = mpsc::channel::<Ready>();
        let (frame_tx, frames) = mpsc::sync_channel(QUEUE);
        let counters = Arc::new(CaptureCounters::new());
        let counters_in_thread = Arc::clone(&counters);
        let output = Arc::new(Mutex::new(request.output));
        let output_in_thread = Arc::clone(&output);
        let thread = std::thread::Builder::new()
            .name("v6cast-capture".into())
            .spawn(move || {
                capture_thread(
                    request,
                    output_in_thread,
                    ready_tx,
                    frame_tx,
                    counters_in_thread,
                )
            })
            .map_err(|e| CaptureError::PipeWire(e.to_string()))?;
        let (info, stop) = ready_rx.recv().map_err(|_| CaptureError::Closed)??;
        Ok(Self {
            info,
            frames,
            counters,
            output,
            stop,
            thread: Some(thread),
        })
    }

    pub(super) fn info(&self) -> &CaptureInfo {
        &self.info
    }

    pub(super) fn recv_timeout(&self, timeout: Duration) -> Result<CapturedFrame, CaptureError> {
        match self.frames.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(CaptureError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(CaptureError::Closed),
        }
    }

    pub(super) fn dropped_frames(&self) -> u64 {
        self.counters.dropped()
    }

    pub(super) fn counters(&self) -> Arc<CaptureCounters> {
        Arc::clone(&self.counters)
    }

    pub(super) fn set_output(&self, output: OutputSize) {
        *self.output.lock().unwrap_or_else(|e| e.into_inner()) = output;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The runtime for the portal's D-Bus calls, made once and kept for the
/// whole process.
///
/// ashpd opens one D-Bus connection for the process and keeps it, and that
/// connection's tasks run on the runtime that opened it. With a runtime per
/// capture, the first capture's runtime died with it and every later portal
/// call waited forever on a dead connection: the desktop's dialog did not
/// open again until the program restarted.
fn portal_runtime() -> Result<&'static tokio::runtime::Runtime, CaptureError> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("v6cast-portal")
        .enable_all()
        .build()
        .map_err(|e| CaptureError::Portal(e.to_string()))?;
    // Another thread may have set it meanwhile: the first one is kept.
    let _ = RUNTIME.set(runtime);
    RUNTIME
        .get()
        .ok_or_else(|| CaptureError::Portal("no portal runtime".into()))
}

fn portal_error(e: ashpd::Error) -> CaptureError {
    match e {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => CaptureError::Cancelled,
        other => CaptureError::Portal(other.to_string()),
    }
}

fn capture_thread(
    request: CaptureRequest,
    output: Arc<Mutex<OutputSize>>,
    ready: mpsc::Sender<Ready>,
    frames: SyncSender<Result<CapturedFrame, CaptureError>>,
    counters: Arc<CaptureCounters>,
) {
    let runtime = match portal_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let portal = runtime.block_on(async {
        let proxy = Screencast::new().await.map_err(portal_error)?;
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(portal_error)?;
        let sources = match request.source {
            CaptureSource::Monitor => SourceType::MONITOR,
            CaptureSource::Window => SourceType::WINDOW,
        };
        let cursor = if request.show_cursor {
            CursorMode::EMBEDDED
        } else {
            CursorMode::HIDDEN
        };
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor)
                    .set_sources(sources)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await
            .map_err(portal_error)?;
        let streams = proxy
            .start(&session, None, Default::default())
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        let stream = streams
            .streams()
            .first()
            .cloned()
            .ok_or(CaptureError::Portal("the portal returned no stream".into()))?;
        let fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(portal_error)?;
        let source = match stream.source_type() {
            Some(t) if t.contains(SourceType::WINDOW) => CaptureSource::Window,
            Some(_) => CaptureSource::Monitor,
            None => request.source,
        };
        let size = stream.size().and_then(|(w, h)| {
            Some(Resolution::new(
                u32::try_from(w).ok()?,
                u32::try_from(h).ok()?,
            ))
        });
        let info = CaptureInfo {
            source,
            method: "portal + PipeWire",
            name: None,
            node_id: Some(stream.pipe_wire_node_id()),
            size,
            border: None,
            fallback_reason: None,
            frame_interval: None,
        };
        Ok::<_, CaptureError>((session, info, fd))
    });
    let (session, info, fd) = match portal {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    // The desktop may end the session itself (the shared window closed, or
    // the person stopped sharing from the desktop's own indicator).
    let (gone_tx, gone_rx) = pw::channel::channel::<()>();
    let session = Arc::new(session);
    let watched = Arc::clone(&session);
    let watch = runtime.spawn(async move {
        match watched.receive_closed().await {
            Ok(closed) => {
                let mut closed = std::pin::pin!(closed);
                if closed.next().await.is_some() {
                    let _ = gone_tx.send(());
                }
            }
            Err(e) => tracing::debug!("cannot watch the portal session: {e}"),
        }
    });
    let opened = Opened {
        info,
        fd,
        gone: gone_rx,
    };
    let streamed = stream_frames(request, output, opened, &ready, frames, counters);
    watch.abort();
    if let Err(e) = streamed {
        // Before `ready` was answered this reaches the caller; later errors end
        // the stream and the consumer sees `Closed`.
        let _ = ready.send(Err(e));
    }
    let _ = runtime.block_on(session.close());
}

/// What the portal handed over for one stream.
struct Opened {
    info: CaptureInfo,
    fd: OwnedFd,
    /// Says the desktop ended the portal session.
    gone: pw::channel::Receiver<()>,
}

struct StreamState {
    format: VideoInfoRaw,
    layout: Option<PixelLayout>,
    clock: FrameClock,
    output: Arc<Mutex<OutputSize>>,
    frames: SyncSender<Result<CapturedFrame, CaptureError>>,
    counters: Arc<CaptureCounters>,
}

fn buffer_kind(kind: spa::buffer::DataType) -> &'static str {
    use spa::buffer::DataType;
    match kind {
        DataType::MemPtr => "MemPtr",
        DataType::MemFd => "MemFd",
        DataType::DmaBuf => "DmaBuf",
        DataType::MemId => "MemId",
        _ => "other",
    }
}

fn layout_for(format: VideoFormat) -> Option<PixelLayout> {
    match format {
        VideoFormat::BGRx => Some(PixelLayout::Bgrx),
        VideoFormat::BGRA => Some(PixelLayout::Bgra),
        VideoFormat::RGBx => Some(PixelLayout::Rgbx),
        VideoFormat::RGBA => Some(PixelLayout::Rgba),
        _ => None,
    }
}

fn stream_frames(
    request: CaptureRequest,
    output: Arc<Mutex<OutputSize>>,
    opened: Opened,
    ready: &mpsc::Sender<Ready>,
    frames: SyncSender<Result<CapturedFrame, CaptureError>>,
    counters: Arc<CaptureCounters>,
) -> Result<(), CaptureError> {
    let Opened { info, fd, gone } = opened;
    let pw_err = |e: pw::Error| CaptureError::PipeWire(e.to_string());
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(pw_err)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(pw_err)?;
    let core = context.connect_fd_rc(fd, None).map_err(pw_err)?;
    let stream = pw::stream::StreamRc::new(
        core,
        "v6cast-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(pw_err)?;

    let ended = Rc::new(Cell::new(false));
    let to_consumer = frames.clone();
    let state = StreamState {
        format: VideoInfoRaw::default(),
        layout: None,
        clock: request
            .epoch
            .map(FrameClock::with_epoch)
            .unwrap_or_default(),
        output,
        frames,
        counters,
    };
    let quit = mainloop.clone();
    let ended_in_listener = Rc::clone(&ended);
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, old, new| {
            // The node goes away when the shared window closes: the stream
            // errors, or drops back to unconnected after it had run.
            let gone = match &new {
                pw::stream::StreamState::Error(e) => {
                    tracing::info!("capture stream error: {e}");
                    true
                }
                pw::stream::StreamState::Unconnected => matches!(
                    old,
                    pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming
                ),
                _ => false,
            };
            if gone {
                ended_in_listener.set(true);
                quit.quit();
            }
        })
        .param_changed(|_, state, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if state.format.parse(param).is_err() {
                state.layout = None;
                return;
            }
            let fraction = |f: spa::utils::Fraction| (f.num, f.denom);
            let negotiated = Negotiated {
                framerate: fraction(state.format.framerate()),
                max_framerate: fraction(state.format.max_framerate()),
            };
            tracing::info!(
                "capture format {:?} {}x{}, {negotiated:?}",
                state.format.format(),
                state.format.size().width,
                state.format.size().height
            );
            state.counters.set_negotiated(negotiated);
            state.layout = layout_for(state.format.format());
            if state.layout.is_none() {
                tracing::warn!("unsupported capture format {:?}", state.format.format());
            }
        })
        .process(|stream, state| {
            let Some(layout) = state.layout else { return };
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            state.counters.on_delivered();
            let now = Instant::now();
            let size = state.format.size();
            let source_size = Resolution::new(size.width, size.height);
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            state.counters.set_buffer_kind(buffer_kind(data.type_()));
            let (offset, len, stride) = {
                let chunk = data.chunk();
                (
                    chunk.offset() as usize,
                    chunk.size() as usize,
                    chunk.stride(),
                )
            };
            let stride = usize::try_from(stride)
                .ok()
                .filter(|s| *s > 0)
                .unwrap_or(source_size.width as usize * 4);
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..offset.saturating_add(len)) else {
                return;
            };
            let output = *state.output.lock().unwrap_or_else(|e| e.into_inner());
            // Reading the mapped buffer happens inside the conversion, so
            // its time counts too.
            let started = Instant::now();
            let result = output
                .for_source(source_size)
                .map_err(CaptureError::from)
                .and_then(|target| {
                    to_i420(
                        &RawImage {
                            data: bytes,
                            stride,
                            size: source_size,
                            layout,
                        },
                        target,
                    )
                })
                .map(|frame| CapturedFrame {
                    frame,
                    source_size,
                    timestamp_us: state.clock.stamp(now),
                });
            if result.is_ok() {
                state.counters.on_converted(started.elapsed());
            }
            match state.frames.try_send(result) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => state.counters.on_dropped(),
                Err(TrySendError::Disconnected(_)) => {}
            }
        })
        .register()
        .map_err(pw_err)?;

    let format = enum_format_pod()?;
    let mut params = [spa::pod::Pod::from_bytes(&format)
        .ok_or(CaptureError::PipeWire("bad format pod".into()))?];
    stream
        .connect(
            spa::utils::Direction::Input,
            info.node_id,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(pw_err)?;

    let (stop_tx, stop_rx) = pw::channel::channel::<()>();
    let quit = mainloop.clone();
    let _stop = stop_rx.attach(mainloop.loop_(), move |()| quit.quit());
    let quit = mainloop.clone();
    let ended_by_desktop = Rc::clone(&ended);
    let _gone = gone.attach(mainloop.loop_(), move |()| {
        ended_by_desktop.set(true);
        quit.quit();
    });
    ready
        .send(Ok((info, stop_tx)))
        .map_err(|_| CaptureError::Closed)?;
    mainloop.run();
    if ended.get() {
        tracing::info!("the shared source is gone; ending the capture");
        say_gone(&to_consumer);
    }
    Ok(())
}

/// Tells the consumer that the source is gone. A full queue is waited on
/// briefly; a consumer that is stopping (and so not reading) still sees the
/// stream close.
fn say_gone(frames: &SyncSender<Result<CapturedFrame, CaptureError>>) {
    let mut message = Err(CaptureError::NoSource(GONE.into()));
    for _ in 0..50 {
        match frames.try_send(message) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => return,
            Err(TrySendError::Full(back)) => {
                message = back;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// EnumFormat parameter: raw video in BGRx, BGRA, RGBx or RGBA, any size up
/// to 8K, any frame rate.
fn enum_format_pod() -> Result<Vec<u8>, CaptureError> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            spa::utils::Rectangle {
                width: 2,
                height: 2
            },
            spa::utils::Rectangle {
                width: 7680,
                height: 4320
            }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 60, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 240, denom: 1 }
        ),
    );
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| CaptureError::PipeWire(format!("cannot build format pod: {e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_capture_shares_one_portal_runtime() {
        // A runtime per capture left the second portal call waiting on the
        // first runtime's dead D-Bus connection.
        let first: *const tokio::runtime::Runtime = portal_runtime().unwrap();
        let second: *const tokio::runtime::Runtime = portal_runtime().unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn supported_formats_map_to_layouts() {
        assert_eq!(layout_for(VideoFormat::BGRx), Some(PixelLayout::Bgrx));
        assert_eq!(layout_for(VideoFormat::RGBA), Some(PixelLayout::Rgba));
        assert_eq!(layout_for(VideoFormat::I420), None);
        assert_eq!(layout_for(VideoFormat::NV12), None);
    }

    #[test]
    fn format_pod_serializes() {
        let pod = enum_format_pod().unwrap();
        assert!(spa::pod::Pod::from_bytes(&pod).is_some());
    }

    /// Needs a Wayland session with xdg-desktop-portal; the owner runs the
    /// `capture_portal` example on the host instead.
    #[test]
    #[ignore = "needs the host Wayland session and a person to answer the portal dialog"]
    fn portal_capture_delivers_frames() {
        use crate::scale::Alignment;
        let capture = super::super::ScreenCapture::start(CaptureRequest::new(
            CaptureSource::Monitor,
            super::super::OutputSize::Native(Alignment::Two),
        ))
        .unwrap();
        let frame = capture.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(frame.frame.resolution().width > 0);
    }
}
