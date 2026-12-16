//! Diagnostics for Windows' timer period, which bounds how long a short
//! wait inside a driver can last.
//!
//! Windows' default timer ticks every 15.6 ms. Since Windows 11, a
//! process's own `timeBeginPeriod` request can be ignored while it has no
//! visible window (a console program, a minimized app), unless the process
//! opts out of that power saving.

use std::time::{Duration, Instant};

use windows::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation, Sleep,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE,
};

/// What [`request_fine_timer`] got from Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FineTimer {
    /// `timeBeginPeriod(1)` succeeded.
    pub period: bool,
    /// The process asked Windows to honour that period even without a
    /// visible window.
    pub kept_when_hidden: bool,
}

/// Asks for a 1 ms timer period for the rest of the process, and for
/// Windows to keep it while the process has no visible window.
pub fn request_fine_timer() -> FineTimer {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: a pointer to a live structure of the size given.
    let kept_when_hidden = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .is_ok();
    // SAFETY: plain call; the period is kept until the process ends.
    let period = unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0;
    FineTimer {
        period,
        kept_when_hidden,
    }
}

/// How long `Sleep(1)` lasts on the calling thread now, averaged over a few
/// calls: about 1 ms with a fine timer, up to 15.6 ms without one.
pub fn sleep_1ms_lasts() -> Duration {
    const CALLS: u32 = 4;
    let started = Instant::now();
    for _ in 0..CALLS {
        // SAFETY: plain call.
        unsafe { Sleep(1) };
    }
    started.elapsed() / CALLS
}
