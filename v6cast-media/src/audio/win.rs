//! WASAPI side of audio capture.
//!
//! * System: process loopback (`VAD\Process_Loopback`) of every process but
//!   v6cast and its child processes, so the system's audio carries neither
//!   v6cast's sounds nor the audio of a stream it shows (which would come
//!   back to the host as an echo). Where process loopback is missing or
//!   refused, a shared-mode loopback stream on the default output device,
//!   which carries everything the speakers or headphones play, v6cast's own
//!   sound included ([`AudioSession::includes_own_output`]).
//! * Process: process loopback of the window's process and its child
//!   processes, so a browser whose sound comes from a helper process still
//!   counts.
//!
//! Process loopback needs Windows 11, or Windows 10 from build 20348
//! (Windows Server 2022); Windows 10 22H2 (build 19045) does not have it.
//!
//! Both ask Windows for 48 kHz stereo 32-bit float with
//! `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`, so Windows converts whatever the
//! device mixes. If a system loopback refuses that, the device's own format is
//! taken when it is 48 kHz float, keeping its first two channels.
//!
//! One thread reads the stream when Windows signals new data, or every 10 ms
//! at the latest. Chunks leave through a bounded channel and are dropped when
//! the consumer is slow. When the device goes away (headphones unplugged, a
//! new default device), the thread opens the stream again.
//!
//! A loopback stream sends nothing while nothing plays; the encoder treats
//! that as a gap.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Ref};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, BLOB, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use super::{AudioChunk, AudioError, AudioPlan, CHANNELS, SAMPLE_RATE};
use crate::capture::{FrameClock, MediaEpoch, SourceId};

/// `WAVE_FORMAT_IEEE_FLOAT` (mmreg.h).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE` (mmreg.h).
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// The stream's buffer, in 100 ns units: 50 ms, read about every 10 ms.
const BUFFER_100NS: i64 = 500_000;
/// Longest wait for data before checking the stop flag.
pub(super) const POLL: Duration = Duration::from_millis(10);
/// Wait before opening a stream again after it failed.
pub(super) const REOPEN: Duration = Duration::from_millis(500);
/// Longest wait for process loopback to activate.
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn wasapi(what: &str, e: &windows::core::Error) -> AudioError {
    AudioError::Wasapi(format!("{what}: {}", crate::mf::describe(e)))
}

/// The process that owns the window `id` names, if the window still exists.
pub(super) fn window_process(id: SourceId) -> Option<u32> {
    let mut pid = 0u32;
    let hwnd = HWND(id.0 as usize as *mut std::ffi::c_void);
    // SAFETY: plain call with a writable u32; a stale handle returns 0.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (thread != 0 && pid != 0).then_some(pid)
}

/// What a stream is opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// Everything the default output device plays.
    System,
    /// Everything that plays but this process and its child processes.
    SystemExcept(u32),
    Process(u32),
}

pub(super) struct AudioSession {
    chunks: Receiver<AudioChunk>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    own_output: bool,
}

impl AudioSession {
    /// Opens the stream on its own thread and returns once it runs, or with
    /// the error that kept it from opening.
    pub(super) fn start(plan: &AudioPlan, epoch: MediaEpoch) -> Result<Self, AudioError> {
        let target = match plan {
            // Process loopback is not tried where the build is known to lack it.
            AudioPlan::SystemLoopback if super::window_audio_supported() => {
                Target::SystemExcept(std::process::id())
            }
            AudioPlan::SystemLoopback => Target::System,
            AudioPlan::Process { process_id } => Target::Process(*process_id),
            AudioPlan::Application { .. } | AudioPlan::Silent(_) => {
                return Err(AudioError::Unsupported)
            }
        };
        let (chunk_tx, chunks) = mpsc::sync_channel(64);
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("v6cast-audio".into())
            .spawn(move || run(target, epoch, &chunk_tx, &ready_tx, &thread_stop))
            .map_err(|e| AudioError::Wasapi(e.to_string()))?;
        let mut session = Self {
            chunks,
            stop,
            thread: Some(thread),
            own_output: false,
        };
        match ready_rx.recv() {
            Ok(Ok(opened)) => {
                session.own_output = opened == Target::System;
                Ok(session)
            }
            Ok(Err(e)) => {
                session.shut_down();
                Err(e)
            }
            Err(_) => {
                session.shut_down();
                Err(AudioError::Wasapi("the audio thread ended".into()))
            }
        }
    }

    pub(super) fn recv_timeout(&self, timeout: Duration) -> Option<AudioChunk> {
        self.chunks.recv_timeout(timeout).ok()
    }

    /// Whether the audio carries what this process plays: a system loopback
    /// that could not leave it out.
    pub(super) fn includes_own_output(&self) -> bool {
        self.own_output
    }

    fn shut_down(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// COM (multithreaded apartment) for the audio thread, undone on drop.
pub(super) struct ComThread(bool);

impl ComThread {
    pub(super) fn init() -> Self {
        // SAFETY: plain call; balanced by CoUninitialize on drop when it
        // succeeded.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx of `init`.
            unsafe { CoUninitialize() };
        }
    }
}

/// An event handle, closed on drop.
pub(super) struct Event(pub(super) HANDLE);

impl Event {
    pub(super) fn new() -> Result<Self, AudioError> {
        // SAFETY: an unnamed auto-reset event with default security.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(|e| wasapi("CreateEvent", &e))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Opens `target`. The system's audio without this process falls back to
/// all of it, which carries this process's sound too.
fn open_first(target: Target) -> Result<(Target, Stream), AudioError> {
    match Stream::open(target) {
        Err(e) if matches!(target, Target::SystemExcept(_)) => {
            tracing::info!(
                "the system's audio cannot leave v6cast's own out ({e}): taking all of it"
            );
            Ok((Target::System, Stream::open(Target::System)?))
        }
        result => Ok((target, result?)),
    }
}

/// `ready` gets the target that opened, or why none did.
fn run(
    target: Target,
    epoch: MediaEpoch,
    chunks: &SyncSender<AudioChunk>,
    ready: &mpsc::Sender<Result<Target, AudioError>>,
    stop: &AtomicBool,
) {
    let _com = ComThread::init();
    let mut clock = FrameClock::with_epoch(epoch);
    let (target, mut stream) = match open_first(target) {
        Ok(opened) => opened,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(target));
    tracing::info!(
        "audio capture: {} ({})",
        match target {
            Target::System => "system loopback",
            Target::SystemExcept(_) => "system loopback without v6cast",
            Target::Process(_) => "process loopback",
        },
        stream.layout.describe()
    );
    while !stop.load(Ordering::Relaxed) {
        stream.wait();
        let result = stream.drain(|samples, captured_at| {
            let chunk = AudioChunk {
                source: 0,
                samples,
                timestamp_us: clock.stamp(captured_at),
            };
            // A slow consumer loses audio, never stalls the capture.
            let _ = chunks.try_send(chunk);
        });
        if let Err(e) = result {
            tracing::warn!("audio capture stopped ({e}); opening it again");
            drop(stream);
            stream = loop {
                std::thread::sleep(REOPEN);
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match Stream::open(target) {
                    Ok(stream) => break stream,
                    Err(e) => tracing::debug!("audio capture not back yet: {e}"),
                }
            };
        }
    }
}

/// How the stream's samples are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    /// Channels per frame in the buffer; the first two are kept (a single one
    /// is doubled).
    pub(super) channels: usize,
}

impl Layout {
    pub(super) const STEREO: Self = Self { channels: 2 };

    fn describe(self) -> String {
        if self == Self::STEREO {
            format!("{} Hz stereo", SAMPLE_RATE)
        } else {
            format!(
                "{} Hz, {} channels kept as stereo",
                SAMPLE_RATE, self.channels
            )
        }
    }

    /// Interleaved stereo from `frames` frames of `data`.
    fn to_stereo(self, data: &[f32], frames: usize) -> Vec<f32> {
        if self == Self::STEREO {
            return data[..frames * 2].to_vec();
        }
        let mut out = Vec::with_capacity(frames * CHANNELS as usize);
        for frame in data.chunks_exact(self.channels).take(frames) {
            let left = frame[0];
            let right = frame.get(1).copied().unwrap_or(left);
            out.extend_from_slice(&[left, right]);
        }
        out
    }
}

/// An open loopback stream.
struct Stream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Event,
    layout: Layout,
    qpc_frequency: i64,
}

impl Stream {
    fn open(target: Target) -> Result<Self, AudioError> {
        let event = Event::new()?;
        let (client, layout) = match target {
            Target::System => open_system()?,
            Target::SystemExcept(pid) => (
                open_process(pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)?,
                Layout::STEREO,
            ),
            Target::Process(pid) => (
                open_process(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?,
                Layout::STEREO,
            ),
        };
        // SAFETY: COM calls on an initialized client; the event outlives the
        // stream (it is dropped after the client in `Stream`).
        let capture = unsafe {
            client
                .SetEventHandle(event.0)
                .map_err(|e| wasapi("SetEventHandle", &e))?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| wasapi("GetService(IAudioCaptureClient)", &e))?;
            client.Start().map_err(|e| wasapi("Start", &e))?;
            capture
        };
        let mut qpc_frequency = 0i64;
        // SAFETY: writable i64; cannot fail on Windows XP or later.
        let _ = unsafe { QueryPerformanceFrequency(&mut qpc_frequency) };
        Ok(Self {
            client,
            capture,
            event,
            layout,
            qpc_frequency,
        })
    }

    /// Waits until Windows signals data, or [`POLL`] at most: loopback
    /// streams do not signal on every Windows version, so the stream is read
    /// after a timeout too.
    fn wait(&self) {
        // SAFETY: a valid event handle.
        let _ = unsafe { WaitForSingleObject(self.event.0, POLL.as_millis() as u32) };
    }

    /// Hands every waiting packet to `sink` as stereo samples with the time
    /// its first sample was captured.
    fn drain(&mut self, mut sink: impl FnMut(Vec<f32>, Instant)) -> Result<(), AudioError> {
        loop {
            // SAFETY: COM call on a started capture client.
            let waiting = unsafe { self.capture.GetNextPacketSize() }
                .map_err(|e| wasapi("GetNextPacketSize", &e))?;
            if waiting == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc_position = 0u64;
            // SAFETY: out pointers are valid; the buffer is released below
            // before the next GetBuffer.
            unsafe {
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut qpc_position),
                )
            }
            .map_err(|e| wasapi("GetBuffer", &e))?;
            let now = Instant::now();
            let frames_len = frames as usize;
            let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                vec![0.0; frames_len * CHANNELS as usize]
            } else {
                // SAFETY: WASAPI hands `frames` frames of the stream's format
                // (32-bit float, `layout.channels` per frame), valid until
                // ReleaseBuffer.
                let raw = unsafe {
                    std::slice::from_raw_parts(
                        data.cast::<f32>(),
                        frames_len * self.layout.channels,
                    )
                };
                self.layout.to_stereo(raw, frames_len)
            };
            // SAFETY: releases exactly the frames GetBuffer returned.
            unsafe { self.capture.ReleaseBuffer(frames) }
                .map_err(|e| wasapi("ReleaseBuffer", &e))?;
            if frames_len > 0 {
                sink(samples, now - self.age(qpc_position));
            }
        }
    }

    /// How long ago the packet whose first sample Windows timed at
    /// `qpc_position` (100 ns units of the performance counter) was captured.
    fn age(&self, qpc_position: u64) -> Duration {
        let mut counter = 0i64;
        // SAFETY: writable i64.
        if qpc_position == 0
            || self.qpc_frequency <= 0
            || unsafe { QueryPerformanceCounter(&mut counter) }.is_err()
        {
            return Duration::ZERO;
        }
        let now_100ns = (counter as u128 * 10_000_000 / self.qpc_frequency as u128) as u64;
        let age = Duration::from_nanos(now_100ns.saturating_sub(qpc_position) * 100);
        // A clock that disagrees by more than this is not trusted.
        if age > Duration::from_millis(500) {
            Duration::ZERO
        } else {
            age
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: COM call on the client this stream started.
        let _ = unsafe { self.client.Stop() };
    }
}

/// 48 kHz stereo 32-bit float.
pub(super) fn wanted_format() -> WAVEFORMATEX {
    let block = CHANNELS as u16 * 4;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

const LOOPBACK_FLAGS: u32 = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
pub(super) const CONVERT_FLAGS: u32 =
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

fn open_system() -> Result<(IAudioClient, Layout), AudioError> {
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
            LOOPBACK_FLAGS | CONVERT_FLAGS,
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
                let result = client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    LOOPBACK_FLAGS,
                    BUFFER_100NS,
                    0,
                    mix,
                    None,
                );
                CoTaskMemFree(Some(mix.cast()));
                result.map_err(|e| wasapi("Initialize", &e))?;
                Ok((client, layout))
            }
        }
    }
}

/// The device's mix format, when it is one this module reads as is: 48 kHz,
/// 32-bit float (Windows' usual shared format).
///
/// # Safety
/// `client` must be an activated audio client.
pub(super) unsafe fn mix_layout(client: &IAudioClient) -> Option<Layout> {
    // SAFETY: GetMixFormat returns a CoTaskMemAlloc'd format, freed below.
    let mix = unsafe { client.GetMixFormat() }.ok()?;
    // SAFETY: a valid WAVEFORMATEX (packed: read by value).
    let format = unsafe { mix.read_unaligned() };
    // SAFETY: the pointer came from GetMixFormat.
    unsafe { CoTaskMemFree(Some(mix.cast())) };
    let tag = format.wFormatTag;
    // An extensible format's subtype is not read: Windows' shared mix
    // format with 32 bits is float.
    let float = tag == WAVE_FORMAT_IEEE_FLOAT || tag == WAVE_FORMAT_EXTENSIBLE;
    (float
        && format.nSamplesPerSec == SAMPLE_RATE
        && format.wBitsPerSample == 32
        && format.nChannels > 0)
        .then_some(Layout {
            channels: usize::from(format.nChannels),
        })
}

/// Signals when process loopback has been activated.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activation(Arc<(Mutex<bool>, Condvar)>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activation_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let (done, signal) = &*self.0;
        *done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        signal.notify_all();
        Ok(())
    }
}

/// Process loopback of `pid` and its child processes (`mode` include), or of
/// everything else (`mode` exclude).
fn open_process(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient, AudioError> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    };
    let mut variant = PROPVARIANT::default();
    // SAFETY: fills the VT_BLOB arm of a zeroed PROPVARIANT. The blob points
    // at `params`, which outlives the activation; PROPVARIANT has no Drop, so
    // nothing tries to free it.
    unsafe {
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&params as *const AUDIOCLIENT_ACTIVATION_PARAMS)
                .cast_mut()
                .cast(),
        };
    }
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = Activation(Arc::clone(&state)).into();
    // SAFETY: the variant and the handler stay alive until the activation
    // completes or times out (waited for below).
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&variant),
            &handler,
        )
    }
    .map_err(|e| wasapi("ActivateAudioInterfaceAsync", &e))?;
    {
        let (done, signal) = &*state;
        let guard = done.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = signal
            .wait_timeout_while(guard, ACTIVATE_TIMEOUT, |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        if !*guard {
            return Err(AudioError::Wasapi(
                "process loopback did not activate".into(),
            ));
        }
    }
    let mut result = windows::core::HRESULT(0);
    let mut activated = None;
    // SAFETY: out pointers are valid; the operation has completed.
    unsafe { operation.GetActivateResult(&mut result, &mut activated) }
        .map_err(|e| wasapi("GetActivateResult", &e))?;
    result.ok().map_err(|e| wasapi("process loopback", &e))?;
    let client: IAudioClient = activated
        .ok_or_else(|| AudioError::Wasapi("process loopback gave no client".into()))?
        .cast()
        .map_err(|e| wasapi("IAudioClient", &e))?;
    let format = wanted_format();
    // SAFETY: COM call on the activated client. Process loopback has no
    // mix format of its own; it converts to the one asked.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            LOOPBACK_FLAGS | CONVERT_FLAGS,
            BUFFER_100NS,
            0,
            &format,
            None,
        )
    }
    .map_err(|e| wasapi("Initialize (process loopback)", &e))?;
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_is_kept_and_other_layouts_become_stereo() {
        let stereo = [0.1, 0.2, 0.3, 0.4, 9.0];
        assert_eq!(
            Layout::STEREO.to_stereo(&stereo, 2),
            vec![0.1, 0.2, 0.3, 0.4]
        );
        let surround = [0.1, 0.2, 0.5, 0.5, 0.5, 0.5, 0.3, 0.4, 0.5, 0.5, 0.5, 0.5];
        assert_eq!(
            Layout { channels: 6 }.to_stereo(&surround, 2),
            vec![0.1, 0.2, 0.3, 0.4]
        );
        let mono = [0.1, 0.3];
        assert_eq!(
            Layout { channels: 1 }.to_stereo(&mono, 2),
            vec![0.1, 0.1, 0.3, 0.3]
        );
    }

    #[test]
    fn the_wanted_format_is_48k_stereo_float() {
        let f = wanted_format();
        let (tag, rate, block, avg) = (
            f.wFormatTag,
            f.nSamplesPerSec,
            f.nBlockAlign,
            f.nAvgBytesPerSec,
        );
        assert_eq!((tag, rate, block, avg), (3, 48_000, 8, 384_000));
    }

    #[test]
    fn a_window_that_is_gone_has_no_process() {
        assert_eq!(window_process(SourceId(0)), None);
    }

    /// On a machine with an output device the system loopback opens; on one
    /// without (a CI runner) it fails cleanly instead of hanging. Where
    /// process loopback exists it leaves this process's sound out.
    #[test]
    fn the_system_loopback_opens_or_fails_cleanly() {
        match AudioSession::start(&AudioPlan::SystemLoopback, MediaEpoch::now()) {
            Ok(session) => {
                if crate::mf::system::build_number()
                    .is_some_and(|b| b >= super::super::PROCESS_LOOPBACK_MIN_BUILD)
                {
                    assert!(!session.includes_own_output());
                }
                drop(session)
            }
            Err(e) => assert!(matches!(e, AudioError::Wasapi(_)), "{e}"),
        }
    }
}
