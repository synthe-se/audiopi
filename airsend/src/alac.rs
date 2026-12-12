//! A minimal ALAC encoder: stereo 16-bit frames stored uncompressed.
//!
//! That is the "escape" mode every ALAC decoder reads. AirPlay's realtime stream takes ALAC
//! only; compressing buys nothing on a LAN, and this costs no CPU.

/// Frames per packet in AirPlay's realtime stream.
pub const FRAMES: usize = 352;

/// Writes bits most significant first.
struct Bits {
    out: Vec<u8>,
    acc: u32,
    used: u32,
}

impl Bits {
    fn with_capacity(bytes: usize) -> Self {
        Self { out: Vec::with_capacity(bytes), acc: 0, used: 0 }
    }

    /// Appends the low `n` (≤ 24) bits of `v`.
    fn put(&mut self, v: u32, n: u32) {
        self.acc = (self.acc << n) | (v & ((1 << n) - 1));
        self.used += n;
        while self.used >= 8 {
            self.used -= 8;
            self.out.push((self.acc >> self.used).to_le_bytes()[0]);
        }
        self.acc &= (1 << self.used) - 1;
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used > 0 {
            self.put(0, 8 - self.used);
        }
        self.out
    }
}

/// One ALAC packet from interleaved stereo samples (`2 × FRAMES` of them, or fewer for a
/// last, partial packet).
#[must_use]
pub fn encode(samples: &[i16]) -> Vec<u8> {
    let frames = samples.len() / 2;
    let mut b = Bits::with_capacity(frames * 4 + 8);
    b.put(1, 3); // channel pair element
    b.put(0, 4); // element instance tag
    b.put(0, 12); // unused
    let partial = frames != FRAMES;
    b.put(u32::from(partial), 1); // a frame count follows
    b.put(0, 2); // no bytes shifted
    b.put(1, 1); // escape: samples stored verbatim
    if partial {
        b.put(u32::try_from(frames).unwrap_or(0) >> 16, 16);
        b.put(u32::try_from(frames).unwrap_or(0) & 0xFFFF, 16);
    }
    for &s in &samples[..frames * 2] {
        b.put(u32::from(s.cast_unsigned()), 16);
    }
    b.put(7, 3); // end of frame
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::audio::{Channels, Position};
    use symphonia::core::codecs::audio::well_known::CODEC_ID_ALAC;
    use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
    use symphonia::core::packet::PacketRef;
    use symphonia::core::units::{Duration, Timestamp};
    use symphonia::default::codecs::AlacDecoder;

    /// What aird and Apple's receivers decode: the same samples back.
    fn decode(packet: &[u8]) -> Vec<i16> {
        let mut cookie = Vec::new();
        cookie.extend_from_slice(&u32::try_from(FRAMES).unwrap_or(0).to_be_bytes());
        cookie.extend_from_slice(&[0, 16, 40, 10, 14, 2]);
        cookie.extend_from_slice(&255u16.to_be_bytes());
        cookie.extend_from_slice(&[0; 8]);
        cookie.extend_from_slice(&44_100u32.to_be_bytes());
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_ALAC)
            .with_sample_rate(44_100)
            .with_channels(Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT))
            .with_extra_data(cookie.into_boxed_slice());
        let mut d = AlacDecoder::try_new(&params, &AudioDecoderOptions::default()).expect("decoder");
        let buf =
            d.decode_ref(&PacketRef::new(0, Timestamp::new(0), Duration::new(0), packet)).expect("decodes");
        let mut out = Vec::new();
        buf.copy_to_vec_interleaved(&mut out);
        out
    }

    #[test]
    fn full_packet_round_trips() {
        let samples: Vec<i16> = (0..FRAMES * 2)
            .map(|i| i16::try_from(i * 97 % 65_536).unwrap_or(0).wrapping_sub(16_000))
            .collect();
        assert_eq!(decode(&encode(&samples)), samples);
    }

    #[test]
    fn extremes_round_trip() {
        let samples: Vec<i16> =
            (0..FRAMES * 2).map(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX }).collect();
        assert_eq!(decode(&encode(&samples)), samples);
    }

    #[test]
    fn partial_packet_round_trips() {
        let samples: Vec<i16> = (0..100 * 2).map(|i| i16::try_from(i).unwrap_or(0)).collect();
        assert_eq!(decode(&encode(&samples)), samples);
    }
}
