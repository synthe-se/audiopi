//! One sender's control connection: pairing, then the RTSP requests of a playback session.
//!
//! There is one sound card: the session that sets a stream up takes it from whichever had
//! it, by closing that one's connection. A sender that vanishes without closing its own is
//! found out by TCP keep-alive.

use super::{FEATURES, MODEL, Receiver, SOURCE_VERSION, fairplay};
use crate::audio::player::{self, Anchor, Player, Stream};
use crate::log::{debug, info};
use airplay::bplist::Value;
use airplay::dict;
use airplay::rtsp::{Connection, Headed, Request, Response};
use airplay::secure::Channel;
use airplay::srp::{PairSetup, SessionKey, Step};
use airplay::sync::lock;
use std::io::{self, Read};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// AirPlay's volume when the sender has not set one yet: −30 (quietest) … 0 dB.
const DEFAULT_VOLUME_DB: f32 = -15.0;
/// How long a port we opened waits for the sender to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A session's event connection: the sender connects to it and says nothing, we have no
/// events to send. It is closed with the session.
#[derive(Default)]
struct Events {
    stream: Mutex<Option<TcpStream>>,
    closed: AtomicBool,
}

impl Events {
    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let stream = lock(&self.stream).take();
        if let Some(s) = stream {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

struct Session<'a> {
    rx: &'a Receiver,
    /// Its number among the receiver's sessions
    id: u64,
    peer: String,
    /// Our address as this sender reaches it
    local_ip: IpAddr,
    /// The control connection, for a later session to shut down (see `take_over`)
    control: Option<TcpStream>,
    pair_setup: PairSetup,
    /// The pairing's shared secret, once paired
    secret: Option<SessionKey>,
    player: Option<Player>,
    volume_db: f32,
    /// NTP timing: the clock followed, and the flag that stops following it
    ntp: Option<(u64, Arc<AtomicBool>)>,
    events: Arc<Events>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some((_, stop)) = &self.ntp {
            stop.store(true, Ordering::Relaxed);
        }
        self.events.close();
        let mut playing = lock(&self.rx.playing);
        if playing.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *playing = None;
        }
    }
}

pub fn serve(rx: &Receiver, stream: TcpStream) {
    let peer = stream.peer_addr().map_or_else(|_| String::new(), |a| a.to_string());
    let _ = stream.set_nodelay(true);
    if let Err(e) = crate::net::keepalive(&stream) {
        info!("{peer}: keep-alive: {e}");
    }
    debug!("{peer}: connected");
    let mut s = Session {
        rx,
        id: rx.sessions.fetch_add(1, Ordering::Relaxed),
        peer,
        local_ip: stream.local_addr().map_or(IpAddr::V4(rx.id.ipv4), |a| a.ip()),
        control: stream.try_clone().ok(),
        pair_setup: PairSetup::default(),
        secret: None,
        player: None,
        volume_db: DEFAULT_VOLUME_DB,
        ntp: None,
        events: Arc::default(),
    };
    let mut conn = Connection::new(stream);
    loop {
        let req = match conn.read_request() {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                info!("{}: {e}", s.peer);
                break;
            }
        };
        let resp = s.handle(&req);
        if let Err(e) = conn.send(&req, &resp) {
            info!("{}: {e}", s.peer);
            break;
        }
        // Pair-setup's last reply goes out in clear; everything after it is encrypted.
        if !conn.encrypted()
            && let Some(secret) = &s.secret
        {
            conn.encrypt(Channel::control(secret, true));
        }
    }
    debug!("{}: closed", s.peer);
}

impl Session<'_> {
    fn handle(&mut self, req: &Request) -> Response {
        let routine = req.method == "GET_PARAMETER" || req.uri == "/feedback";
        if !routine {
            debug!("{}: {} {}", self.peer, req.method, req.uri);
        }
        match (req.method.as_str(), req.uri.as_str()) {
            ("GET", "/info") => self.info(req),
            ("POST", "/pair-setup") => match self.pair_setup.step(&req.body) {
                Step::Reply(b) => Response::octets(b),
                Step::Failed { reply, reason } => {
                    info!("{}: pair-setup: {reason}", self.peer);
                    Response::octets(reply)
                }
                Step::Done { reply, key } => {
                    debug!("{}: paired", self.peer);
                    self.secret = Some(key);
                    Response::octets(reply)
                }
            },
            ("POST", "/fp-setup") => {
                fairplay::reply(&req.body).map_or_else(|| Response::status(400), Response::octets)
            }
            ("POST", "/feedback" | "/command" | "/audioMode") | ("RECORD" | "SETPEERS" | "SETPEERSX", _) => {
                Response::ok()
            }
            ("SETUP", _) => req.plist().map_or_else(|| Response::status(400), |b| self.setup(&b)),
            ("SETRATEANCHORTIME", _) => {
                if let (Some(b), Some(p)) = (req.plist(), &self.player) {
                    let rate = b.get("rate").and_then(Value::as_u32).unwrap_or(0);
                    p.set_rate(rate, anchor(&b));
                }
                Response::ok()
            }
            ("FLUSHBUFFERED", _) => {
                if let (Some(b), Some(p)) = (req.plist(), &self.player) {
                    let until = b.get("flushUntilSeq").and_then(Value::as_u32).unwrap_or(0);
                    p.flush(b.get("flushFromSeq").and_then(Value::as_u32), until);
                }
                Response::ok()
            }
            ("FLUSH", _) => {
                if let Some(p) = &self.player {
                    p.pause();
                }
                Response::ok()
            }
            ("GET_PARAMETER", _) if req.text().contains("volume") => {
                Response::parameters(format!("volume: {:.6}\r\n", self.volume_db))
            }
            ("SET_PARAMETER", _) => {
                if let Some(db) = req.text().strip_prefix("volume:").and_then(|v| v.trim().parse().ok()) {
                    debug!("volume {db} dB");
                    self.volume_db = db;
                    if let Some(p) = &self.player {
                        p.set_volume(db);
                    }
                }
                Response::ok()
            }
            ("TEARDOWN", _) => {
                if self.player.take().is_some() {
                    info!("{}: stopped", self.peer);
                }
                Response::ok()
            }
            ("GET_PARAMETER", _) => Response::ok(),
            _ => {
                self.dump(req);
                Response::ok()
            }
        }
    }

    fn setup(&mut self, b: &Value) -> Response {
        let Some(streams) = b.get("streams").and_then(Value::as_array) else {
            return self.setup_session(b);
        };
        // Phase 2: the audio stream.
        let Some(s) = streams.first() else { return Response::status(400) };
        let kind = match s.get("type").and_then(Value::as_u64) {
            Some(103) => Stream::Buffered,
            Some(96) => Stream::Realtime,
            other => {
                info!("stream type {other:?} not supported");
                return Response::status(453);
            }
        };
        let Some(shk) = s.get("shk").and_then(Value::as_data).and_then(|d| <[u8; 32]>::try_from(d).ok())
        else {
            return Response::status(400);
        };
        let ntp_clock = self.ntp.as_ref().map(|(id, _)| *id);
        // The stream before this one, ours or another session's, lets go of the sound card.
        self.player = None;
        self.take_over();
        let (player, ports) = match Player::start(&self.rx.ptp, self.rx.card, &shk, kind, ntp_clock) {
            Ok(x) => x,
            Err(e) => {
                info!("player: {e}");
                return Response::status(500);
            }
        };
        info!("{}: {kind:?} stream", self.peer);
        player.set_volume(self.volume_db);
        self.player = Some(player);
        let mut stream = vec![
            ("type", Value::from(s.get("type").and_then(Value::as_u64).unwrap_or(0))),
            ("dataPort", ports.data.into()),
            ("controlPort", ports.control.into()),
        ];
        if kind == Stream::Buffered {
            stream.push(("audioBufferSize", player::AUDIO_BUFFER_SIZE.into()));
        }
        let stream = Value::Dict(stream.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
        Response::plist(&dict! { "streams" => Value::Array(vec![stream]) })
    }

    /// Makes this session the one that plays, ending the one that did.
    fn take_over(&self) {
        let Some(control) = self.control.as_ref().and_then(|c| c.try_clone().ok()) else { return };
        let previous = lock(&self.rx.playing).replace((self.id, control));
        if let Some((id, other)) = previous
            && id != self.id
        {
            info!("{}: taking over from another sender", self.peer);
            let _ = other.shutdown(Shutdown::Both);
        }
    }

    /// Phase 1: the timing protocol and an event channel.
    fn setup_session(&mut self, b: &Value) -> Response {
        let timing = b.get("timingProtocol").and_then(Value::as_str).unwrap_or("?");
        info!(
            "{}: session from {:?} ({}), timing {timing}",
            self.peer,
            b.get("name").and_then(Value::as_str).unwrap_or("?"),
            b.get("model").and_then(Value::as_str).unwrap_or("?"),
        );
        match timing {
            "PTP" => {}
            "NTP" => {
                let port = b.get("timingPort").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok());
                let sender =
                    self.peer.parse::<SocketAddr>().ok().zip(port).map(|(a, p)| SocketAddr::new(a.ip(), p));
                let Some(sender) = sender else { return Response::status(400) };
                if let Some((_, stop)) = self.ntp.take() {
                    stop.store(true, Ordering::Relaxed); // set up twice: one follower
                }
                let stop = Arc::new(AtomicBool::new(false));
                match crate::net::ntp::follow(Arc::clone(&self.rx.ptp), sender, Arc::clone(&stop)) {
                    Ok(id) => self.ntp = Some((id, stop)),
                    Err(e) => {
                        info!("ntp: {e}");
                        return Response::status(500);
                    }
                }
            }
            _ => return Response::status(453),
        }
        self.events.close();
        self.events = Arc::default();
        let Ok(event_port) = event_channel(Arc::clone(&self.events)) else { return Response::status(500) };
        let ip = Value::from(self.local_ip.to_string());
        Response::plist(&dict! {
            "eventPort" => event_port,
            "timingPort" => 0u8,
            "timingPeerInfo" => dict! { "Addresses" => Value::Array(vec![ip.clone()]), "ID" => ip },
        })
    }

    fn info(&self, req: &Request) -> Response {
        let wants_txt = req
            .plist()
            .as_ref()
            .and_then(|q| q.get("qualifier"))
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("txtAirPlay")));
        if wants_txt {
            return Response::plist(&dict! { "txtAirPlay" => self.rx.airplay_txt.clone() });
        }
        let id = &self.rx.id;
        Response::plist(&dict! {
            "deviceID" => id.device_id.clone(),
            "features" => FEATURES,
            "keepAliveLowPower" => true,
            "keepAliveSendStatsAsBody" => true,
            "model" => MODEL,
            "name" => id.name.clone(),
            "pi" => id.pairing_id.clone(),
            "pk" => id.public_key().to_vec(),
            "protocolVersion" => "1.1",
            "sourceVersion" => SOURCE_VERSION,
            "statusFlags" => 4u8,
        })
    }

    /// Logs a request we do not handle, to learn the sender's moves.
    fn dump(&self, req: &Request) {
        info!("{}: unhandled {} {}", self.peer, req.method, req.uri);
        for (k, v) in req.headers() {
            debug!("    {k}: {v}");
        }
        match req.plist() {
            Some(v) => debug!("    body: {v:?}"),
            None if !req.body.is_empty() => debug!("    body: {} bytes", req.body.len()),
            None => {}
        }
    }
}

/// SETRATEANCHORTIME's anchor: which RTP frame plays at which instant of which PTP clock.
fn anchor(b: &Value) -> Option<Anchor> {
    let rtp = b.get("rtpTime")?.as_u32()?;
    let secs = b.get("networkTimeSecs")?.as_u64()?;
    let clock_id = b.get("networkTimeTimelineID")?.as_int()?;
    // A 64-bit binary fraction of a second, sent as a signed integer: keep its bits.
    let frac = b.get("networkTimeFrac")?.as_int()?;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "reinterpreting 64 bits")]
    let (frac, clock_id) = (frac as u64, clock_id as u64);
    let nanos = ((frac >> 32) * 1_000_000_000) >> 32;
    Some(Anchor { rtp, net_ns: secs.checked_mul(1_000_000_000)?.checked_add(nanos)?, clock_id })
}

/// A TCP port that takes one connection and reads it to its end, or until `events` is
/// closed: the event channel (we have no events to send and need none of the sender's).
fn event_channel(events: Arc<Events>) -> io::Result<u16> {
    let listener = TcpListener::bind(("0.0.0.0", 0))?;
    let port = listener.local_addr()?.port();
    std::thread::Builder::new().name("events".into()).spawn(move || {
        let Ok(mut s) = crate::net::accept_within(&listener, CONNECT_TIMEOUT) else { return };
        if let Ok(clone) = s.try_clone() {
            *lock(&events.stream) = Some(clone);
        }
        // The session may have ended while this waited, before there was a stream to close.
        if events.closed.load(Ordering::Relaxed) {
            return;
        }
        let mut buf = [0u8; 1024];
        while s.read(&mut buf).is_ok_and(|n| n > 0) {}
    })?;
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_time() {
        let b = dict! {
            "rtpTime" => 1000u32,
            "networkTimeSecs" => 5u8,
            "networkTimeFrac" => Value::Int(i128::from(i64::MIN)), // 0x8000…: half a second
            "networkTimeTimelineID" => Value::Int(-1),
        };
        let a = anchor(&b).expect("a full anchor");
        assert_eq!((a.rtp, a.net_ns, a.clock_id), (1000, 5_500_000_000, u64::MAX));
    }
}
