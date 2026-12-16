//! Media Foundation H.264 encode and decode on Windows, on a chosen GPU.
//!
//! * [`system`]: Windows version, CPU, memory and the DXGI adapters (GPUs)
//!   with their driver version and the monitors they drive.
//! * [`inventory`]: the H.264 encoder and decoder transforms (MFTs) that
//!   Media Foundation lists, per adapter for hardware ones.
//! * [`MfEncoder`]: a hardware (or Microsoft software) encoder MFT, fed NV12
//!   from system memory or from Direct3D 11 textures ([`InputMode`]).
//! * [`MfDecoder`]: Microsoft's H.264 decoder MFT, with DXVA on a chosen
//!   adapter or in software.
//!
//! COM objects are not `Send`, so every encoder and decoder runs on its own
//! worker thread (COM multithreaded apartment, Media Foundation started) and
//! the public types talk to it over channels, like the VA-API backend.
//!
//! [`crate::open_decoder`] uses the decoder, with DXVA on the GPU that
//! [`decode_adapter`] picks ([`decoder_caps`], [`open_dxva_decoder`]), and
//! [`crate::open_encoder`] the first hardware encoder of that same GPU
//! ([`encode_transform`], [`encoder_caps`], [`open_hardware_encoder`]), with
//! openh264 as the fallback. Microsoft's software encoder is left to
//! `codec_check`: openh264 already covers software encoding.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::HRESULT;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::codec::{Backend, CodecError};

mod d3d;
mod decoder;
mod encoder;
pub mod inventory;
mod select;
pub mod system;

pub use decoder::{DecodeInfo, DecoderSetup, MfDecoder, MfDecoderOptions};
pub use encoder::{
    EncoderCounters, EncoderSetup, EncoderTarget, InputMode, MfEncoder, MfEncoderOptions, Setting,
};
pub use inventory::{subtype_name, transforms, Scope, TransformInfo, TransformKind};
pub use select::{
    decode_adapter, decoder_caps, encode_transform, encoder_caps, open_dxva_decoder,
    open_hardware_encoder,
};
pub use system::{adapters, Adapter, Output, SystemInfo};

/// A Windows error as text: the HRESULT in hex and the system message.
pub fn describe(e: &windows::core::Error) -> String {
    let message = e.message();
    let message = message.trim();
    if message.is_empty() {
        format!("HRESULT 0x{:08X}", e.code().0 as u32)
    } else {
        format!("HRESULT 0x{:08X} ({message})", e.code().0 as u32)
    }
}

/// `HRESULT 0x...` text for a bare code.
pub fn describe_code(code: HRESULT) -> String {
    describe(&windows::core::Error::from(code))
}

fn backend_error(e: impl std::fmt::Display) -> CodecError {
    CodecError::backend(Backend::MediaFoundation, e)
}

fn win_error(what: &str, e: &windows::core::Error) -> CodecError {
    backend_error(format!("{what}: {}", describe(e)))
}

/// A 1 ms system timer period while it lives (`timeBeginPeriod(1)`).
///
/// Windows' default timer ticks every 15.6 ms, and a short wait in a
/// process that asks for nothing finer can last a whole tick. Hardware
/// encoders wait on such timers inside Media Foundation, so without this an
/// encode can take two ticks (about 30 ms) instead of a few milliseconds.
/// `V6CAST_SYSTEM_TIMER=1` leaves the system's period, to compare.
pub(crate) struct TimerPeriod(bool);

impl TimerPeriod {
    pub(crate) fn fine() -> Self {
        if std::env::var_os("V6CAST_SYSTEM_TIMER").is_some_and(|v| v == "1") {
            tracing::info!("keeping the system timer period (V6CAST_SYSTEM_TIMER=1)");
            return Self(false);
        }
        // SAFETY: plain call, balanced by timeEndPeriod on drop when it
        // succeeded (TIMERR_NOERROR is 0).
        Self(unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0)
    }
}

impl Drop for TimerPeriod {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful timeBeginPeriod of `fine`.
            unsafe { windows::Win32::Media::timeEndPeriod(1) };
        }
    }
}

/// COM (multithreaded apartment) and Media Foundation for the current thread,
/// undone on drop.
pub struct MfThread {
    com: bool,
    mf: bool,
}

impl MfThread {
    pub fn start() -> Result<Self, CodecError> {
        // SAFETY: plain initialisation calls; undone in Drop on this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_FALSE (already initialised) is fine; RPC_E_CHANGED_MODE means the
        // thread is in another apartment, which still lets MF work.
        let com = hr.is_ok();
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| win_error("MFStartup", &e))?;
        Ok(Self { com, mf: true })
    }
}

impl Drop for MfThread {
    fn drop(&mut self) {
        // SAFETY: matches the successful calls in start(), same thread.
        unsafe {
            if self.mf {
                let _ = MFShutdown();
            }
            if self.com {
                CoUninitialize();
            }
        }
    }
}

/// How long a worker may take to answer before it counts as hung.
const WORKER_TIMEOUT: Duration = Duration::from_secs(10);

/// A dedicated thread owning COM objects; jobs go in, replies come out.
struct Worker<J, R> {
    jobs: Option<Sender<J>>,
    replies: Receiver<R>,
    thread: Option<JoinHandle<()>>,
    hung: bool,
}

impl<J: Send + 'static, R: Send + 'static> Worker<J, R> {
    /// Starts `body` on a new thread. `body` reports its setup through the
    /// first sender (with any setup details `S`), then serves jobs.
    fn spawn<S: Send + 'static>(
        name: &str,
        body: impl FnOnce(Sender<Result<S, CodecError>>, Receiver<J>, Sender<R>) + Send + 'static,
    ) -> Result<(Self, S), CodecError> {
        let (job_tx, job_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || body(ready_tx, job_rx, reply_tx))
            .map_err(backend_error)?;
        let setup = match ready_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(r) => r?,
            Err(RecvTimeoutError::Timeout) => {
                return Err(backend_error("setup did not finish within 30 s"))
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                return Err(backend_error("worker thread ended during setup"));
            }
        };
        Ok((
            Self {
                jobs: Some(job_tx),
                replies: reply_rx,
                thread: Some(thread),
                hung: false,
            },
            setup,
        ))
    }

    fn call(&mut self, job: J) -> Result<R, CodecError> {
        if self.hung {
            return Err(backend_error("worker hung earlier"));
        }
        let jobs = self
            .jobs
            .as_ref()
            .ok_or_else(|| backend_error("worker gone"))?;
        jobs.send(job).map_err(|_| backend_error("worker gone"))?;
        match self.replies.recv_timeout(WORKER_TIMEOUT) {
            Ok(r) => Ok(r),
            Err(RecvTimeoutError::Timeout) => {
                self.hung = true;
                Err(backend_error(format!(
                    "no answer within {} s (driver hung?)",
                    WORKER_TIMEOUT.as_secs()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => Err(backend_error("worker thread ended")),
        }
    }
}

impl<J, R> Drop for Worker<J, R> {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            // A hung worker would block forever; leave it.
            if !self.hung {
                let _ = thread.join();
            }
        }
    }
}
