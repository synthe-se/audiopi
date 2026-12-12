//! Network services that are not AirPlay's own: discovery and clock following.

pub mod mdns;
pub mod ntp;
pub mod ptp;

use std::io;
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// Accepts one connection, giving up after `timeout`.
pub fn accept_within(listener: &TcpListener, timeout: Duration) -> io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false)?;
                return Ok(s);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}
