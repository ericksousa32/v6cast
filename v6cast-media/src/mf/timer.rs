//! Windows' timer period while a Media Foundation hardware encoder or DXVA
//! decoder runs.
//!
//! Windows' default timer ticks every 15.6 ms, and a short wait in a
//! process that asks for nothing finer lasts up to a whole tick. AMD's
//! hardware encoder waits like that inside its driver: on Windows 11 with an
//! RX 9060 XT it took about 30 ms a frame (two ticks) instead of about 7 ms,
//! so 1080p60 fell to 32 fps. A viewer's DXVA decoder on the same machine
//! took up to about 35 ms a picture too. Since Windows 10 2004 each process must ask
//! for a finer period itself, and Windows 11 may ignore the request while
//! the process has no visible window (a console program, a minimized or
//! covered app) unless the process opts out of that power saving.
//!
//! [`FineTimer`] asks for a 1 ms period, kept without a visible window,
//! while at least one guard lives. `V6CAST_SYSTEM_TIMER=1` keeps the
//! system's period, to compare.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation, Sleep,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE,
};

/// Live [`FineTimer`] guards that hold the period.
static HOLDERS: Mutex<usize> = Mutex::new(0);

/// A 1 ms timer period for the process while at least one guard lives.
pub struct FineTimer {
    holds: bool,
}

impl FineTimer {
    /// Asks for the period, unless `V6CAST_SYSTEM_TIMER=1`.
    pub fn new() -> Self {
        if std::env::var_os("V6CAST_SYSTEM_TIMER").is_some_and(|v| v == "1") {
            tracing::info!("keeping the system timer period (V6CAST_SYSTEM_TIMER=1)");
            return Self { holds: false };
        }
        let mut holders = HOLDERS.lock().unwrap_or_else(|e| e.into_inner());
        if *holders == 0 {
            // Windows 10 has no such setting and refuses it; it honours the
            // period without a window anyway.
            let kept = set_timer_throttling(false);
            // SAFETY: plain call, balanced by timeEndPeriod when the last
            // guard goes. TIMERR_NOERROR is 0.
            let granted = unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0;
            if !granted {
                tracing::warn!("Windows refused a 1 ms timer period");
                if kept {
                    set_timer_throttling(true);
                }
                return Self { holds: false };
            }
            tracing::info!(
                "1 ms timer period while the hardware encoder or decoder runs \
                 (kept without a window: {})",
                if kept { "yes" } else { "no" }
            );
        }
        *holders += 1;
        Self { holds: true }
    }
}

impl Default for FineTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        if !self.holds {
            return;
        }
        let mut holders = HOLDERS.lock().unwrap_or_else(|e| e.into_inner());
        *holders -= 1;
        if *holders == 0 {
            // SAFETY: balances the timeBeginPeriod of the first guard.
            unsafe { windows::Win32::Media::timeEndPeriod(1) };
            set_timer_throttling(true);
        }
    }
}

/// `false`: Windows keeps the process's timer period while it has no
/// visible window. `true`: Windows decides again (its default). True when
/// Windows took the setting.
fn set_timer_throttling(system_decides: bool) -> bool {
    let control = if system_decides {
        0
    } else {
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control,
        StateMask: 0,
    };
    // SAFETY: a pointer to a live structure of the size given.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .is_ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn holders() -> usize {
        *HOLDERS.lock().unwrap()
    }

    // Other tests may hold guards meanwhile, hence the lower bounds.
    #[test]
    fn the_period_lasts_while_any_guard_lives() {
        let first = FineTimer::new();
        let second = FineTimer::new();
        assert!(holders() >= 2);
        drop(first);
        assert!(holders() >= 1);
        drop(second);
    }
}
