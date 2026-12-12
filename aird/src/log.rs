//! Logging to stderr: `info!` always, `debug!` with `-v`.

use std::sync::atomic::{AtomicBool, Ordering};

static VERBOSE: AtomicBool = AtomicBool::new(false);

pub fn set_verbose(on: bool) {
    VERBOSE.store(on, Ordering::Relaxed);
}

pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

macro_rules! info {
    ($($arg:tt)*) => { eprintln!("aird: {}", format_args!($($arg)*)) };
}

macro_rules! debug {
    ($($arg:tt)*) => {
        if $crate::log::verbose() {
            eprintln!("aird: {}", format_args!($($arg)*));
        }
    };
}

pub(crate) use {debug, info};
