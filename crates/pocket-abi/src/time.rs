//! The clocks pocket reads: std's, or with the `web` feature the page's,
//! since std has no clock on wasm32-unknown-unknown. Off that target
//! `web-time` re-exports std's, so the types are the same either way.

#[cfg(not(feature = "web"))]
pub use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(feature = "web")]
pub use web_time::{Duration, Instant, SystemTime, UNIX_EPOCH};
