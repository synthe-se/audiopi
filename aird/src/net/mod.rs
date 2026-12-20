//! Network services that are not AirPlay's own: discovery and clock following.

pub mod mdns;
pub mod ntp;
pub mod ptp;

use std::io;
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub fn setsockopt<T>(fd: libc::c_int, level: libc::c_int, opt: libc::c_int, val: &T) -> io::Result<()> {
    let len = libc::socklen_t::try_from(size_of::<T>()).unwrap_or_default();
    // SAFETY: `val` is a live T of `len` bytes, the type the option expects.
    if unsafe { libc::setsockopt(fd, level, opt, std::ptr::from_ref(val).cast(), len) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Has the kernel probe a connection that says nothing, and end it when its peer is gone
/// (after about 25 s). A sender that walks out of the Wi-Fi closes nothing: without this
/// its session, and the sound card with it, would be held for ever.
#[cfg(target_os = "linux")]
pub fn keepalive(stream: &TcpStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let fd = stream.as_raw_fd();
    let options: [(libc::c_int, libc::c_int, libc::c_int); 4] = [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 10),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 5),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3),
    ];
    options.iter().try_for_each(|(level, opt, value)| setsockopt(fd, *level, *opt, value))
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps, reason = "mirrors the Linux signature")]
pub const fn keepalive(_stream: &TcpStream) -> io::Result<()> {
    Ok(())
}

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
