//! Where the audio comes from: a WAV file (44.1 kHz, 16-bit, stereo) or a test tone.

use std::f32::consts::TAU;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub const RATE: u32 = 44_100;

/// Fills interleaved stereo buffers.
pub trait Source: Send {
    /// Fills `out`, returning how many samples it wrote: 0 at the end.
    ///
    /// # Errors
    ///
    /// The source's (a file's read errors).
    fn fill(&mut self, out: &mut [i16]) -> io::Result<usize>;
}

/// A sine, `secs` long, at −20 dBFS.
pub struct Tone {
    hz: f32,
    n: u64,
    total: u64,
}

impl Tone {
    #[must_use]
    pub fn new(hz: f32, secs: u32) -> Self {
        Self { hz, n: 0, total: u64::from(secs) * u64::from(RATE) }
    }
}

impl Source for Tone {
    fn fill(&mut self, out: &mut [i16]) -> io::Result<usize> {
        let frames = out.len() / 2;
        let mut i = 0;
        while i < frames && self.n < self.total {
            #[expect(clippy::cast_precision_loss, reason = "a phase within the second is enough")]
            let t = (self.n % u64::from(RATE)) as f32 / RATE as f32;
            #[expect(clippy::cast_possible_truncation, reason = "|v| ≤ 0.1 × i16::MAX")]
            let v = ((TAU * self.hz * t).sin() * 0.1 * f32::from(i16::MAX)) as i16;
            out[2 * i] = v;
            out[2 * i + 1] = v;
            self.n += 1;
            i += 1;
        }
        Ok(i * 2)
    }
}

/// A PCM WAV file, read as it plays.
pub struct Wav {
    data: BufReader<File>,
    left: u64,
}

impl Wav {
    /// Opens `path` and checks it is 44.1 kHz, 16-bit, stereo PCM.
    ///
    /// # Errors
    ///
    /// The file's; `InvalidData` when it is not such a WAV.
    pub fn open(path: &Path) -> io::Result<Self> {
        let bad = |m: &'static str| io::Error::new(io::ErrorKind::InvalidData, m);
        let mut f = BufReader::new(File::open(path)?);
        let mut riff = [0u8; 12];
        f.read_exact(&mut riff)?;
        if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
            return Err(bad("not a WAV file"));
        }
        let mut format_ok = false;
        loop {
            let mut head = [0u8; 8];
            f.read_exact(&mut head)?;
            let len = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
            match &head[..4] {
                b"fmt " => {
                    let mut fmt = [0u8; 16];
                    f.read_exact(&mut fmt)?;
                    let word = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
                    let rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
                    format_ok = word(0) == 1 && word(2) == 2 && rate == RATE && word(14) == 16;
                    f.seek(SeekFrom::Current(
                        i64::try_from(len).unwrap_or(0) - 16 + i64::try_from(len % 2).unwrap_or(0),
                    ))?;
                }
                b"data" if format_ok => return Ok(Self { data: f, left: len }),
                b"data" => return Err(bad("the WAV must be 44.1 kHz, 16-bit, stereo PCM")),
                _ => {
                    f.seek(SeekFrom::Current(i64::try_from(len + len % 2).unwrap_or(0)))?;
                }
            }
        }
    }
}

impl Source for Wav {
    fn fill(&mut self, out: &mut [i16]) -> io::Result<usize> {
        let want = u64::try_from(out.len() * 2).unwrap_or(0).min(self.left);
        let mut bytes = vec![0u8; usize::try_from(want).unwrap_or(0)];
        let mut got = 0;
        while got < bytes.len() {
            match self.data.read(&mut bytes[got..])? {
                0 => break,
                n => got += n,
            }
        }
        self.left -= u64::try_from(got).unwrap_or(0);
        for (o, b) in out.iter_mut().zip(bytes[..got].as_chunks::<2>().0) {
            *o = i16::from_le_bytes(*b);
        }
        Ok(got / 2)
    }
}
