//! Audio: the ALSA output, the decoders, and the player that schedules them.

#[cfg(target_os = "linux")]
pub mod alsa;
pub mod decoder;
pub mod player;

use std::io;

/// Plays a sine through the DAC: checks the ALSA path without any sender.
#[cfg(target_os = "linux")]
pub fn tone(card: u32, hz: f32, secs: f32) -> io::Result<()> {
    use std::f32::consts::TAU;

    let pcm = alsa::Pcm::open(card, 44_100, 2, u32::MAX)?;
    crate::log::info!(
        "{} Hz, period {} frames, buffer {} frames",
        pcm.rate,
        pcm.period_frames,
        pcm.buffer_frames
    );
    #[expect(clippy::cast_precision_loss, reason = "rates and counts are far below 2²⁴")]
    let rate = pcm.rate as f32;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "positive, bounded")]
    let (total, fade) = ((secs.max(0.0) * rate) as u32, (0.02 * rate) as u32);
    let mut buf = Vec::with_capacity(pcm.period_frames as usize * 2);
    let mut n = 0u32;
    while n < total {
        buf.clear();
        for _ in 0..pcm.period_frames {
            #[expect(clippy::cast_precision_loss, reason = "sample indices stay below 2²⁴")]
            let (edge, t) = (n.min(total.saturating_sub(n)) as f32, n as f32);
            #[expect(clippy::cast_precision_loss, reason = "a fade is a few hundred frames")]
            let env = (edge / fade as f32).min(1.0);
            #[expect(clippy::cast_possible_truncation, reason = "|sample| ≤ 0.25 × i16::MAX")]
            let v = ((TAU * hz * t / rate).sin() * 0.25 * env * f32::from(i16::MAX)) as i16;
            buf.extend_from_slice(&[v, v]);
            n += 1;
        }
        pcm.write(&buf)?;
    }
    // The start threshold is the whole buffer: a buffer of silence lets the tail play out.
    pcm.write(&vec![0i16; pcm.buffer_frames as usize * 2])
}

#[cfg(not(target_os = "linux"))]
pub fn tone(_card: u32, _hz: f32, _secs: f32) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "ALSA output needs Linux"))
}
