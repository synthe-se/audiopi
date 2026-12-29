//! The PCM socket: the sound service writes here as it would to a sound card.

use crate::{Shared, Speaker, lock};
use airsend::alac;
use airsend::session::RATE;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

/// Samples of one packet: the size sound is read and passed on in.
const CHUNK: usize = alac::FRAMES * 2;
const BYTES: usize = CHUNK * 2;
const SILENCE: [i16; CHUNK] = [0; CHUNK];

/// A writer far behind the clock (it stopped, it was held up) starts the pace anew: it
/// must not be let through at full speed to catch up, as a sound card would not.
const LATE: Duration = Duration::from_millis(200);

/// What became of the chunks of one connection.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Served {
    pub played: u64,
    pub dropped: u64,
}

/// Serves one writer until it closes: tells it the speaker's delay, then reads at the pace
/// of the clock and passes the sound on. `pace` is false in tests, which have no time.
///
/// # Errors
///
/// The connection's. A speaker that left is no error here: its sound is dropped from then.
pub fn serve<S: Read + Write>(shared: &Shared, mut stream: S, pace: bool) -> io::Result<Served> {
    stream.write_all(&lock(shared).latency_ms.to_le_bytes())?;
    stream.flush()?;
    let mut bytes = [0u8; BYTES];
    let mut samples = [0i16; CHUNK];
    let mut served = Served::default();
    let (mut start, mut frames) = (Instant::now(), 0u64);
    loop {
        match stream.read_exact(&mut bytes) {
            Ok(()) => {}
            // The writer closed, between two chunks or within one: what is left is no sound
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(served),
            Err(e) => return Err(e),
        }
        for (sample, pair) in samples.iter_mut().zip(bytes.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*pair);
        }
        if push(&mut lock(shared), &samples) {
            served.played += 1;
        } else {
            served.dropped += 1;
        }
        if pace {
            frames += alac::FRAMES as u64;
            let due = start + Duration::from_nanos(frames * 1_000_000_000 / u64::from(RATE));
            let now = Instant::now();
            match due.checked_duration_since(now) {
                Some(wait) => std::thread::sleep(wait),
                None if now.duration_since(due) > LATE => (start, frames) = (now, 0),
                None => {}
            }
        }
    }
}

/// Passes a chunk to the speaker. False when there is none, or when it just left.
fn push(speaker: &mut Speaker, samples: &[i16]) -> bool {
    let muted = speaker.muted;
    let Some(session) = speaker.session.as_mut() else {
        return false;
    };
    // Silence keeps the speaker's clock going, where sending nothing would leave a hole to fill
    if session.push(if muted { &SILENCE } else { samples }).is_ok() {
        return true;
    }
    // It no longer answers: whoever chose it learns so at its next question
    *speaker = Speaker { gone: true, ..Speaker::default() };
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Wire {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Wire {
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

    #[test]
    fn a_writer_is_told_the_delay_first_and_read_to_its_end() -> io::Result<()> {
        let shared = Arc::new(Mutex::new(Speaker { latency_ms: 300, ..Speaker::default() }));
        // Three chunks and a half: the half is no sound
        let mut wire = Wire { input: io::Cursor::new(vec![0u8; BYTES * 3 + BYTES / 2]), output: Vec::new() };
        let served = serve(&shared, &mut wire, false)?;
        assert_eq!(wire.output, 300u32.to_le_bytes());
        assert_eq!(
            served,
            Served { played: 0, dropped: 3 },
            "without a speaker the sound is read and dropped"
        );
        Ok(())
    }

    #[test]
    fn without_a_speaker_the_delay_is_none() -> io::Result<()> {
        let shared = Arc::new(Mutex::new(Speaker::default()));
        let mut wire = Wire { input: io::Cursor::new(Vec::new()), output: Vec::new() };
        assert_eq!(serve(&shared, &mut wire, false)?, Served::default());
        assert_eq!(wire.output, 0u32.to_le_bytes());
        Ok(())
    }

    #[test]
    fn reading_keeps_the_pace_of_the_clock() -> io::Result<()> {
        let shared = Arc::new(Mutex::new(Speaker::default()));
        // A quarter of a second of sound, all there at once
        let chunks = RATE as usize / 4 / alac::FRAMES;
        let mut wire = Wire { input: io::Cursor::new(vec![0u8; BYTES * chunks]), output: Vec::new() };
        let before = Instant::now();
        serve(&shared, &mut wire, true)?;
        let took = before.elapsed();
        assert!(took >= Duration::from_millis(200) && took < Duration::from_millis(600), "{took:?}");
        Ok(())
    }
}
