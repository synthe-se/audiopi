//! The encrypted framing of a paired connection (HAP style): blocks of at most 1024
//! plaintext bytes, each `length (u16 LE) | ChaCha20-Poly1305(length as AAD) | tag`, with a
//! per-direction counter as nonce.

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use sha2::Sha512;
use std::io::{self, Read, Write};

/// HKDF-SHA512 of `secret` → a 32-byte key.
#[must_use]
pub fn derive(secret: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    // 32 bytes is far below HKDF-SHA512's 255 × 64 limit.
    let _ = hkdf::Hkdf::<Sha512>::new(Some(salt.as_bytes()), secret).expand(info.as_bytes(), &mut out);
    out
}

const MAX_BLOCK: usize = 1024;
const TAG_LEN: usize = 16;

pub struct Cipher {
    aead: ChaCha20Poly1305,
    counter: u64,
}

impl Cipher {
    #[must_use]
    pub fn new(key: &[u8; 32]) -> Self {
        Self { aead: ChaCha20Poly1305::new(&Key::from(*key)), counter: 0 }
    }

    fn next_nonce(&mut self) -> Nonce {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.counter.to_le_bytes());
        self.counter += 1;
        Nonce::from(n)
    }

    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plain.len() + plain.len().div_ceil(MAX_BLOCK) * (2 + TAG_LEN));
        for block in plain.chunks(MAX_BLOCK) {
            let len = u16::try_from(block.len()).unwrap_or(u16::MAX).to_le_bytes();
            let nonce = self.next_nonce();
            out.extend_from_slice(&len);
            let start = out.len();
            out.extend_from_slice(block);
            // Encryption only fails for messages past ChaCha20's 256 GiB limit.
            let tag = self
                .aead
                .encrypt_inout_detached(&nonce, &len, (&mut out[start..]).into())
                .unwrap_or_default();
            out.extend_from_slice(&tag);
        }
        out
    }

    /// Reads and opens one block from `r`; `Ok(None)` on a clean end of stream.
    ///
    /// # Errors
    ///
    /// `r`'s errors; `InvalidData` for a block over 1024 bytes or one that does not
    /// authenticate.
    pub fn open_block(&mut self, r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
        let mut len = [0u8; 2];
        match r.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let n = usize::from(u16::from_le_bytes(len));
        if n > MAX_BLOCK {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "encrypted block too long"));
        }
        let mut block = vec![0u8; n + TAG_LEN];
        r.read_exact(&mut block)?;
        let tag = Tag::try_from(&block[n..]).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        block.truncate(n);
        let nonce = self.next_nonce();
        self.aead
            .decrypt_inout_detached(&nonce, &len, block.as_mut_slice().into(), &tag)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad block tag"))?;
        Ok(Some(block))
    }
}

/// Both directions of an encrypted connection.
pub struct Channel {
    pub read: Cipher,
    pub write: Cipher,
}

impl Channel {
    /// The receiver's (accessory's) side: it reads what the sender wrote with the "Write"
    /// key and writes with the "Read" one.
    #[must_use]
    pub fn accessory(secret: &[u8], salt: &str, read_info: &str, write_info: &str) -> Self {
        Self {
            read: Cipher::new(&derive(secret, salt, write_info)),
            write: Cipher::new(&derive(secret, salt, read_info)),
        }
    }

    /// The sender's (controller's) side: the same two keys, the other way round.
    #[must_use]
    pub fn controller(secret: &[u8], salt: &str, read_info: &str, write_info: &str) -> Self {
        Self {
            read: Cipher::new(&derive(secret, salt, read_info)),
            write: Cipher::new(&derive(secret, salt, write_info)),
        }
    }

    /// The control connection's channel, as either side.
    #[must_use]
    pub fn control(secret: &[u8], accessory: bool) -> Self {
        let make = if accessory { Self::accessory } else { Self::controller };
        make(secret, "Control-Salt", "Control-Read-Encryption-Key", "Control-Write-Encryption-Key")
    }

    /// Seals `plain` and writes it to `w`.
    ///
    /// # Errors
    ///
    /// `w`'s.
    pub fn send(&mut self, w: &mut impl Write, plain: &[u8]) -> io::Result<()> {
        w.write_all(&self.write.seal(plain))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_then_open() {
        let (mut a, mut b) = (Cipher::new(&[9; 32]), Cipher::new(&[9; 32]));
        let msg: Vec<u8> = (0..3000u16).map(|i| i.to_le_bytes()[0]).collect();
        let wire = a.seal(&msg);
        let mut r = wire.as_slice();
        let mut got = Vec::new();
        while let Some(block) = b.open_block(&mut r).expect("authentic blocks") {
            got.extend(block);
        }
        assert_eq!(got, msg);
    }

    #[test]
    fn controller_and_accessory_talk() {
        let secret = [5u8; 64];
        let (mut acc, mut ctl) = (Channel::control(&secret, true), Channel::control(&secret, false));
        let wire = ctl.write.seal(b"SETUP");
        assert_eq!(acc.read.open_block(&mut wire.as_slice()).expect("opens").as_deref(), Some(&b"SETUP"[..]));
        let wire = acc.write.seal(b"200");
        assert_eq!(ctl.read.open_block(&mut wire.as_slice()).expect("opens").as_deref(), Some(&b"200"[..]));
    }

    #[test]
    fn tampering_is_caught() {
        let mut wire = Cipher::new(&[1; 32]).seal(b"RECORD rtsp://x RTSP/1.0\r\n\r\n");
        wire[5] ^= 1;
        assert!(Cipher::new(&[1; 32]).open_block(&mut wire.as_slice()).is_err());
    }
}
