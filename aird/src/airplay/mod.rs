//! The AirPlay 2 receiver: what it advertises, and the control connections it serves.

mod fairplay;
mod session;

use crate::identity::{Identity, hex};
use crate::log::info;
use crate::net::mdns::{self, Service};
use crate::net::ptp::Ptp;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

const PORT: u16 = 7000;

/// AirPlay feature bits (TXT `features`: low then high 32 bits), shairport-sync's set: audio
/// (9), redundant audio (11), FairPlay authentication (14, see `fairplay`), audio formats (18,
/// 19, 20, 22), unified advertiser info (30), buffered audio (38), PTP (40, 41), HomeKit
/// pairing and access control (46, 47), transient pairing (48).
pub const FEATURES: u64 = 0x1_C340_405C_4A00;
const SOURCE_VERSION: &str = "366.0";
const MODEL: &str = "aird";

/// What every connection needs to know about the receiver.
pub struct Receiver {
    pub id: Identity,
    /// The `_airplay._tcp` TXT record in wire format (`GET /info`'s `txtAirPlay`)
    pub airplay_txt: Vec<u8>,
    pub ptp: Arc<Ptp>,
    pub card: u32,
    /// Numbers the control connections
    pub sessions: AtomicU64,
    /// The session that has the sound card, and its control connection: a newer one shuts
    /// it down to take the card over.
    pub playing: Mutex<Option<(u64, TcpStream)>>,
}

/// Publishes the receiver and serves senders, forever.
pub fn run(name: &str, iface: Option<&str>, key_path: &Path, card: u32) -> io::Result<()> {
    let id = Identity::load(name, iface, key_path)?;
    info!("{} ({}.local) at {}, device id {}", id.name, id.host, id.ipv4, id.device_id);

    let (airplay, raop) = services(&id);
    let airplay_txt = mdns::txt_wire(&airplay.txt);
    let responder = mdns::Responder::new(&id.host, &id.iface, id.ipv4, &[airplay, raop])?;
    let listener = TcpListener::bind(("0.0.0.0", PORT))?;
    let ptp = Ptp::start(id.mac)?;
    std::thread::Builder::new().name("mdns".into()).spawn(move || responder.run())?;

    let rx = Arc::new(Receiver {
        id,
        airplay_txt,
        ptp,
        card,
        sessions: AtomicU64::new(0),
        playing: Mutex::new(None),
    });
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let rx = Arc::clone(&rx);
                std::thread::Builder::new().name("rtsp".into()).spawn(move || session::serve(&rx, stream))?;
            }
            Err(e) => info!("accept: {e}"),
        }
    }
    Ok(())
}

/// The two services senders look for: AirPlay 2 and its RAOP audio twin.
fn services(id: &Identity) -> (Service, Service) {
    let features = format!("0x{:X},0x{:X}", FEATURES & 0xFFFF_FFFF, FEATURES >> 32);
    let pk = hex(&id.public_key());
    let airplay = Service {
        instance: id.name.clone(),
        kind: "_airplay._tcp",
        port: PORT,
        txt: vec![
            "acl=0".into(),
            format!("deviceid={}", id.device_id),
            format!("features={features}"),
            "flags=0x4".into(),
            format!("gid={}", id.pairing_id),
            "gcgl=0".into(),
            format!("model={MODEL}"),
            "protovers=1.1".into(),
            format!("pi={}", id.pairing_id),
            format!("pk={pk}"),
            "rsf=0x0".into(),
            format!("srcvers={SOURCE_VERSION}"),
            "vv=2".into(),
        ],
    };
    let raop = Service {
        instance: format!("{}@{}", id.device_id.replace(':', ""), id.name),
        kind: "_raop._tcp",
        port: PORT,
        txt: vec![
            "cn=0,1".into(),
            "da=true".into(),
            "et=0,4".into(),
            format!("ft={features}"),
            format!("am={MODEL}"),
            "md=0,1,2".into(),
            format!("pk={pk}"),
            "sf=0x4".into(),
            "tp=UDP".into(),
            "vn=65537".into(),
            format!("vs={SOURCE_VERSION}"),
        ],
    };
    (airplay, raop)
}
