//! The codecs AirPlay streams carry, named by the RTP SSRC of buffered packets, decoded
//! to interleaved stereo `S16`.

use symphonia::core::audio::{Channels, Position};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_ALAC};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration, Timestamp};
use symphonia::default::codecs::{AacDecoder, AlacDecoder};

pub const SSRC_ALAC_44100_S16: u32 = 0x1200_0000;
pub const SSRC_ALAC_48000_S24: u32 = 0x1500_0000;
pub const SSRC_AAC_44100: u32 = 0x1600_0000;
pub const SSRC_AAC_48000: u32 = 0x1700_0000;

/// Sample rate and frames per packet of a stereo SSRC we decode.
pub const fn format(ssrc: u32) -> Option<(u32, u32)> {
    match ssrc {
        SSRC_ALAC_44100_S16 => Some((44_100, 352)),
        SSRC_ALAC_48000_S24 => Some((48_000, 352)),
        SSRC_AAC_44100 => Some((44_100, 1024)),
        SSRC_AAC_48000 => Some((48_000, 1024)),
        _ => None,
    }
}

pub struct Decoder {
    pub ssrc: u32,
    inner: Box<dyn AudioDecoder>,
}

impl Decoder {
    pub fn new(ssrc: u32) -> Option<Self> {
        let (rate, frames) = format(ssrc)?;
        let mut params = AudioCodecParameters::new();
        params
            .with_sample_rate(rate)
            .with_channels(Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT));
        let opts = AudioDecoderOptions::default();
        let inner: Box<dyn AudioDecoder> = if matches!(ssrc, SSRC_AAC_44100 | SSRC_AAC_48000) {
            // AudioSpecificConfig: AAC-LC (2), sampling index (3: 48 kHz, 4: 44.1 kHz), stereo
            let asc: [u8; 2] = if rate == 48_000 { [0x11, 0x90] } else { [0x12, 0x10] };
            params.for_codec(CODEC_ID_AAC).with_extra_data(Box::new(asc));
            Box::new(AacDecoder::try_new(&params, &opts).ok()?)
        } else {
            // ALACSpecificConfig: frame length, version, depth, pb/mb/kb, channels, max run,
            // max frame bytes, average bit rate, rate (Apple's reference tuning values)
            let depth = if ssrc == SSRC_ALAC_48000_S24 { 24 } else { 16 };
            let mut cookie = Vec::with_capacity(24);
            cookie.extend_from_slice(&frames.to_be_bytes());
            cookie.extend_from_slice(&[0, depth, 40, 10, 14, 2]);
            cookie.extend_from_slice(&255u16.to_be_bytes());
            cookie.extend_from_slice(&[0; 8]);
            cookie.extend_from_slice(&rate.to_be_bytes());
            params.for_codec(CODEC_ID_ALAC).with_extra_data(cookie.into_boxed_slice());
            Box::new(AlacDecoder::try_new(&params, &opts).ok()?)
        };
        Some(Self { ssrc, inner })
    }

    /// Decodes one packet, appending its interleaved stereo samples to `out`; false (and
    /// nothing appended) if it does not decode.
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<i16>) -> bool {
        let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(0), data);
        let Ok(buf) = self.inner.decode_ref(&packet) else { return false };
        let start = out.len();
        out.resize(start + buf.frames() * 2, 0);
        buf.copy_to_slice_interleaved(&mut out[start..]);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoders_build_for_every_format() {
        for ssrc in [SSRC_ALAC_44100_S16, SSRC_ALAC_48000_S24, SSRC_AAC_44100, SSRC_AAC_48000] {
            assert!(Decoder::new(ssrc).is_some(), "{ssrc:08x}");
        }
        assert!(Decoder::new(0).is_none());
    }

    #[test]
    fn output_is_whole_stereo_frames_or_nothing() {
        for ssrc in [SSRC_ALAC_44100_S16, SSRC_AAC_44100] {
            let mut d = Decoder::new(ssrc).expect("decoder");
            let mut out = vec![1, 2];
            let decoded = d.decode(&[0xFF; 3], &mut out);
            assert_eq!(out[..2], [1, 2], "earlier samples untouched");
            assert!(if decoded { out.len() % 2 == 0 } else { out.len() == 2 });
        }
    }
}
