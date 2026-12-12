//! Playing a stream on time.
//!
//! Buffered streams (type 103) push encrypted packets ahead over TCP, and SETRATEANCHORTIME
//! says which RTP timestamp is to be heard at which instant of the sender's PTP clock.
//! Realtime streams (type 96) send ALAC over UDP, and anchor themselves with sync packets
//! on the control port. Either way the packets are queued, and each plays at its instant:
//!
//! ```text
//! local time = anchor time + (ts − anchor ts) / rate − PTP offset
//! ```
//!
//! Playback starts with as much silence as puts the first frame on its instant. After that
//! the output's real position (now + ALSA delay) is checked against where it should be, and
//! the error trimmed one sample at a time (one dropped or doubled per packet, up to about
//! 1000 ppm), or by starting over when it grows too large.

use crate::clock::now_ns;
use crate::log::{debug, info};
use crate::net::ptp::Ptp;
use airplay::sync::{lock, wait, wait_timeout};
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::decoder::{self, Decoder};

/// What the sender may push ahead of playback, in bytes of encoded audio.
pub const AUDIO_BUFFER_SIZE: u32 = 4 * 1024 * 1024;
/// Drift worth trimming, and drift worth starting over for (ns).
const TRIM_NS: i64 = 1_000_000;
const RESYNC_NS: i64 = 50_000_000;
/// The first frame must still be this far ahead when playback starts (ns).
const START_MARGIN_NS: u64 = 40_000_000;
/// Socket reads wake up this often to notice a stop.
const POLL: Duration = Duration::from_millis(500);
/// Realtime sync packets: PTP (215) and NTP (212) ones, and shairport-sync's latency
/// correction for the PTP ones (frames).
const SYNC_PTP: u8 = 215;
const SYNC_NTP: u8 = 212;
const REALTIME_FUDGE: u32 = 11_025;
/// Unity gain in Q16.
const UNITY: i32 = 1 << 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Buffered,
    Realtime,
}

pub struct Ports {
    pub data: u16,
    pub control: u16,
}

#[derive(Clone, Copy)]
pub struct Anchor {
    pub rtp: u32,
    /// Instant on the sender's PTP clock (ns)
    pub net_ns: u64,
    pub clock_id: u64,
}

struct Frame {
    seq: u32,
    ts: u32,
    ssrc: u32,
    data: Vec<u8>,
}

struct State {
    frames: VecDeque<Frame>,
    bytes: usize,
    anchor: Option<Anchor>,
    playing: bool,
    /// Bumped by whatever breaks continuity (flush, new anchor, pause): the output then
    /// starts over.
    generation: u64,
    gain_q16: i32,
    stop: bool,
}

struct Inner {
    st: Mutex<State>,
    cv: Condvar,
    ptp: Arc<Ptp>,
    aead: ChaCha20Poly1305,
    card: u32,
    /// The buffered stream's connection, shut down on stop to end its reader.
    data: Mutex<Option<TcpStream>>,
}

pub struct Player {
    inner: Arc<Inner>,
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().name(name.into()).spawn(f).map(drop)
}

impl Player {
    /// Opens the stream's data and control ports and starts its threads.
    /// `ntp_clock`: the clock id NTP timing follows, when the sender uses it.
    pub fn start(
        ptp: &Arc<Ptp>,
        card: u32,
        shk: &[u8; 32],
        kind: Stream,
        ntp_clock: Option<u64>,
    ) -> io::Result<(Self, Ports)> {
        let inner = Arc::new(Inner {
            st: Mutex::new(State {
                frames: VecDeque::new(),
                bytes: 0,
                anchor: None,
                playing: false,
                generation: 0,
                gain_q16: UNITY,
                stop: false,
            }),
            cv: Condvar::new(),
            ptp: Arc::clone(ptp),
            aead: ChaCha20Poly1305::new(&Key::from(*shk)),
            card,
            data: Mutex::new(None),
        });
        let control = UdpSocket::bind(("0.0.0.0", 0))?;
        control.set_read_timeout(Some(POLL))?;
        let ports = Ports { data: 0, control: control.local_addr()?.port() };
        let ports = match kind {
            Stream::Realtime => {
                let sock = UdpSocket::bind(("0.0.0.0", 0))?;
                sock.set_read_timeout(Some(POLL))?;
                let data = sock.local_addr()?.port();
                let (rx, sync) = (Arc::clone(&inner), Arc::clone(&inner));
                spawn("audio-rx", move || rx.receive_udp(&sock))?;
                spawn("audio-sync", move || sync.sync_packets(&control, ntp_clock))?;
                Ports { data, ..ports }
            }
            Stream::Buffered => {
                let listener = TcpListener::bind(("0.0.0.0", 0))?;
                let data = listener.local_addr()?.port();
                let (rx, ctl) = (Arc::clone(&inner), Arc::clone(&inner));
                spawn("audio-rx", move || rx.accept_tcp(&listener))?;
                // Nothing we need arrives on the buffered stream's control port.
                spawn("audio-ctl", move || ctl.drain(&control))?;
                Ports { data, ..ports }
            }
        };
        let out = Arc::clone(&inner);
        spawn("audio-out", move || Output::new(&out).run())?;
        Ok((Self { inner }, ports))
    }

    /// Rate 1: play, the anchor (if given) saying when; rate 0: pause.
    pub fn set_rate(&self, rate: u32, anchor: Option<Anchor>) {
        if let Some(a) = anchor {
            debug!("rate {rate}, rtp {} at {} on clock {:016x}", a.rtp, a.net_ns, a.clock_id);
        }
        self.inner.update(|st| {
            st.playing = rate != 0;
            st.anchor = anchor.or(st.anchor);
        });
    }

    pub fn pause(&self) {
        self.inner.update(|st| st.playing = false);
    }

    /// Drops the frames before `until_seq`, or with `from_seq` those in [from, until).
    /// Without `from_seq` playback also pauses until the next anchor.
    pub fn flush(&self, from_seq: Option<u32>, until_seq: u32) {
        self.inner.update(|st| {
            let before = st.frames.len();
            let flushed = |seq| {
                from_seq.map_or_else(
                    || seq_lt(seq, until_seq),
                    |from| seq_le(from, seq) && seq_lt(seq, until_seq),
                )
            };
            st.frames.retain(|f| !flushed(f.seq));
            st.bytes = st.frames.iter().map(|f| f.data.len()).sum();
            st.playing &= from_seq.is_some();
            debug!("flush until {until_seq}: {} frames dropped", before - st.frames.len());
        });
    }

    /// AirPlay volume: −30 (quietest) … 0 dB, −144 for mute. See [`gain_db`].
    pub fn set_volume(&self, airplay_db: f32) {
        let gain = gain_db(airplay_db).map_or(0.0, |db| 10f32.powf(db / 20.0));
        #[expect(clippy::cast_possible_truncation, reason = "0 ≤ gain ≤ 1, × 2¹⁶ fits an i32")]
        let q16 = (gain * 65536.0).round() as i32;
        lock(&self.inner.st).gain_q16 = q16;
    }
}

/// The attenuation for an AirPlay volume, `None` for silence. The upper half of the range
/// (−15 … 0) is applied as is; the lower half falls three times as fast, down to −60 dB, so
/// that the quietest steps are really quiet.
fn gain_db(airplay_db: f32) -> Option<f32> {
    const KNEE: f32 = -15.0;
    match airplay_db {
        v if v <= -30.0 => None,
        v if v >= KNEE => Some(v.min(0.0)),
        v => Some((v - KNEE).mul_add(3.0, KNEE)),
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        lock(&self.inner.st).stop = true;
        self.inner.cv.notify_all();
        let data = lock(&self.inner.data).take();
        if let Some(s) = data {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// Buffered sequence numbers are 23-bit: `a < b` when b is ahead by less than half the space.
const fn seq_lt(a: u32, b: u32) -> bool {
    let d = b.wrapping_sub(a) & 0x7F_FFFF;
    d != 0 && d < 0x40_0000
}

const fn seq_le(a: u32, b: u32) -> bool {
    a == b || seq_lt(a, b)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

impl Inner {
    /// Changes the state in a way that breaks continuity, and wakes the threads.
    fn update(&self, f: impl FnOnce(&mut State)) {
        let mut st = lock(&self.st);
        f(&mut st);
        st.generation += 1;
        drop(st);
        self.cv.notify_all();
    }

    fn stopped(&self) -> bool {
        lock(&self.st).stop
    }

    /// Opens an audio packet in place: `header (12) | ciphertext | tag (16) | nonce (8)`, the
    /// header's last 8 bytes (timestamp, SSRC) as AAD. Returns the plaintext.
    fn decrypt<'p>(&self, pkt: &'p mut [u8]) -> Option<&'p [u8]> {
        let n = pkt.len();
        if n < 12 + 16 + 8 {
            return None;
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&pkt[n - 8..]);
        let tag = Tag::try_from(&pkt[n - 24..n - 8]).ok()?;
        let (head, body) = pkt.split_at_mut(12);
        let body = &mut body[..n - 36];
        self.aead.decrypt_inout_detached(&Nonce::from(nonce), &head[4..12], body.into(), &tag).ok()?;
        Some(body)
    }

    /// Queues a frame. With `wait` it blocks while the queue is full (and TCP makes the
    /// sender wait in turn); without, the oldest frames make room. False once stopped.
    fn push(&self, frame: Frame, wait_for_room: bool) -> bool {
        let mut st = lock(&self.st);
        while st.bytes > AUDIO_BUFFER_SIZE as usize && !st.stop {
            if wait_for_room {
                st = wait(&self.cv, st);
            } else if let Some(f) = st.frames.pop_front() {
                st.bytes -= f.data.len();
            }
        }
        if st.stop {
            return false;
        }
        st.bytes += frame.data.len();
        st.frames.push_back(frame);
        drop(st);
        self.cv.notify_all();
        true
    }

    fn accept_tcp(&self, listener: &TcpListener) {
        let stream = match crate::net::accept_within(listener, Duration::from_secs(10)) {
            Ok(s) => s,
            Err(e) => return info!("audio data: {e}"),
        };
        if let Ok(clone) = stream.try_clone() {
            *lock(&self.data) = Some(clone);
        }
        if self.stopped() {
            return;
        }
        if let Err(e) = self.receive_tcp(stream) {
            debug!("audio data: {e}");
        }
    }

    /// Buffered: `length (u16 BE, itself included) | seq (23 bits) | ts | ssrc | …`.
    fn receive_tcp(&self, mut stream: TcpStream) -> io::Result<()> {
        let mut len = [0u8; 2];
        let mut pkt = Vec::with_capacity(2048);
        let mut first = true;
        loop {
            match stream.read_exact(&mut len) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                r => r?,
            }
            pkt.resize(usize::from(u16::from_be_bytes(len)).saturating_sub(2), 0);
            stream.read_exact(&mut pkt)?;
            let (Some(seq), Some(ts), Some(ssrc)) = (be32(&pkt, 0), be32(&pkt, 4), be32(&pkt, 8)) else {
                continue;
            };
            let seq = seq & 0x7F_FFFF;
            if decoder::format(ssrc).is_none() {
                continue; // SSRC 0 (no audio), and codecs we do not play
            }
            let Some(data) = self.decrypt(&mut pkt) else {
                debug!("audio packet {seq} does not decrypt");
                continue;
            };
            if std::mem::take(&mut first) {
                debug!("first audio packet: seq {seq}, ts {ts}, ssrc {ssrc:08x}");
            }
            if !self.push(Frame { seq, ts, ssrc, data: data.to_vec() }, true) {
                return Ok(());
            }
        }
    }

    /// Realtime: one RTP packet per datagram, ALAC 44.1 kHz, 16-bit sequence numbers.
    fn receive_udp(&self, sock: &UdpSocket) {
        let mut buf = [0u8; 4096];
        while !self.stopped() {
            let Ok(n) = sock.recv(&mut buf) else { continue };
            let pkt = &mut buf[..n];
            let (Some(head), Some(ts)) = (be32(pkt, 0), be32(pkt, 4)) else { continue };
            let seq = head & 0xFFFF;
            let Some(data) = self.decrypt(pkt) else {
                debug!("audio packet {seq} does not decrypt");
                continue;
            };
            let frame = Frame { seq, ts, ssrc: decoder::SSRC_ALAC_44100_S16, data: data.to_vec() };
            if !self.push(frame, false) {
                return;
            }
        }
    }

    /// Realtime anchoring: a sync packet maps an RTP frame to an instant of the sender's
    /// clock. PTP (215): `frame_1 | ns | frame_2 | clock id`, the frame to anchor being
    /// `frame_1 − 11025` as in shairport-sync. NTP (212): `frame now | NTP time | frame sent`,
    /// on the clock `ntp_clock` follows.
    fn sync_packets(&self, sock: &UdpSocket, ntp_clock: Option<u64>) {
        let mut buf = [0u8; 2048];
        while !self.stopped() {
            let Ok(n) = sock.recv(&mut buf) else { continue };
            let p = &buf[..n];
            let anchor = match (p.get(1).copied(), ntp_clock) {
                (Some(SYNC_PTP), _) => match (be32(p, 4), be64(p, 8), be64(p, 20)) {
                    (Some(frame_1), Some(net_ns), Some(clock_id)) => {
                        Anchor { rtp: frame_1.wrapping_sub(REALTIME_FUDGE), net_ns, clock_id }
                    }
                    _ => continue,
                },
                (Some(SYNC_NTP), Some(clock_id)) => match (be32(p, 4), be64(p, 8)) {
                    (Some(rtp), Some(t)) => Anchor { rtp, net_ns: crate::net::ntp::ntp_ns(t), clock_id },
                    _ => continue,
                },
                _ => continue,
            };
            let clock_id = anchor.clock_id;
            let net_ns = anchor.net_ns;
            let mut st = lock(&self.st);
            // These come every second: start over only when the timeline really moved.
            let moved = st.anchor.is_none_or(|old| {
                old.clock_id != clock_id || {
                    let predicted = shift(old.net_ns, anchor.rtp.wrapping_sub(old.rtp), 44_100);
                    predicted.abs_diff(net_ns) > 5_000_000
                }
            });
            st.anchor = Some(anchor);
            if moved || !st.playing {
                debug!("realtime anchor: rtp {} at {net_ns} on clock {clock_id:016x}", anchor.rtp);
                st.playing = true;
                st.generation += 1;
            }
            drop(st);
            self.cv.notify_all();
        }
    }

    fn drain(&self, sock: &UdpSocket) {
        let mut buf = [0u8; 2048];
        while !self.stopped() {
            let _ = sock.recv(&mut buf);
        }
    }

    /// When RTP timestamp `ts` is to be heard, on our clock.
    fn local_time(&self, anchor: &Anchor, ts: u32, rate: u32) -> Option<u64> {
        let offset = self.ptp.offset(anchor.clock_id)?;
        let net = shift(anchor.net_ns, ts.wrapping_sub(anchor.rtp), rate);
        u64::try_from(i128::from(net) - i128::from(offset)).ok()
    }
}

/// `ns` moved by a (wrapping, signed) number of frames at `rate`.
fn shift(ns: u64, frames: u32, rate: u32) -> u64 {
    #[expect(clippy::cast_possible_wrap, reason = "RTP distances are signed 32-bit")]
    let frames = i128::from(frames as i32);
    let t = i128::from(ns) + frames * 1_000_000_000 / i128::from(rate);
    u64::try_from(t).unwrap_or_default()
}

/// The output thread's own state.
struct Output<'a> {
    inner: &'a Inner,
    #[cfg(target_os = "linux")]
    pcm: Option<super::alsa::Pcm>,
    decoder: Option<Decoder>,
    buf: Vec<i16>,
    /// The generation being played, and the timestamp its next frame should carry
    playing: Option<u64>,
    next_ts: u32,
}

/// What the output takes from the queue for one frame.
struct Work {
    frame: Frame,
    anchor: Anchor,
    gain_q16: i32,
    generation: u64,
}

impl<'a> Output<'a> {
    fn new(inner: &'a Arc<Inner>) -> Self {
        Self {
            inner,
            #[cfg(target_os = "linux")]
            pcm: None,
            decoder: None,
            buf: Vec::with_capacity(8192),
            playing: None,
            next_ts: 0,
        }
    }

    fn run(mut self) {
        while let Some(work) = self.next() {
            self.play(work);
        }
    }

    /// Waits for a frame to play; on a new generation, first drops what is too late.
    fn next(&mut self) -> Option<Work> {
        let inner = self.inner;
        let mut st = lock(&inner.st);
        loop {
            if st.stop {
                return None;
            }
            if !st.playing || st.anchor.is_none() {
                if self.playing.take().is_some() {
                    self.silence(); // paused or flushed: stop the sound now
                }
                st = wait(&inner.cv, st);
                continue;
            }
            // Nothing queued is not a pause: with a short latency the sound card's buffer
            // holds everything sent so far, and the next packet is on its way.
            if st.frames.is_empty() {
                st = wait(&inner.cv, st);
                continue;
            }
            let anchor = st.anchor?;
            if self.playing != Some(st.generation) {
                let rate = st.frames.front().and_then(|f| decoder::format(f.ssrc)).map_or(44_100, |f| f.0);
                let Some(first) = st.frames.front().map(|f| f.ts) else { continue };
                if inner.local_time(&anchor, first, rate).is_none() {
                    // The sender's clock is not followed yet.
                    st = wait_timeout(&inner.cv, st, Duration::from_millis(20));
                    continue;
                }
                let deadline = now_ns() + START_MARGIN_NS;
                while let Some(f) = st.frames.front() {
                    if inner.local_time(&anchor, f.ts, rate).is_some_and(|t| t >= deadline) {
                        break;
                    }
                    st.bytes -= f.data.len();
                    st.frames.pop_front();
                }
            }
            let Some(frame) = st.frames.pop_front() else { continue };
            st.bytes -= frame.data.len();
            inner.cv.notify_all();
            return Some(Work { frame, anchor, gain_q16: st.gain_q16, generation: st.generation });
        }
    }

    #[cfg(target_os = "linux")]
    fn silence(&mut self) {
        if let Some(p) = &mut self.pcm {
            let _ = p.flush();
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::unused_self, clippy::needless_pass_by_ref_mut, reason = "mirrors the Linux signature")]
    const fn silence(&mut self) {}

    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::unused_self, clippy::needless_pass_by_ref_mut, reason = "mirrors the Linux signature")]
    fn play(&mut self, _work: Work) {}

    #[cfg(target_os = "linux")]
    fn play(&mut self, work: Work) {
        use super::alsa::Pcm;

        let Work { frame, anchor, gain_q16, generation } = work;
        let Some((rate, spf)) = decoder::format(frame.ssrc) else { return };
        if self.pcm.as_ref().is_none_or(|p| p.rate != rate) {
            match Pcm::open(self.inner.card, rate, 2, 1) {
                Ok(p) => self.pcm = Some(p),
                Err(e) => {
                    info!("ALSA: {e}");
                    std::thread::sleep(Duration::from_secs(1));
                    return;
                }
            }
            self.playing = None;
        }
        if self.decoder.as_ref().is_none_or(|d| d.ssrc != frame.ssrc) {
            self.decoder = Decoder::new(frame.ssrc);
            debug!("decoding {:08x}", frame.ssrc);
        }
        let Some(play_at) = self.inner.local_time(&anchor, frame.ts, rate) else { return };
        let Some(pcm) = &mut self.pcm else { return };

        self.buf.clear();
        let starting = self.playing != Some(generation);
        if starting {
            // Silence up to the frame's instant.
            let _ = pcm.flush();
            let lead_ns = play_at.saturating_sub(now_ns());
            let lead = lead_ns * u64::from(rate) / 1_000_000_000;
            self.buf.resize(usize::try_from(lead * 2).unwrap_or(0), 0);
            self.playing = Some(generation);
            info!("playing in {} ms", lead_ns / 1_000_000);
        } else {
            // A gap in the stream: silence for what is missing.
            #[expect(clippy::cast_possible_wrap, reason = "RTP distances are signed 32-bit")]
            let gap = frame.ts.wrapping_sub(self.next_ts) as i32;
            if let Ok(gap) = usize::try_from(gap)
                && gap < rate as usize
            {
                self.buf.resize(gap * 2, 0);
            }
        }
        self.next_ts = frame.ts.wrapping_add(spf);

        let start = self.buf.len();
        if !self.decoder.as_mut().is_some_and(|d| d.decode(&frame.data, &mut self.buf)) {
            self.buf.resize(start + spf as usize * 2, 0);
        }
        if gain_q16 < UNITY {
            for s in &mut self.buf[start..] {
                // |s × gain| ≤ |s|: the shifted product fits an i16.
                *s = ((i32::from(*s) * gain_q16) >> 16) as i16;
            }
        }

        // Drift: when this frame will really be heard (behind what is queued, and behind
        // the silence before it in this write) against when it should.
        if !starting && let Ok(delay) = pcm.delay() {
            let ahead = u64::from(delay) + (start / 2) as u64;
            let heard = now_ns() + ahead * 1_000_000_000 / u64::from(rate);
            let err = i128::from(heard) - i128::from(play_at);
            let err = i64::try_from(err).unwrap_or(i64::MAX);
            let decoded = self.buf.len() - start;
            if err.abs() > RESYNC_NS {
                info!("off by {} ms, resyncing", err / 1_000_000);
                self.playing = None;
                lock(&self.inner.st).generation += 1;
                return;
            } else if err > TRIM_NS && decoded >= 4 {
                self.buf.truncate(self.buf.len() - 2); // late: one sample less
            } else if err < -TRIM_NS && decoded >= 2 {
                let n = self.buf.len();
                self.buf.extend_from_within(n - 2..); // early: one sample more
            }
        }
        if let Err(e) = pcm.write(&self.buf) {
            info!("ALSA write: {e}");
            self.playing = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_order_wraps() {
        assert!(seq_lt(1, 2));
        assert!(!seq_lt(2, 1));
        assert!(seq_lt(0x7F_FFFF, 0));
        assert!(seq_le(5, 5));
    }

    #[test]
    fn volume_curve() {
        assert_eq!(gain_db(0.0), Some(0.0));
        assert_eq!(gain_db(-10.0), Some(-10.0));
        assert_eq!(gain_db(-15.0), Some(-15.0));
        assert_eq!(gain_db(-20.0), Some(-30.0));
        assert_eq!(gain_db(-29.0), Some(-57.0));
        assert_eq!(gain_db(-30.0), None);
        assert_eq!(gain_db(-144.0), None);
    }

    #[test]
    fn frames_shift_time() {
        assert_eq!(shift(1_000_000_000, 44_100, 44_100), 2_000_000_000);
        assert_eq!(shift(1_000_000_000, 0u32.wrapping_sub(44_100), 44_100), 0);
    }
}
