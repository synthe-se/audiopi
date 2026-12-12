//! Following a sender's clock over AirPlay's NTP timing (when it does not speak PTP): a
//! timing request (RTP payload type 0x52) to its timing port about once a second, the reply
//! (0x53) giving its receive and transmit times. The sample with the shortest round trip
//! among the last few is the one trusted; its offset goes into the PTP registry under the
//! session's own clock id, so the player cannot tell the two protocols apart.

use super::ptp::Ptp;
use crate::clock::now_ns;
use crate::log::{debug, info};
use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(1);
/// The first requests go faster, to have an offset before the first sync packet.
const FIRST: u32 = 4;
const WINDOW: usize = 8;

/// A 64-bit NTP timestamp (seconds since 1900, binary fraction) in nanoseconds.
pub const fn ntp_ns(t: u64) -> u64 {
    (t >> 32) * 1_000_000_000 + (((t & 0xFFFF_FFFF) * 1_000_000_000) >> 32)
}

/// A clock id for a sender's NTP clock: its address, marked as not a PTP identity.
pub fn clock_id(sender: SocketAddr) -> u64 {
    let ip = match sender.ip() {
        std::net::IpAddr::V4(v4) => u64::from(u32::from(v4)),
        std::net::IpAddr::V6(v6) => u64::from_be_bytes(v6.octets()[8..].try_into().unwrap_or_default()),
    };
    0x4E54_5000_0000_0000 ^ ip // "NTP\0" …
}

/// Follows `sender`'s clock until `stop` is set, in the background.
pub fn follow(ptp: Arc<Ptp>, sender: SocketAddr, stop: Arc<AtomicBool>) -> std::io::Result<u64> {
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    sock.connect(sender)?;
    let id = clock_id(sender);
    std::thread::Builder::new().name("ntp".into()).spawn(move || {
        let mut samples: VecDeque<(u64, i64)> = VecDeque::new(); // (round trip, offset)
        let mut sent = 0u32;
        while !stop.load(Ordering::Relaxed) {
            if let Some(sample) = exchange(&sock) {
                if samples.len() == WINDOW {
                    samples.pop_front();
                }
                samples.push_back(sample);
                if let Some(&(rtt, offset)) = samples.iter().min_by_key(|s| s.0) {
                    if !ptp.has(id) {
                        info!("ntp: following {sender}'s clock (round trip {} µs)", rtt / 1000);
                    }
                    ptp.set(id, offset);
                }
            } else {
                debug!("ntp: no reply from {sender}");
            }
            sent += 1;
            std::thread::sleep(if sent < FIRST { INTERVAL / 4 } else { INTERVAL });
        }
    })?;
    Ok(id)
}

/// One request and its reply: (round trip, sender − local) in ns.
fn exchange(sock: &UdpSocket) -> Option<(u64, i64)> {
    let mut req = [0u8; 32];
    req[0] = 0x80;
    req[1] = 0xd2;
    req[3] = 0x07;
    let t0 = now_ns();
    req[24..32].copy_from_slice(&t0.to_be_bytes()); // echoed back as is
    sock.send(&req).ok()?;
    let mut res = [0u8; 64];
    let n = sock.recv(&mut res).ok()?;
    let t3 = now_ns();
    if n < 32 || res[1] & 0x7F != 0x53 || res[8..16] != req[24..32] {
        return None;
    }
    let word = |at: usize| u64::from_be_bytes(res[at..at + 8].try_into().unwrap_or_default());
    let (t1, t2) = (ntp_ns(word(16)), ntp_ns(word(24)));
    let rtt = t3.saturating_sub(t0).saturating_sub(t2.saturating_sub(t1));
    // offset = ((t1 − t0) + (t2 − t3)) / 2
    let offset = (i128::from(t1) - i128::from(t0) + i128::from(t2) - i128::from(t3)) / 2;
    Some((rtt, i64::try_from(offset).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_to_ns() {
        assert_eq!(ntp_ns((3 << 32) | (1 << 31)), 3_500_000_000);
    }

    #[test]
    fn clock_ids_differ_from_ptp_ones() {
        let a = clock_id("192.168.1.165:7010".parse().expect("addr"));
        assert_ne!(a, clock_id("192.168.1.166:7010".parse().expect("addr")));
        assert_eq!(a >> 48, 0x4E54);
    }
}
