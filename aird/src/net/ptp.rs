//! A PTP (IEEE 1588) follower, as little of it as AirPlay needs (after nqptp): listen on
//! ports 319 (`Sync`) and 320 (`Follow_Up`, `Announce`) and, from each `Sync`/`Follow_Up` pair of a
//! sender's clock, derive that clock's offset to ours. Path delay is not measured (one hop
//! on a LAN): the offset kept is the largest recent sample, the one least delayed.
//!
//! A sender that announces its clock but sends no Sync is woken up as nqptp does it: an
//! Announce from us claiming a better priority, then one claiming a worse one.

use crate::clock::now_ns;
use crate::log::{debug, info};
use airplay::sync::lock;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};

const EVENT_PORT: u16 = 319;
const GENERAL_PORT: u16 = 320;
const MSG_SYNC: u8 = 0x0;
const MSG_FOLLOW_UP: u8 = 0x8;
const MSG_ANNOUNCE: u8 = 0xB;
const HEADER_LEN: usize = 34;
const ANNOUNCE_LEN: usize = 64;
/// Offset samples kept: about a second of Syncs at 8 per second.
const WINDOW: usize = 8;
/// A clock with no `Follow_Up` for this long is no longer trusted.
const STALE_NS: u64 = 5_000_000_000;
/// A sample this far from the previous one means the clock was stepped: start over.
const STEP_NS: i64 = 1_000_000_000;

#[derive(Default)]
struct Source {
    sync_seq: Option<u16>,
    sync_rx_ns: u64,
    /// Woken since its last Sync: one wake-up per silence, another once it has gone quiet
    /// again after sending some.
    woken: bool,
}

#[derive(Default)]
struct Clock {
    samples: VecDeque<i64>,
    offset_ns: i64,
    updated_ns: u64,
}

impl Clock {
    fn fresh(&self, now: u64) -> bool {
        !self.samples.is_empty() && now.saturating_sub(self.updated_ns) < STALE_NS
    }

    fn add(&mut self, sample: i64, rx: u64, id: u64, ip: IpAddr) {
        if self.samples.back().is_some_and(|&s| (s - sample).abs() > STEP_NS) {
            self.samples.clear();
        }
        if self.samples.is_empty() {
            info!("ptp: following clock {id:016x} at {ip}");
        }
        if self.samples.len() == WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        self.offset_ns = self.samples.iter().copied().max().unwrap_or(sample);
        self.updated_ns = rx;
    }
}

#[derive(Default)]
struct State {
    sources: HashMap<IpAddr, Source>,
    clocks: HashMap<u64, Clock>,
}

impl State {
    /// Takes in one message; returns the priorities to wake its clock with, if it should be.
    fn record(&mut self, h: &Header, msg: &[u8], ip: IpAddr, rx: u64) -> Option<(u8, u8)> {
        let source = self.sources.entry(ip).or_default();
        match h.kind {
            MSG_SYNC => {
                source.sync_seq = Some(h.seq);
                source.sync_rx_ns = rx;
                source.woken = false;
                None
            }
            MSG_FOLLOW_UP => {
                let origin = msg.get(HEADER_LEN..HEADER_LEN + 10).and_then(timestamp_ns);
                if let Some(origin) = origin
                    && source.sync_seq == Some(h.seq)
                {
                    let sample =
                        origin + h.correction_ns - i64::try_from(source.sync_rx_ns).unwrap_or(i64::MAX);
                    self.clocks.entry(h.clock_id).or_default().add(sample, rx, h.clock_id, ip);
                }
                None
            }
            MSG_ANNOUNCE if msg.len() >= ANNOUNCE_LEN => {
                let followed = self.clocks.get(&h.clock_id).is_some_and(|c| c.fresh(rx));
                (!followed && !std::mem::replace(&mut source.woken, true)).then(|| (msg[47], msg[52]))
            }
            _ => None,
        }
    }
}

pub struct Ptp {
    st: Mutex<State>,
    general: UdpSocket,
    clock_id: u64,
}

/// The fields of a PTP header we use.
struct Header {
    kind: u8,
    correction_ns: i64,
    clock_id: u64,
    seq: u16,
}

impl Header {
    fn parse(m: &[u8]) -> Option<Self> {
        let m: &[u8; HEADER_LEN] = m.get(..HEADER_LEN)?.try_into().ok()?;
        let corr: [u8; 8] = m[8..16].try_into().ok()?;
        let id: [u8; 8] = m[20..28].try_into().ok()?;
        Some(Self {
            kind: m[0] & 0x0F,
            // nanoseconds × 2¹⁶
            correction_ns: i64::from_be_bytes(corr) >> 16,
            clock_id: u64::from_be_bytes(id),
            seq: u16::from_be_bytes([m[30], m[31]]),
        })
    }
}

impl Ptp {
    /// Binds the two PTP ports (root only) and starts listening on them.
    pub fn start(mac: [u8; 6]) -> io::Result<Arc<Self>> {
        let event = UdpSocket::bind(("0.0.0.0", EVENT_PORT))?;
        let general = UdpSocket::bind(("0.0.0.0", GENERAL_PORT))?;
        // EUI-64 from the MAC, as PTP clock identities are made
        let id = [mac[0], mac[1], mac[2], 0xFF, 0xFE, mac[3], mac[4], mac[5]];
        let ptp = Arc::new(Self {
            st: Mutex::default(),
            general: general.try_clone()?,
            clock_id: u64::from_be_bytes(id),
        });
        for sock in [event, general] {
            let p = Arc::clone(&ptp);
            std::thread::Builder::new().name("ptp".into()).spawn(move || p.listen(&sock))?;
        }
        Ok(ptp)
    }

    /// A registry that listens to nothing, for tests to `set` clocks in.
    #[cfg(test)]
    pub fn for_tests() -> Arc<Self> {
        let general = UdpSocket::bind(("127.0.0.1", 0)).expect("a UDP socket");
        Arc::new(Self { st: Mutex::default(), general, clock_id: 0 })
    }

    /// Records an offset measured by other means (NTP timing) for `clock_id`.
    pub fn set(&self, clock_id: u64, offset_ns: i64) {
        let now = now_ns();
        let mut st = lock(&self.st);
        let c = st.clocks.entry(clock_id).or_default();
        c.samples.clear();
        c.samples.push_back(offset_ns);
        c.offset_ns = offset_ns;
        c.updated_ns = now;
        drop(st);
    }

    /// Whether `clock_id` is followed now.
    pub fn has(&self, clock_id: u64) -> bool {
        self.offset(clock_id).is_some()
    }

    /// `clock_id`'s time minus ours, if that clock is followed.
    pub fn offset(&self, clock_id: u64) -> Option<i64> {
        let st = lock(&self.st);
        st.clocks.get(&clock_id).filter(|c| c.fresh(now_ns())).map(|c| c.offset_ns)
    }

    fn listen(&self, sock: &UdpSocket) -> ! {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, src)) = sock.recv_from(&mut buf) else { continue };
            let rx = now_ns();
            self.handle(&buf[..n], src.ip(), rx);
        }
    }

    fn handle(&self, msg: &[u8], ip: IpAddr, rx: u64) {
        let Some(h) = Header::parse(msg) else { return };
        let wake = lock(&self.st).record(&h, msg, ip, rx);
        if let Some((priority1, priority2)) = wake {
            debug!("ptp: waking clock {:016x} at {ip}", h.clock_id);
            self.wake(ip, priority1, priority2);
        }
    }

    /// nqptp's awakening: our Announce with priority1 − 1, then + 1, to the clock's port 320.
    fn wake(&self, ip: IpAddr, priority1: u8, priority2: u8) {
        let mut m = [0u8; ANNOUNCE_LEN];
        m[0] = 0x10 | MSG_ANNOUNCE;
        m[1] = 0x02; // PTP v2
        m[2..4].copy_from_slice(&u16::try_from(ANNOUNCE_LEN).unwrap_or_default().to_be_bytes());
        m[6..8].copy_from_slice(&0x0408u16.to_be_bytes());
        m[20..28].copy_from_slice(&self.clock_id.to_be_bytes());
        m[28..30].copy_from_slice(&32776u16.to_be_bytes());
        m[32] = 0x05;
        m[33] = 0xFE;
        m[44..46].copy_from_slice(&37u16.to_be_bytes()); // UTC offset
        m[48..52].copy_from_slice(&0xF8FE_436Au32.to_be_bytes()); // clock quality
        m[52] = priority2;
        m[53..61].copy_from_slice(&self.clock_id.to_be_bytes());
        m[63] = 160; // internal oscillator
        let dest = SocketAddr::new(ip, GENERAL_PORT);
        for p1 in [priority1.saturating_sub(1).max(1), priority1.saturating_add(1).min(254)] {
            m[47] = p1;
            let _ = self.general.send_to(&m, dest);
        }
    }
}

/// A PTP timestamp: 48-bit seconds, 32-bit nanoseconds.
fn timestamp_ns(b: &[u8]) -> Option<i64> {
    let b: &[u8; 10] = b.try_into().ok()?;
    let secs = u64::from_be_bytes([0, 0, b[0], b[1], b[2], b[3], b[4], b[5]]);
    let nanos = u64::from(u32::from_be_bytes([b[6], b[7], b[8], b[9]]));
    i64::try_from(secs * 1_000_000_000 + nanos).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(timestamp_ns(&[0, 0, 0, 0, 0, 2, 0, 0, 0, 5]), Some(2_000_000_005));
        assert_eq!(timestamp_ns(&[0; 9]), None);
    }

    #[test]
    fn header() {
        let mut m = [0u8; HEADER_LEN];
        m[0] = 0x18;
        m[8..16].copy_from_slice(&(3i64 << 16).to_be_bytes());
        m[20..28].copy_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        m[30..32].copy_from_slice(&7u16.to_be_bytes());
        let h = Header::parse(&m).expect("a full header");
        assert_eq!(
            (h.kind, h.correction_ns, h.clock_id, h.seq),
            (MSG_FOLLOW_UP, 3, 0x0102_0304_0506_0708, 7)
        );
    }
}
