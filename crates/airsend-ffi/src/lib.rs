//! airsend's sender engine as Kotlin and Swift see it, through `BoltFFI`: a [`Sender`] that
//! connects to a receiver, takes captured audio, and stops.
#![allow(clippy::empty_enums, reason = "BoltFFI's scaffolding declares one")]

use airsend::session::{Options, Session, Volume};
use boltffi::{error, export};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Mutex, PoisonError};

boltffi::scaffolding!();

/// Why a call failed.
#[error]
#[derive(Debug)]
pub enum SenderError {
    /// The receiver's address does not resolve.
    Resolve { host: String },
    /// Network trouble, or a refusal from the receiver.
    Io { message: String },
    /// The sender was stopped.
    Stopped,
}

impl std::fmt::Display for SenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resolve { host } => write!(f, "cannot resolve {host}"),
            Self::Io { message } => f.write_str(message),
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for SenderError {}

impl From<std::io::Error> for SenderError {
    fn from(e: std::io::Error) -> Self {
        Self::Io { message: e.to_string() }
    }
}

/// One session with one receiver.
#[export]
pub struct Sender {
    session: Mutex<Option<Session>>,
    /// Apart from the session: a volume change must not hold up `push`.
    volume: Mutex<Option<Volume>>,
    receiver: String,
}

#[export]
impl Sender {
    /// Connects to `host` (an address or a name) on `port` (7000), pairs and sets up the
    /// stream; the receiver then shows `name`, and plays what is pushed `latency_ms` later
    /// (250 at least).
    ///
    /// # Errors
    ///
    /// [`SenderError::Resolve`] for an unknown host, [`SenderError::Io`] when the receiver
    /// cannot be reached or refuses.
    pub fn connect(
        host: String,
        port: u16,
        name: String,
        volume_db: f32,
        latency_ms: u32,
    ) -> Result<Self, SenderError> {
        let addr: SocketAddr = (host.as_str(), port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.find(SocketAddr::is_ipv4))
            .ok_or(SenderError::Resolve { host })?;
        let latency = latency_ms.saturating_mul(airsend::session::RATE) / 1000;
        let session = Session::open(addr, &Options { name, volume_db, latency })?;
        let receiver = session.receiver.name.clone();
        let volume = session.volume();
        Ok(Self { session: Mutex::new(Some(session)), volume: Mutex::new(Some(volume)), receiver })
    }

    /// The receiver's name, as it gave it.
    pub fn receiver_name(&self) -> String {
        self.receiver.clone()
    }

    /// Streams interleaved stereo samples, 44.1 kHz, 16-bit, as they are captured.
    ///
    /// # Errors
    ///
    /// [`SenderError::Stopped`] after [`Sender::stop`], [`SenderError::Io`] when sending fails.
    #[expect(clippy::needless_pass_by_value, reason = "BoltFFI hands arrays over owned")]
    pub fn push(&self, samples: Vec<i16>) -> Result<(), SenderError> {
        let mut s = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        s.as_mut().ok_or(SenderError::Stopped)?.push(&samples).map_err(Into::into)
    }

    /// The receiver's volume: −30 (quietest) … 0 dB.
    ///
    /// # Errors
    ///
    /// [`SenderError::Stopped`] after [`Sender::stop`], [`SenderError::Io`] when the receiver
    /// cannot be reached or refuses.
    pub fn set_volume(&self, db: f32) -> Result<(), SenderError> {
        let v = self.volume.lock().unwrap_or_else(PoisonError::into_inner);
        v.as_ref().ok_or(SenderError::Stopped)?.set(db).map_err(Into::into)
    }

    /// Ends the session at once (what was sent and not yet heard is dropped).
    pub fn stop(&self) {
        drop(self.volume.lock().unwrap_or_else(PoisonError::into_inner).take());
        drop(self.session.lock().unwrap_or_else(PoisonError::into_inner).take());
    }
}
