//! The local monotonic clock, in nanoseconds since its first reading: what PTP offsets and
//! playback instants are expressed against.

use std::sync::OnceLock;
use std::time::Instant;

static BASE: OnceLock<Instant> = OnceLock::new();

pub fn now_ns() -> u64 {
    // u64 nanoseconds last 584 years of uptime.
    u64::try_from(BASE.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}
