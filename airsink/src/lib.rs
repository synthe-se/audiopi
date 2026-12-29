//! airsink: an AirPlay 2 speaker as the output of a system's own sound service.
//!
//! An application that captures what a device plays cannot tell the players how late the
//! speaker is, so image and sound drift apart. A sound service can: it knows its outputs'
//! delays and the players ask it. airsink is the far end of such an output. The service
//! writes PCM to one socket, as it would to a sound card, and whoever chooses the speaker
//! talks to another.
//!
//! The PCM socket: on connection airsink says how late the speaker is, four bytes, in
//! milliseconds, little-endian (0: no speaker); then it reads 44.1 kHz, 16-bit, stereo,
//! little-endian, at the pace of the clock, as a sound card would. With no speaker it still
//! reads, and drops: the writer never has to care.
//!
//! The control socket, a line each way: [`control::Request`], answered by `ok ...` or `error ...`.

pub mod control;
pub mod pcm;

use airsend::session::{Session, Volume};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The speaker being fed, if any.
#[derive(Default)]
pub struct Speaker {
    pub session: Option<Session>,
    /// For the control thread: a change of volume must not wait for the audio.
    pub volume: Option<Volume>,
    pub name: String,
    /// How long after it is sent a sample is heard, in milliseconds.
    pub latency_ms: u32,
    /// The speaker stopped answering: said once to who asks, then forgotten.
    pub gone: bool,
    /// Silence is sent in place of the sound: AirPlay's volume has a quietest, and no off.
    pub muted: bool,
}

pub type Shared = Arc<Mutex<Speaker>>;

/// A thread that panicked while holding the lock left nothing half-done that matters more
/// than going on playing.
pub fn lock(shared: &Shared) -> MutexGuard<'_, Speaker> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}
