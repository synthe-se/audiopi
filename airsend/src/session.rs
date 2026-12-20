//! One AirPlay 2 session, sender side, the way OwnTone runs it with NTP timing:
//!
//! `GET /info` → transient pair-setup (M1, M3) → encrypted from here → `SETUP` (session,
//! NTP) → `RECORD` → `SETUP` (realtime stream, ALAC) → volume → packets over UDP, a sync
//! packet every second, `/feedback` every two → `TEARDOWN`.
//!
//! The receiver is given up for gone when it lets a request wait [`REPLY_TIMEOUT`]: audio
//! goes over UDP, which would not notice; [`Session::push`] fails from then on.
//!
//! Audio is pushed in ([`Session::push`]), at whatever pace and in whatever chunks it comes:
//! a capture delivers bursts, a file reader paces itself. The packet sent now is to be heard
//! `latency` frames later; sync packets tell the receiver so on an idealised timeline, the
//! start plus frames over rate, that follows the wall clock slowly, so that bursty input
//! does not make the timeline jitter.

use crate::alac;
use crate::ntp;
use airplay::bplist::Value;
use airplay::dict;
use airplay::random;
use airplay::rtsp::{Body, Client, Headed, Reply};
use airplay::secure::Channel;
use airplay::srp::{PairClient, SessionKey};
use airplay::sync::lock;
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use std::io::{self, Read};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The stream's sample rate (AirPlay's realtime ALAC is 44.1 kHz).
pub const RATE: u32 = 44_100;
/// Frames between sending a packet and hearing it, by default (2 s, as Apple's senders).
pub const DEFAULT_LATENCY: u32 = 88_200;
/// The shortest latency asked for (0.25 s): below it, Wi-Fi jitter is heard.
pub const MIN_LATENCY: u32 = 11_025;
const SYNC_EVERY: u64 = RATE as u64;
/// How far (frames) the pushed audio may fall behind the wall clock before silence fills in.
const MAX_GAP: u64 = RATE as u64 / 10;
/// Past this (frames), the timeline starts anew instead: a process held up for an hour
/// must not send an hour of silence in one burst.
const MAX_FILL: u64 = RATE as u64 * 2;
const FEEDBACK_EVERY: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A receiver that lets a request wait this long is gone.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How fast the idealised timeline follows the wall clock, per packet (~10 s time constant).
const FOLLOW: f64 = 1.0 / 1250.0;
/// The most it moves per packet: 1 ms a second. A clock drifts by hundredths of that, while
/// a receiver takes a sync point moved by a few ms for a jump and starts over; a capture's
/// bursts must not get there.
#[expect(clippy::cast_precision_loss, reason = "a small constant")]
const MAX_SLEW_NS: f64 = 1_000_000.0 * alac::FRAMES as f64 / RATE as f64;
/// AirPlay's ALAC 44.1 kHz, 16-bit, stereo (`audioFormat` bit 18).
const AUDIO_FORMAT_ALAC_44100_16_2: u32 = 0x4_0000;
const COMPRESSION_ALAC: u8 = 2;
const STREAM_REALTIME: u8 = 96;
const RTP_AUDIO: u8 = 0x60;
const RTP_MARKER: u8 = 0x80;
const SYNC_NTP: u8 = 0xd4;

/// How the session presents itself.
pub struct Options {
    /// The name the receiver shows
    pub name: String,
    /// −30 (quietest) … 0 dB
    pub volume_db: f32,
    /// Frames between sending and hearing ([`MIN_LATENCY`] at least)
    pub latency: u32,
}

/// Upper-case hex of `bytes`, `sep` between them.
fn hex(bytes: &[u8], sep: &str) -> String {
    use std::fmt::Write as _;
    bytes.iter().enumerate().fold(String::with_capacity(bytes.len() * 3), |mut s, (i, b)| {
        let _ = write!(s, "{}{b:02X}", if i == 0 { "" } else { sep });
        s
    })
}

fn uuid() -> String {
    let mut b = random::<16>();
    b[6] = (b[6] & 0x0F) | 0x40; // version 4
    b[8] = (b[8] & 0x3F) | 0x80; // RFC 4122 variant
    let hex = hex(&b, "");
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

fn check(what: &str, reply: Reply) -> io::Result<Reply> {
    if reply.status == 200 {
        Ok(reply)
    } else {
        Err(io::Error::other(format!("{what}: {} {}", reply.status, reply.text())))
    }
}

/// The receiver's ports for the stream.
struct StreamPorts {
    data: u16,
    control: u16,
}

/// What the receiver says about itself (`GET /info`).
pub struct ReceiverInfo {
    pub name: String,
    pub model: String,
    pub features: u64,
}

/// A playing session. Dropping it tears the session down.
pub struct Session {
    rtsp: Arc<Mutex<Client>>,
    uri: String,
    stream: Stream,
    /// Frames pushed but not yet a full packet
    pending: Vec<i16>,
    pub receiver: ReceiverInfo,
    /// Ends the session's threads (clock, feedback, events)
    stop: Arc<AtomicBool>,
    /// Set once the receiver has let a request wait too long, or its connection broke
    gone: Arc<AtomicBool>,
    /// The event connection, shut down with the session
    events: Arc<Mutex<Option<TcpStream>>>,
}

impl Session {
    /// Connects to the receiver at `addr` (its RTSP port, 7000), pairs and sets the stream up.
    ///
    /// # Errors
    ///
    /// Network errors, and any refusal from the receiver (with its status).
    pub fn open(addr: SocketAddr, opts: &Options) -> io::Result<Self> {
        let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(REPLY_TIMEOUT))?;
        tcp.set_write_timeout(Some(REPLY_TIMEOUT))?;
        let local_ip = tcp.local_addr()?.ip();
        let instance = hex(&random::<8>(), "");
        let remote = u32::from_be_bytes(random::<4>()).to_string();
        let mut rtsp = Client::new(
            tcp,
            &[
                ("User-Agent", "AirPlay/381.13"),
                ("X-Apple-Client-Name", &opts.name),
                ("Client-Instance", &instance),
                ("DACP-ID", &instance),
                ("Active-Remote", &remote),
            ],
        );
        let info = check("GET /info", rtsp.request("GET", "/info", &[], &Body::None)?)?;
        let info = info.plist().unwrap_or(Value::Dict(Vec::new()));
        let text = |k| info.get(k).and_then(Value::as_str).unwrap_or("?").to_owned();
        let receiver = ReceiverInfo {
            name: text("name"),
            model: text("model"),
            features: info.get("features").and_then(Value::as_u64).unwrap_or(0),
        };

        let key = pair(&mut rtsp)?;

        // Our clock, for the receiver to follow
        let timing = UdpSocket::bind((local_ip, 0))?;
        let timing_port = timing.local_addr()?.port();
        // From here on, whatever fails stops the threads started so far.
        let stop = Stop(Arc::new(AtomicBool::new(false)));
        let clock_stop = Arc::clone(&stop.0);
        std::thread::Builder::new().name("ntp".into()).spawn(move || ntp::serve(&timing, &clock_stop))?;

        let uri = format!("rtsp://{}/{}", addr.ip(), u64::from_be_bytes(random::<8>()));
        let events = Arc::new(Mutex::new(None));
        if let Some(port) = setup_session(&mut rtsp, &uri, &opts.name, timing_port)? {
            follow_events(SocketAddr::new(addr.ip(), port), Arc::clone(&events), Arc::clone(&stop.0));
        }
        let (first_seq, first_rtp) = (u16::from_be_bytes(random::<2>()), u32::from_be_bytes(random::<4>()));
        let rtp_info = format!("seq={first_seq};rtptime={first_rtp}");
        check(
            "RECORD",
            rtsp.request("RECORD", &uri, &[("Range", "npt=0-"), ("RTP-Info", &rtp_info)], &Body::None)?,
        )?;
        let control = UdpSocket::bind((local_ip, 0))?;
        let latency = opts.latency.max(MIN_LATENCY);
        let ports = setup_stream(&mut rtsp, &uri, &key, control.local_addr()?.port(), latency)?;
        set_volume(&mut rtsp, &uri, opts.volume_db)?;

        let rtsp = Arc::new(Mutex::new(rtsp));
        let gone = Arc::new(AtomicBool::new(false));
        feedback(Arc::clone(&rtsp), Arc::clone(&stop.0), Arc::clone(&gone))?;
        let stream = Stream {
            data: UdpSocket::bind((local_ip, 0))?,
            control,
            data_to: SocketAddr::new(addr.ip(), ports.data),
            control_to: SocketAddr::new(addr.ip(), ports.control),
            aead: ChaCha20Poly1305::new(&Key::try_from(&key[..32]).map_err(io::Error::other)?),
            ssrc: u32::from_be_bytes(random::<4>()),
            seq: first_seq,
            rtp: first_rtp,
            sent: 0,
            start: None,
            follow_ns: 0.0,
            resync: false,
            latency,
        };
        let pending = Vec::with_capacity(alac::FRAMES * 2);
        Ok(Self { rtsp, uri, stream, pending, receiver, stop: stop.disarm(), gone, events })
    }

    /// Sends interleaved stereo samples (44.1 kHz, 16-bit), any number of them: full
    /// packets go out at once, the rest waits for the next push.
    ///
    /// # Errors
    ///
    /// The socket's; `ConnectionAborted` once the receiver has stopped answering.
    pub fn push(&mut self, samples: &[i16]) -> io::Result<()> {
        if self.gone.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the receiver no longer answers"));
        }
        let packet = alac::FRAMES * 2;
        self.fill_gap()?;
        let mut rest = samples;
        if !self.pending.is_empty() {
            let take = (packet - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.pending.len() < packet {
                return Ok(());
            }
            self.send_pending()?;
        }
        let mut chunks = rest.chunks_exact(packet);
        for chunk in &mut chunks {
            self.stream.send(chunk)?;
        }
        self.pending.extend_from_slice(chunks.remainder());
        Ok(())
    }

    /// Sends the pending packet (full by now), keeping its buffer for the next one.
    fn send_pending(&mut self) -> io::Result<()> {
        let full = std::mem::take(&mut self.pending);
        let sent = self.stream.send(&full);
        self.pending = full;
        self.pending.clear();
        sent
    }

    /// A capture delivers nothing while nothing plays: the timeline must not fall behind
    /// the wall clock meanwhile, or the receiver sees it jump when sound comes back. Past
    /// `MAX_GAP`, silence fills the gap; past `MAX_FILL`, the timeline starts anew.
    fn fill_gap(&mut self) -> io::Result<()> {
        let behind = self.stream.behind();
        if behind <= MAX_GAP {
            return Ok(());
        }
        if behind > MAX_FILL {
            self.pending.clear();
            self.stream.rebase();
            return Ok(());
        }
        let packet = alac::FRAMES * 2;
        let mut frames = usize::try_from(behind).unwrap_or(usize::MAX);
        if !self.pending.is_empty() {
            let pad = packet - self.pending.len();
            self.pending.resize(packet, 0);
            self.send_pending()?;
            frames = frames.saturating_sub(pad / 2);
        }
        let silence = vec![0i16; packet];
        for _ in 0..frames / alac::FRAMES {
            self.stream.send(&silence)?;
        }
        Ok(())
    }

    /// Changes the volume: −30 (quietest) … 0 dB.
    ///
    /// # Errors
    ///
    /// The socket's, or the receiver's refusal.
    pub fn set_volume(&self, db: f32) -> io::Result<()> {
        self.volume().set(db)
    }

    /// A handle on the volume alone, for another thread: a change is a round trip, and the
    /// audio must not wait for it.
    #[must_use]
    pub fn volume(&self) -> Volume {
        Volume { rtsp: Arc::clone(&self.rtsp), uri: self.uri.clone(), gone: Arc::clone(&self.gone) }
    }

    /// Sends what is pending (padded), waits for what was sent to be heard, and tears down.
    ///
    /// # Errors
    ///
    /// The socket's.
    pub fn finish(mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            self.stream.send(&pending)?;
        }
        std::thread::sleep(Duration::from_millis(
            u64::from(self.stream.latency) * 1000 / u64::from(RATE) + 300,
        ));
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let events = lock(&self.events).take();
        if let Some(events) = events {
            let _ = events.shutdown(Shutdown::Both);
        }
        // A receiver that is gone would only make this wait.
        if !self.gone.load(Ordering::Relaxed) {
            let _ = lock(&self.rtsp).request("TEARDOWN", &self.uri, &[], &Body::None);
        }
    }
}

/// The flag that ends a session's threads, set if the session is given up before it is
/// built.
struct Stop(Arc<AtomicBool>);

impl Stop {
    /// The session is built: the flag is its own from now on.
    fn disarm(self) -> Arc<AtomicBool> {
        let flag = Arc::clone(&self.0);
        std::mem::forget(self);
        flag
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The volume of a [`Session`], from any thread.
pub struct Volume {
    rtsp: Arc<Mutex<Client>>,
    uri: String,
    gone: Arc<AtomicBool>,
}

impl Volume {
    /// Changes the volume: −30 (quietest) … 0 dB.
    ///
    /// # Errors
    ///
    /// The connection's, or the receiver's refusal.
    pub fn set(&self, db: f32) -> io::Result<()> {
        if self.gone.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the receiver no longer answers"));
        }
        let reply = volume_request(&mut lock(&self.rtsp), &self.uri, db)
            .inspect_err(|_| self.gone.store(true, Ordering::Relaxed))?;
        check("SET_PARAMETER", reply).map(drop)
    }
}

fn volume_request(rtsp: &mut Client, uri: &str, db: f32) -> io::Result<Reply> {
    let volume = format!("volume: {:.6}\r\n", db.clamp(-30.0, 0.0));
    rtsp.request("SET_PARAMETER", uri, &[], &Body::Text(&volume))
}

fn set_volume(rtsp: &mut Client, uri: &str, db: f32) -> io::Result<()> {
    check("SET_PARAMETER", volume_request(rtsp, uri, db)?).map(drop)
}

/// `POST /feedback` every two seconds, the session's keep-alive, until `stop`. One that
/// gets no reply says the receiver is `gone`.
fn feedback(rtsp: Arc<Mutex<Client>>, stop: Arc<AtomicBool>, gone: Arc<AtomicBool>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("feedback".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(FEEDBACK_EVERY);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if lock(&rtsp).request("POST", "/feedback", &[], &Body::None).is_err() {
                    gone.store(true, Ordering::Relaxed);
                    break;
                }
            }
        })
        .map(drop)
}

/// Transient pair-setup; from its success on, the connection is encrypted.
fn pair(rtsp: &mut Client) -> io::Result<SessionKey> {
    let hkp = [("X-Apple-HKP", "4")];
    let (mut pairing, m1) = PairClient::start();
    let m2 = check("pair-setup M1", rtsp.request("POST", "/pair-setup", &hkp, &Body::Octets(&m1))?)?;
    let m3 = pairing.m3(&m2.body).map_err(io::Error::other)?;
    let m4 = check("pair-setup M3", rtsp.request("POST", "/pair-setup", &hkp, &Body::Octets(&m3))?)?;
    let key = pairing.finish(&m4.body).map_err(io::Error::other)?;
    rtsp.encrypt(Channel::control(&key, false));
    Ok(key)
}

/// The session's `SETUP`: NTP timing on `timing_port`. Returns the receiver's event port.
fn setup_session(rtsp: &mut Client, uri: &str, name: &str, timing_port: u16) -> io::Result<Option<u16>> {
    let device_id = hex(&random::<6>(), ":");
    let session_uuid = uuid();
    let setup = dict! {
        "deviceID" => device_id.clone(),
        "macAddress" => device_id,
        "sessionUUID" => session_uuid.clone(),
        "sessionCorrelationUUID" => session_uuid,
        "groupUUID" => uuid(),
        "groupContainsGroupLeader" => false,
        "name" => name,
        "model" => "airsend",
        "sourceVersion" => "381.13",
        "timingPort" => timing_port,
        "timingProtocol" => "NTP",
    };
    let reply = check(
        "SETUP (session)",
        rtsp.request("SETUP", uri, &[("X-Apple-ProtocolVersion", "1")], &Body::Plist(&setup))?,
    )?;
    Ok(reply
        .plist()
        .and_then(|p| p.get("eventPort").and_then(Value::as_u64))
        .and_then(|p| u16::try_from(p).ok()))
}

fn setup_stream(
    rtsp: &mut Client,
    uri: &str,
    key: &[u8],
    control_port: u16,
    latency: u32,
) -> io::Result<StreamPorts> {
    let stream = dict! {
        "audioFormat" => AUDIO_FORMAT_ALAC_44100_16_2,
        "audioMode" => "default",
        "controlPort" => control_port,
        "ct" => COMPRESSION_ALAC,
        "isMedia" => true,
        "latencyMax" => latency.max(DEFAULT_LATENCY),
        "latencyMin" => MIN_LATENCY,
        "shk" => key[..32].to_vec(),
        "spf" => u32::try_from(alac::FRAMES).unwrap_or(352),
        "sr" => RATE,
        "type" => STREAM_REALTIME,
        "supportsDynamicStreamID" => false,
        "streamConnectionID" => u32::from_be_bytes(random::<4>()),
    };
    let body = dict! { "streams" => Value::Array(vec![stream]) };
    let reply = check("SETUP (stream)", rtsp.request("SETUP", uri, &[], &Body::Plist(&body))?)?;
    let plist = reply.plist().ok_or_else(|| io::Error::other("SETUP (stream): no plist"))?;
    let s = plist.get("streams").and_then(Value::as_array).and_then(<[Value]>::first);
    let port = |k| s.and_then(|s| s.get(k)).and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok());
    match (port("dataPort"), port("controlPort")) {
        (Some(data), Some(control)) => Ok(StreamPorts { data, control }),
        _ => Err(io::Error::other(format!("SETUP (stream): no ports in {plist:?}"))),
    }
}

/// Connects to the receiver's event port and reads it to its end, in the background. The
/// receiver reads its end the same way: the connection is left in `slot`, for the session
/// to shut down when it ends.
fn follow_events(addr: SocketAddr, slot: Arc<Mutex<Option<TcpStream>>>, stop: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new().name("events".into()).spawn(move || {
        let Ok(mut s) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else { return };
        if let Ok(clone) = s.try_clone() {
            *lock(&slot) = Some(clone);
        }
        // The session may have ended while this connected, before the slot was filled.
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let mut buf = [0u8; 1024];
        while s.read(&mut buf).is_ok_and(|n| n > 0) {}
    });
}

/// The realtime stream: RTP over UDP, payloads encrypted with the session key.
struct Stream {
    data: UdpSocket,
    control: UdpSocket,
    data_to: SocketAddr,
    control_to: SocketAddr,
    aead: ChaCha20Poly1305,
    ssrc: u32,
    seq: u16,
    rtp: u32,
    /// Frames sent so far
    sent: u64,
    /// The idealised timeline: when frame 0 was sent, and how far the wall clock has drifted
    /// from start + frames / rate
    start: Option<Duration>,
    follow_ns: f64,
    /// The timeline moved: the next packet says so with a sync packet of its own
    resync: bool,
    /// Frames between sending and hearing
    latency: u32,
}

impl Stream {
    /// How many frames the timeline is behind the wall clock (0 before the first packet).
    fn behind(&self) -> u64 {
        let Some(start) = self.start else { return 0 };
        let elapsed = ntp::now().saturating_sub(start);
        let due = u64::try_from(elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000).unwrap_or(u64::MAX);
        due.saturating_sub(self.sent)
    }

    /// Starts the timeline anew: the next packet is sent on time again, and the receiver is
    /// told at once where the timeline now stands.
    fn rebase(&mut self) {
        let played = Duration::from_nanos(self.sent * 1_000_000_000 / u64::from(RATE));
        self.start = Some(ntp::now().saturating_sub(played));
        self.follow_ns = 0.0;
        self.resync = true;
    }

    /// Sends one packet (a sync packet first, every second).
    fn send(&mut self, samples: &[i16]) -> io::Result<()> {
        let now = ntp::now();
        let start = *self.start.get_or_insert(now);
        // Where the timeline puts this packet, and how far the wall clock is from it
        let ideal = start + Duration::from_nanos(self.sent * 1_000_000_000 / u64::from(RATE));
        #[expect(clippy::cast_precision_loss, reason = "drifts are far below 2⁵² ns")]
        let drift = now.as_nanos() as f64 - ideal.as_nanos() as f64;
        self.follow_ns += ((drift - self.follow_ns) * FOLLOW).clamp(-MAX_SLEW_NS, MAX_SLEW_NS);
        if std::mem::take(&mut self.resync) || self.sent % SYNC_EVERY < alac::FRAMES as u64 {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a few ms either way"
            )]
            let at = if self.follow_ns >= 0.0 {
                ideal + Duration::from_nanos(self.follow_ns as u64)
            } else {
                ideal.saturating_sub(Duration::from_nanos((-self.follow_ns) as u64))
            };
            self.sync(at)?;
        }
        self.packet(&alac::encode(samples))?;
        let frames = u32::try_from(samples.len() / 2).unwrap_or(0);
        self.rtp = self.rtp.wrapping_add(frames);
        self.sent += u64::from(frames);
        Ok(())
    }

    /// `[0x80|M, 0xd4, 0, 7] [rtp − latency] [NTP time] [rtp]`: the frame being sent at
    /// `at` is heard `latency` frames later.
    fn sync(&self, at: Duration) -> io::Result<()> {
        let mut p = [0u8; 20];
        p[0] = if self.sent == 0 { 0x90 } else { 0x80 };
        p[1] = SYNC_NTP;
        p[3] = 7;
        p[4..8].copy_from_slice(&self.rtp.wrapping_sub(self.latency).to_be_bytes());
        p[8..16].copy_from_slice(&ntp::ntp64(at).to_be_bytes());
        p[16..20].copy_from_slice(&self.rtp.to_be_bytes());
        self.control.send_to(&p, self.control_to).map(drop)
    }

    /// `header (12) | ChaCha20-Poly1305(payload) | tag (16) | nonce (8)`, the header's
    /// timestamp and SSRC as AAD.
    fn packet(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut p = Vec::with_capacity(12 + payload.len() + 24);
        p.push(0x80);
        p.push(if self.sent == 0 { RTP_AUDIO | RTP_MARKER } else { RTP_AUDIO });
        p.extend_from_slice(&self.seq.to_be_bytes());
        p.extend_from_slice(&self.rtp.to_be_bytes());
        p.extend_from_slice(&self.ssrc.to_be_bytes());
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&self.sent.to_le_bytes());
        p.extend_from_slice(payload);
        let (head, body) = p.split_at_mut(12);
        let tag = self
            .aead
            .encrypt_inout_detached(&Nonce::from(nonce), &head[4..12], body.into())
            .map_err(|_| io::Error::other("encryption"))?;
        p.extend_from_slice(&tag);
        p.extend_from_slice(&nonce[4..]);
        self.seq = self.seq.wrapping_add(1);
        self.data.send_to(&p, self.data_to).map(drop)
    }
}
