//! A small mDNS responder (RFC 6762/6763). It publishes services and the host's address,
//! answers the questions it owns and nothing else, and announces itself at start, and again
//! when the interface's address changes (a new DHCP lease, a Wi-Fi dongle plugged back).

use crate::log::info;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const GROUP_ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(GROUP, PORT));

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CACHE_FLUSH: u16 = 0x8000;
const UNICAST_RESPONSE: u16 = 0x8000;
const FLAG_RESPONSE: u16 = 0x8000;
const FLAG_AUTHORITATIVE: u16 = 0x0400;
/// How often the interface's address is read again.
const ADDRESS_CHECK: Duration = Duration::from_secs(5);
/// Every record is announced this many times, a second apart.
const ANNOUNCES: u8 = 2;
const SECOND: Duration = Duration::from_secs(1);

/// One service: `<instance>.<service>.local` on `port`, with its TXT key=value pairs.
pub struct Service {
    pub instance: String,
    /// e.g. `_airplay._tcp`
    pub kind: &'static str,
    pub port: u16,
    pub txt: Vec<String>,
}

/// A TXT record's data: each string prefixed by its length.
pub fn txt_wire(txt: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for kv in txt {
        let kv = &kv.as_bytes()[..kv.len().min(255)];
        out.push(u8::try_from(kv.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(kv);
    }
    out
}

struct Record {
    /// Lowercase, dotted, without the final dot
    name: String,
    rtype: u16,
    /// Unique records (SRV, TXT, A) carry the cache-flush bit.
    unique: bool,
    ttl: u32,
    rdata: Vec<u8>,
}

pub struct Responder {
    sock: UdpSocket,
    /// The host's address first, then the services' records
    records: Vec<Record>,
    iface: String,
    ipv4: Ipv4Addr,
}

impl Responder {
    /// A responder on `iface`, whose address is `ipv4` for now.
    pub fn new(host: &str, iface: &str, ipv4: Ipv4Addr, services: &[Service]) -> io::Result<Self> {
        let host_name = format!("{host}.local");
        let record = |name: &str, rtype, unique, ttl, rdata| Record {
            name: name.to_lowercase(),
            rtype,
            unique,
            ttl,
            rdata,
        };
        let mut records = vec![record(&host_name, TYPE_A, true, 120, ipv4.octets().to_vec())];
        for s in services {
            let type_name = format!("{}.local", s.kind);
            let full = format!("{}.{type_name}", s.instance);
            let mut srv = vec![0, 0, 0, 0]; // priority, weight
            srv.extend_from_slice(&s.port.to_be_bytes());
            srv.extend_from_slice(&encode_name(&host_name));
            records.extend([
                record("_services._dns-sd._udp.local", TYPE_PTR, false, 4500, encode_name(&type_name)),
                record(&type_name, TYPE_PTR, false, 4500, encode_name(&full)),
                record(&full, TYPE_SRV, true, 120, srv),
                record(&full, TYPE_TXT, true, 4500, txt_wire(&s.txt)),
            ]);
        }
        let sock = multicast_socket()?;
        join(&sock, iface)?;
        // Reads wake up to announce and to look at the address.
        sock.set_read_timeout(Some(SECOND))?;
        Ok(Self { sock, records, iface: iface.to_owned(), ipv4 })
    }

    /// Announces every record, then answers questions forever, announcing again whenever
    /// the address changes.
    pub fn run(mut self) -> ! {
        let all: Vec<usize> = (0..self.records.len()).collect();
        let mut announces = ANNOUNCES;
        let mut announce_at = Instant::now();
        let mut checked = Instant::now();
        let mut buf = [0u8; 9000];
        loop {
            if announces > 0 && Instant::now() >= announce_at {
                let _ = self.sock.send_to(&self.message(0, &[], &all, &[]), GROUP_ADDR);
                announces -= 1;
                announce_at = Instant::now() + SECOND;
            }
            if let Ok((n, src)) = self.sock.recv_from(&mut buf)
                && let Some((reply, to)) = self.answer(&buf[..n], src)
            {
                let _ = self.sock.send_to(&reply, to);
            }
            if checked.elapsed() >= ADDRESS_CHECK {
                checked = Instant::now();
                if self.follow_address() {
                    announces = ANNOUNCES;
                }
            }
        }
    }

    /// Reads the interface's address again; true if it changed (the host's record then
    /// carries the new one). An interface that went away and came back is joined again.
    fn follow_address(&mut self) -> bool {
        // Already a member, most of the time: the kernel then says so, and nothing changes.
        let _ = join(&self.sock, &self.iface);
        match crate::identity::iface_ipv4(&self.iface) {
            Ok(ip) if ip != self.ipv4 => {
                info!("mdns: {} is now at {ip} (was {})", self.iface, self.ipv4);
                self.ipv4 = ip;
                if let Some(host) = self.records.first_mut() {
                    host.rdata = ip.octets().to_vec();
                }
                true
            }
            _ => false,
        }
    }

    fn answer(&self, msg: &[u8], src: SocketAddr) -> Option<(Vec<u8>, SocketAddr)> {
        let id = be16(msg, 0)?;
        if be16(msg, 2)? & FLAG_RESPONSE != 0 {
            return None;
        }
        let mut pos = 12;
        let mut answers = Vec::new();
        let mut questions = Vec::new();
        let mut unicast = false;
        for _ in 0..be16(msg, 4)? {
            let start = pos;
            let name = read_name(msg, &mut pos)?;
            let (qtype, qclass) = (be16(msg, pos)?, be16(msg, pos + 2)?);
            pos += 4;
            let before = answers.len();
            for (i, r) in self.records.iter().enumerate() {
                if r.name == name && (qtype == r.rtype || qtype == TYPE_ANY) && !answers.contains(&i) {
                    answers.push(i);
                }
            }
            if answers.len() > before {
                unicast |= qclass & UNICAST_RESPONSE != 0;
                questions.push(&msg[start..pos]);
            }
        }
        if answers.is_empty() {
            return None;
        }
        // A PTR answer brings the instance's SRV and TXT, and the host's address.
        let mut extra = Vec::new();
        for &i in &answers {
            if self.records[i].rtype == TYPE_PTR {
                let target = read_name(&self.records[i].rdata, &mut 0)?;
                for (j, r) in self.records.iter().enumerate() {
                    if r.name == target && !answers.contains(&j) && !extra.contains(&j) {
                        extra.push(j);
                    }
                }
            }
        }
        if !answers.iter().chain(&extra).any(|&i| self.records[i].rtype == TYPE_A) {
            extra.push(0);
        }
        if src.port() == PORT {
            let to = if unicast { src } else { GROUP_ADDR };
            Some((self.message(0, &[], &answers, &extra), to))
        } else {
            // A one-shot resolver: unicast reply, its id, its questions echoed.
            Some((self.message(id, &questions, &answers, &extra), src))
        }
    }

    fn message(&self, id: u16, questions: &[&[u8]], answers: &[usize], extra: &[usize]) -> Vec<u8> {
        let count = |n: usize| u16::try_from(n).unwrap_or(u16::MAX).to_be_bytes();
        let mut out = Vec::with_capacity(1024);
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&(FLAG_RESPONSE | FLAG_AUTHORITATIVE).to_be_bytes());
        out.extend_from_slice(&count(questions.len()));
        out.extend_from_slice(&count(answers.len()));
        out.extend_from_slice(&count(0));
        out.extend_from_slice(&count(extra.len()));
        for q in questions {
            out.extend_from_slice(q);
        }
        for r in answers.iter().chain(extra).map(|&i| &self.records[i]) {
            out.extend_from_slice(&encode_name(&r.name));
            out.extend_from_slice(&r.rtype.to_be_bytes());
            let class = if r.unique { CLASS_IN | CACHE_FLUSH } else { CLASS_IN };
            out.extend_from_slice(&class.to_be_bytes());
            out.extend_from_slice(&r.ttl.to_be_bytes());
            out.extend_from_slice(&count(r.rdata.len()));
            out.extend_from_slice(&r.rdata);
        }
        out
    }
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Encodes a dotted name. An instance label (before the first `._`) is kept whole: it may
/// hold dots of its own; service and domain labels never do.
fn encode_name(name: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len() + 2);
    let mut label = |l: &str| {
        let l = &l.as_bytes()[..l.len().min(63)];
        out.push(u8::try_from(l.len()).unwrap_or(63));
        out.extend_from_slice(l);
    };
    let rest = match name.find("._") {
        Some(i) if !name.starts_with('_') => {
            label(&name[..i]);
            &name[i + 1..]
        }
        _ => name,
    };
    rest.split('.').for_each(label);
    out.push(0);
    out
}

/// Reads a possibly compressed name at `*pos`, lowercased and dotted, and moves `*pos` past
/// it.
fn read_name(msg: &[u8], pos: &mut usize) -> Option<String> {
    let mut labels: Vec<String> = Vec::new();
    let mut p = *pos;
    let mut jumped = false;
    for _ in 0..128 {
        let len = usize::from(*msg.get(p)?);
        if len == 0 {
            if !jumped {
                *pos = p + 1;
            }
            return Some(labels.join(".").to_lowercase());
        }
        if len & 0xC0 == 0xC0 {
            if !jumped {
                *pos = p + 2;
            }
            jumped = true;
            p = ((len & 0x3F) << 8) | usize::from(*msg.get(p + 1)?);
            continue;
        }
        labels.push(String::from_utf8_lossy(msg.get(p + 1..p + 1 + len)?).into_owned());
        p += 1 + len;
    }
    None // a pointer loop
}

#[cfg(target_os = "linux")]
fn multicast_socket() -> io::Result<UdpSocket> {
    use super::setsockopt;
    use std::os::fd::FromRawFd;

    // std cannot set SO_REUSEPORT before bind, and the port is shared with any other
    // responder on the machine.
    // SAFETY: socket() returns a new descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a socket we own; UdpSocket closes it on drop, errors included.
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let one: libc::c_int = 1;
    setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one)?;
    setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, &one)?;
    let addr = libc::sockaddr_in {
        sin_family: libc::sa_family_t::try_from(libc::AF_INET).unwrap_or_default(),
        sin_port: PORT.to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    let len = libc::socklen_t::try_from(size_of_val(&addr)).unwrap_or_default();
    // SAFETY: `addr` is a valid sockaddr_in of `len` bytes.
    if unsafe { libc::bind(fd, (&raw const addr).cast(), len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    setsockopt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, &255 as &libc::c_int)?;
    Ok(sock)
}

/// Joins the mDNS group on `iface` and sends through it. By the interface's index, not its
/// address: the membership then outlives a change of address.
#[cfg(target_os = "linux")]
fn join(sock: &UdpSocket, iface: &str) -> io::Result<()> {
    use super::setsockopt;
    use std::os::fd::AsRawFd;

    let name = std::ffi::CString::new(iface).map_err(io::Error::other)?;
    // SAFETY: `name` is a NUL-terminated string, alive for the call.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error());
    }
    let mreq = libc::ip_mreqn {
        imr_multiaddr: libc::in_addr { s_addr: u32::from(GROUP).to_be() },
        imr_address: libc::in_addr { s_addr: 0 },
        imr_ifindex: libc::c_int::try_from(index).map_err(io::Error::other)?,
    };
    let fd = sock.as_raw_fd();
    setsockopt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, &mreq)?;
    setsockopt(fd, libc::IPPROTO_IP, libc::IP_ADD_MEMBERSHIP, &mreq)
}

#[cfg(not(target_os = "linux"))]
fn multicast_socket() -> io::Result<UdpSocket> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "the mDNS responder needs Linux"))
}

#[cfg(not(target_os = "linux"))]
fn join(_sock: &UdpSocket, _iface: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "the mDNS responder needs Linux"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for name in ["audiopi.local", "_airplay._tcp.local", "Salon v2.0._airplay._tcp.local"] {
            assert_eq!(read_name(&encode_name(name), &mut 0).as_deref(), Some(name.to_lowercase().as_str()));
        }
    }

    #[test]
    fn compressed_name() {
        let mut msg = encode_name("_raop._tcp.local");
        let at = msg.len();
        msg.extend_from_slice(&[1, b'x', 0xC0, 0]);
        let mut pos = at;
        assert_eq!(read_name(&msg, &mut pos).as_deref(), Some("x._raop._tcp.local"));
        assert_eq!(pos, msg.len());
    }

    #[test]
    fn pointer_loop_is_rejected() {
        assert_eq!(read_name(&[0xC0, 0], &mut 0), None);
    }

    #[test]
    fn txt_wire_prefixes_lengths() {
        assert_eq!(txt_wire(&["a=1".into(), "bc".into()]), b"\x03a=1\x02bc");
    }
}
