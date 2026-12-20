//! The sender's clock, as AirPlay's NTP timing reads it, and the responder the receiver
//! queries it through (RTP payload types 0x52 request, 0x53 reply).

use std::io;
use std::net::UdpSocket;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Seconds from the NTP era (1900) to the Unix epoch.
const NTP_UNIX: u64 = 2_208_988_800;

static BASE: OnceLock<(Instant, Duration)> = OnceLock::new();

/// Now on our clock: wall time at the first reading, then monotonic from there (no jumps).
pub fn now() -> Duration {
    let (start, unix) = BASE
        .get_or_init(|| (Instant::now(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()));
    *unix + start.elapsed()
}

/// A time as a 64-bit NTP timestamp: seconds since 1900, then a binary fraction.
#[must_use]
pub fn ntp64(t: Duration) -> u64 {
    let secs = (t.as_secs() + NTP_UNIX) << 32;
    let frac = (u64::from(t.subsec_nanos()) << 32) / 1_000_000_000;
    secs | frac
}

/// Answers the receiver's timing requests on `sock`, until `stop` is set.
///
/// # Errors
///
/// The socket's.
pub fn serve(sock: &UdpSocket, stop: &AtomicBool) -> io::Result<()> {
    // Wakes up to notice the stop.
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut req = [0u8; 128];
    while !stop.load(Ordering::Relaxed) {
        let (n, peer) = match sock.recv_from(&mut req) {
            Ok(x) => x,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            Err(e) => return Err(e),
        };
        let received = ntp64(now());
        if n != 32 || req[0] != 0x80 || req[1] != 0xd2 {
            continue;
        }
        let mut res = [0u8; 32];
        res[0] = 0x80;
        res[1] = 0xd3;
        res[2] = req[2];
        res[8..16].copy_from_slice(&req[24..32]); // the request's transmit time, echoed
        res[16..24].copy_from_slice(&received.to_be_bytes());
        res[24..32].copy_from_slice(&ntp64(now()).to_be_bytes());
        sock.send_to(&res, peer)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_timestamps() {
        assert_eq!(ntp64(Duration::from_millis(500)), (NTP_UNIX << 32) | (1 << 31));
        assert!(now() > Duration::from_secs(1_700_000_000), "wall-clock based");
    }

    #[test]
    fn answers_timing_requests() {
        let server = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let addr = server.local_addr().expect("addr");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = std::sync::Arc::clone(&stop);
        let serving = std::thread::spawn(move || serve(&server, &stopped));
        let client = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let mut req = [0u8; 32];
        req[..3].copy_from_slice(&[0x80, 0xd2, 7]);
        req[24..32].copy_from_slice(&42u64.to_be_bytes());
        client.send_to(&req, addr).expect("send");
        let mut res = [0u8; 32];
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        assert_eq!(client.recv(&mut res).expect("reply"), 32);
        assert_eq!(&res[..3], &[0x80, 0xd3, 7]);
        assert_eq!(&res[8..16], &42u64.to_be_bytes());
        assert!(
            u64::from_be_bytes(res[24..32].try_into().unwrap_or_default())
                >= ntp64(Duration::from_secs(1_700_000_000))
        );
        stop.store(true, Ordering::Relaxed);
        assert!(serving.join().expect("the responder's thread").is_ok(), "it ends with the session");
    }
}
