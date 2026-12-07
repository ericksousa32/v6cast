//! The v6cast application: share a screen or watch one.

// A release build on Windows opens no console window next to the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    match v6cast_ui::shell::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("v6cast: {e}");
            ExitCode::FAILURE
        }
    }
}
