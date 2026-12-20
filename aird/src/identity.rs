//! Who the receiver is: its name, its device id (the interface's MAC), its IPv4 address and
//! its long-term Ed25519 key (kept in a file, created at the first start).

use ed25519_dalek::SigningKey;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::net::Ipv4Addr;
use std::path::Path;
use std::{fs, ptr};

pub struct Identity {
    /// The name senders list
    pub name: String,
    /// mDNS host label: `<host>.local`
    pub host: String,
    /// `AA:BB:CC:DD:EE:FF`
    pub device_id: String,
    pub mac: [u8; 6],
    /// The interface senders reach us through
    pub iface: String,
    /// Its address at the start; the mDNS responder follows it from there
    pub ipv4: Ipv4Addr,
    pub key: SigningKey,
    /// UUID-shaped id derived from the public key (TXT `pi`, `gid`)
    pub pairing_id: String,
}

impl Identity {
    /// Reads the identity of `iface` (by default the interface of the default route),
    /// waiting for it to have an address: on Wi-Fi, DHCP finishes after we start.
    pub fn load(name: &str, iface: Option<&str>, key_path: &Path) -> io::Result<Self> {
        let (iface, ipv4) = wait_for_address(iface);
        let mac = read_mac(&iface)?;
        let device_id = mac.map(|b| format!("{b:02X}")).join(":");
        let key = load_or_create_key(key_path)?;
        let pk = key.verifying_key().to_bytes();
        let pairing_id = [&pk[0..4], &pk[4..6], &pk[6..8], &pk[8..10], &pk[10..16]].map(hex).join("-");
        let host = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect();
        Ok(Self { name: name.to_owned(), host, device_id, mac, iface, ipv4, key, pairing_id })
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The interface of the IPv4 default route, from `/proc/net/route`.
fn default_route_iface() -> Option<String> {
    let table = fs::read_to_string("/proc/net/route").ok()?;
    table.lines().skip(1).find_map(|l| {
        let mut f = l.split_whitespace();
        let (iface, dest) = (f.next()?, f.next()?);
        (dest == "00000000").then(|| iface.to_owned())
    })
}

fn wait_for_address(iface: Option<&str>) -> (String, Ipv4Addr) {
    let mut said = false;
    loop {
        let name = iface.map(str::to_owned).or_else(default_route_iface);
        if let Some(name) = name
            && let Ok(ip) = iface_ipv4(&name)
        {
            return (name, ip);
        }
        if !std::mem::replace(&mut said, true) {
            crate::log::info!(
                "waiting for {}",
                iface.map_or_else(|| "a default route".into(), |i| format!("an address on {i}"))
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn read_mac(iface: &str) -> io::Result<[u8; 6]> {
    let text = fs::read_to_string(format!("/sys/class/net/{iface}/address"))?;
    let bad = || io::Error::other(format!("{iface}: bad MAC address {text:?}"));
    let mut mac = [0u8; 6];
    let mut parts = text.trim().split(':');
    for b in &mut mac {
        *b = u8::from_str_radix(parts.next().ok_or_else(bad)?, 16).map_err(|_| bad())?;
    }
    if parts.next().is_some() {
        return Err(bad());
    }
    Ok(mac)
}

pub fn iface_ipv4(iface: &str) -> io::Result<Ipv4Addr> {
    let mut list: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: getifaddrs allocates a list into `list`; it is freed below.
    if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = None;
    let mut cur = list;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned, alive until freeifaddrs.
        let ifa = unsafe { &*cur };
        // SAFETY: ifa_name is a NUL-terminated string owned by the list.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
        if name.to_bytes() == iface.as_bytes() && !ifa.ifa_addr.is_null() {
            // SAFETY: ifa_addr is non-null and points to a sockaddr of the list.
            let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
            if family == libc::AF_INET {
                // SAFETY: an AF_INET address is a sockaddr_in.
                let sin = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_in>() };
                found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                break;
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `list` came from getifaddrs and is not used after this.
    unsafe { libc::freeifaddrs(list) };
    found.ok_or_else(|| io::Error::other(format!("{iface}: no IPv4 address")))
}

fn load_or_create_key(path: &Path) -> io::Result<SigningKey> {
    match fs::read(path) {
        Ok(seed) => <[u8; 32]>::try_from(seed.as_slice())
            .map(|s| SigningKey::from_bytes(&s))
            .map_err(|_| io::Error::other(format!("{}: not a 32-byte key", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            use std::os::unix::fs::OpenOptionsExt;
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).map_err(io::Error::other)?;
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(&seed)?;
            Ok(SigningKey::from_bytes(&seed))
        }
        Err(e) => Err(e),
    }
}
