//! The control socket: who chooses the speaker says so here, a line at a time.

use crate::{Shared, Speaker, lock};
use airsend::session::{self, DEFAULT_LATENCY, MIN_LATENCY, RATE, Session};
use std::io::{self, BufRead, BufReader, Write};
use std::net::SocketAddr;

/// What can be asked.
#[derive(Debug, PartialEq)]
pub enum Request {
    /// `open ADDRESS:PORT LATENCY_MS NAME...`: pair with the receiver and feed it from now
    /// on, heard `LATENCY_MS` after it is sent (0: the receiver's usual two seconds). `NAME`
    /// is what the receiver shows of the sender.
    Open { addr: SocketAddr, latency_ms: u32, name: String },
    /// `close`: let the speaker go.
    Close,
    /// `volume DB`: −30 (quietest) … 0, or `volume off` for silence.
    Volume(Option<f32>),
    /// `status`: `idle`, `open LATENCY_MS NAME...`, or `gone` once after a speaker left.
    Status,
}

impl Request {
    /// # Errors
    ///
    /// What is wrong with the line, for the one who wrote it.
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("open") => {
                let addr = words.next().ok_or("open: no address")?;
                let addr = addr.parse().map_err(|_| format!("open: {addr:?} is not ADDRESS:PORT"))?;
                let latency = words.next().ok_or("open: no latency")?;
                let latency_ms = latency.parse().map_err(|_| format!("open: latency {latency:?}"))?;
                let name = words.collect::<Vec<_>>().join(" ");
                if name.is_empty() {
                    return Err("open: no name".into());
                }
                Ok(Self::Open { addr, latency_ms, name })
            }
            Some("close") => Ok(Self::Close),
            Some("volume") => {
                let db = words.next().ok_or("volume: no value")?;
                match db.parse::<f32>() {
                    _ if db == "off" => Ok(Self::Volume(None)),
                    Ok(db) if (-30.0..=0.0).contains(&db) => Ok(Self::Volume(Some(db))),
                    _ => Err(format!("volume: {db:?} is neither between -30 and 0 nor off")),
                }
            }
            Some("status") => Ok(Self::Status),
            Some(other) => Err(format!("unknown request {other:?}")),
            None => Err("empty request".into()),
        }
    }
}

/// Frames of latency for a request's milliseconds, within what a session takes.
#[must_use]
pub fn latency_frames(latency_ms: u32) -> u32 {
    if latency_ms == 0 {
        return DEFAULT_LATENCY;
    }
    (latency_ms.saturating_mul(RATE) / 1000).max(MIN_LATENCY)
}

/// The milliseconds a writer is told for a latency in frames.
#[must_use]
pub fn latency_ms(frames: u32) -> u32 {
    u32::try_from(u64::from(frames) * 1000 / u64::from(RATE)).unwrap_or(u32::MAX)
}

/// Does what is asked and says how it went, in one line without its end.
pub fn answer(shared: &Shared, request: Request, volume_db: f32) -> String {
    match request {
        Request::Open { addr, latency_ms: wanted, name } => {
            // The old speaker first: its session ends as this one is dropped.
            *lock(shared) = Speaker::default();
            let latency = latency_frames(wanted);
            match Session::open(addr, &session::Options { name, volume_db, latency }) {
                Ok(session) => {
                    let reply = format!("ok {} {}", latency_ms(latency), session.receiver.name);
                    *lock(shared) = Speaker {
                        name: session.receiver.name.clone(),
                        latency_ms: latency_ms(latency),
                        volume: Some(session.volume()),
                        session: Some(session),
                        gone: false,
                        muted: false,
                    };
                    reply
                }
                Err(e) => format!("error {e}"),
            }
        }
        Request::Close => {
            *lock(shared) = Speaker::default();
            "ok".into()
        }
        Request::Volume(db) => {
            // Not under the lock: the request is a round trip, and the audio goes on.
            let volume = lock(shared).volume.take();
            let Some(volume) = volume else {
                return "error no speaker".into();
            };
            // Off is ours to do: the speaker keeps its volume and is sent silence
            let result = db.map_or(Ok(()), |db| volume.set(db));
            lock(shared).muted = db.is_none();
            put_back(&mut lock(shared), volume);
            result.map_or_else(|e| format!("error {e}"), |()| "ok".into())
        }
        Request::Status => status(&mut lock(shared)),
    }
}

/// The handle on the volume goes back to the speaker it is of, unless that one left meanwhile.
fn put_back(speaker: &mut Speaker, volume: session::Volume) {
    if speaker.session.is_some() {
        speaker.volume = Some(volume);
    }
}

fn status(speaker: &mut Speaker) -> String {
    if std::mem::take(&mut speaker.gone) {
        "ok gone".into()
    } else if speaker.session.is_some() {
        format!("ok open {} {}", speaker.latency_ms, speaker.name)
    } else {
        "ok idle".into()
    }
}

/// Serves one connection: requests until it closes.
///
/// # Errors
///
/// The connection's.
pub fn serve<S: io::Read + Write>(shared: &Shared, stream: S, volume_db: f32) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let reply = match Request::parse(&line) {
            Ok(request) => answer(shared, request, volume_db),
            Err(e) => format!("error {e}"),
        };
        let out = reader.get_mut();
        out.write_all(reply.as_bytes())?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn requests_are_read_and_the_wrong_ones_named() -> Result<(), std::net::AddrParseError> {
        assert_eq!(
            Request::parse("open 192.0.2.7:7000 300 The living room\n"),
            Ok(Request::Open {
                addr: "192.0.2.7:7000".parse()?,
                latency_ms: 300,
                name: "The living room".into()
            })
        );
        assert_eq!(Request::parse("close"), Ok(Request::Close));
        assert_eq!(Request::parse("volume -12.5"), Ok(Request::Volume(Some(-12.5))));
        assert_eq!(Request::parse("volume off"), Ok(Request::Volume(None)));
        assert_eq!(Request::parse("status"), Ok(Request::Status));
        for wrong in [
            "",
            "open",
            "open nowhere 0 x",
            "open 192.0.2.7:7000 soon x",
            "open 192.0.2.7:7000 0",
            "volume",
            "volume 3",
            "volume loud",
            "dance",
        ] {
            assert!(Request::parse(wrong).is_err(), "{wrong:?}");
        }
        Ok(())
    }

    #[test]
    fn latency_has_a_floor_and_a_default() {
        assert_eq!(latency_frames(0), DEFAULT_LATENCY);
        assert_eq!(latency_frames(10), MIN_LATENCY);
        assert_eq!(latency_frames(1000), RATE);
        assert_eq!(latency_ms(DEFAULT_LATENCY), 2000);
        assert_eq!(latency_ms(MIN_LATENCY), 250);
    }

    #[test]
    fn without_a_speaker_the_state_is_idle_and_nothing_can_be_set() {
        let shared = Arc::new(Mutex::new(Speaker::default()));
        assert_eq!(answer(&shared, Request::Status, -15.0), "ok idle");
        assert_eq!(answer(&shared, Request::Volume(Some(-10.0)), -15.0), "error no speaker");
        assert_eq!(answer(&shared, Request::Volume(None), -15.0), "error no speaker");
        assert_eq!(answer(&shared, Request::Close, -15.0), "ok");
    }

    #[test]
    fn a_speaker_that_left_is_told_once() {
        let shared = Arc::new(Mutex::new(Speaker { gone: true, ..Speaker::default() }));
        assert_eq!(answer(&shared, Request::Status, -15.0), "ok gone");
        assert_eq!(answer(&shared, Request::Status, -15.0), "ok idle");
    }

    #[test]
    fn a_connection_is_answered_line_by_line() -> io::Result<()> {
        let shared = Arc::new(Mutex::new(Speaker::default()));
        let mut wire =
            Wire { input: io::Cursor::new(b"status\nnonsense\nclose\n".to_vec()), output: Vec::new() };
        serve(&shared, &mut wire, -15.0)?;
        assert_eq!(wire.output, b"ok idle\nerror unknown request \"nonsense\"\nok\n");
        Ok(())
    }

    struct Wire {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl io::Read for Wire {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
