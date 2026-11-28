//! v6cast-runtime: connects the network engine to the media pipeline.

#![forbid(unsafe_code)]

pub mod clock;
pub mod config;
pub mod error;

pub use clock::{Clock, ManualClock, SharedClock, SystemClock};
pub use config::{HostConfig, ViewerConfig};
pub use error::{ConfigError, Result, RuntimeError};
