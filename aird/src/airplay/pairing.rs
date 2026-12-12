//! Transient pair-setup, the HomeKit-style pairing AirPlay 2 senders run when the receiver
//! asks for no PIN: SRP-6a over the RFC 5054 3072-bit group with SHA-512, user
//! `Pair-Setup`, the fixed code `3939`, computed as Apple's senders do (k and u over padded
//! values, the proofs over unpadded ones). Its session key K then keys the encrypted
//! control channel (see `secure`).

use super::tlv8::{self, Items};
use crate::log::{debug, info};
use num_bigint::BigUint;
use sha2::{Digest, Sha512};

const USER: &[u8] = b"Pair-Setup";
const TRANSIENT_CODE: &[u8] = b"3939";

/// RFC 5054 (RFC 3526 group 15) 3072-bit prime; generator 5.
const N_HEX: &[u8] = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A0879",
    "8E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B",
    "0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA4836",
    "1C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804",
    "F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6",
    "955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64",
    "ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D226",
    "1AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E2",
    "08E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF"
)
.as_bytes();
const G: u32 = 5;
const N_LEN: usize = 384;

pub type SessionKey = [u8; 64];

fn h(parts: &[&[u8]]) -> SessionKey {
    parts.iter().fold(Sha512::new(), Digest::chain_update).finalize().into()
}

/// `n` big-endian, left-padded to the group's length.
fn pad(n: &BigUint) -> Vec<u8> {
    let b = n.to_bytes_be();
    let mut out = vec![0u8; N_LEN.saturating_sub(b.len())];
    out.extend_from_slice(&b);
    out
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    // The kernel's RNG failing is not something to carry on from.
    if let Err(e) = getrandom::fill(&mut b) {
        panic!("getrandom: {e}");
    }
    b
}

/// The server side of one SRP exchange.
struct Srp {
    n: BigUint,
    salt: [u8; 16],
    v: BigUint,
    b: BigUint,
    b_pub: BigUint,
}

impl Srp {
    #[expect(clippy::many_single_char_names, reason = "SRP's own names (RFC 5054)")]
    fn new() -> Option<Self> {
        let n = BigUint::parse_bytes(N_HEX, 16)?;
        let g = BigUint::from(G);
        let salt = random::<16>();
        let x = BigUint::from_bytes_be(&h(&[&salt, &h(&[USER, b":", TRANSIENT_CODE])]));
        let v = g.modpow(&x, &n);
        let k = BigUint::from_bytes_be(&h(&[&n.to_bytes_be(), &pad(&g)]));
        let b = BigUint::from_bytes_be(&random::<32>());
        let b_pub = (&k * &v + g.modpow(&b, &n)) % &n;
        Some(Self { n, salt, v, b, b_pub })
    }

    /// Checks the client's proof M1 for its public key A; returns our proof and K.
    fn verify(&self, a_bytes: &[u8], m1: &[u8]) -> Option<(SessionKey, SessionKey)> {
        let a = BigUint::from_bytes_be(a_bytes);
        if (&a % &self.n) == BigUint::ZERO {
            return None; // A ≡ 0 would make S known to anyone
        }
        let u = BigUint::from_bytes_be(&h(&[&pad(&a), &pad(&self.b_pub)]));
        let s = (&a * self.v.modpow(&u, &self.n)).modpow(&self.b, &self.n);
        let key = h(&[&s.to_bytes_be()]);
        let hn = h(&[&self.n.to_bytes_be()]);
        let hg = h(&[&BigUint::from(G).to_bytes_be()]);
        let hng: Vec<u8> = hn.iter().zip(hg).map(|(a, b)| a ^ b).collect();
        let (a_be, b_be) = (a.to_bytes_be(), self.b_pub.to_bytes_be());
        let expected = h(&[&hng, &h(&[USER]), &self.salt, &a_be, &b_be, &key]);
        // Not constant-time: the setup code is public, there is nothing to leak.
        (expected.as_slice() == m1).then(|| (h(&[&a_be, &expected, &key]), key))
    }
}

pub enum Step {
    /// Send this TLV8 back; pairing goes on (or failed: the reply says so).
    Reply(Vec<u8>),
    /// Send this TLV8 back; pairing is done with session key `key`.
    Done { reply: Vec<u8>, key: SessionKey },
}

/// One connection's pair-setup progress.
#[derive(Default)]
pub struct PairSetup {
    srp: Option<Srp>,
}

impl PairSetup {
    pub fn step(&mut self, body: &[u8]) -> Step {
        let items = Items::decode(body);
        match items.byte(tlv8::STATE) {
            Some(1) => {
                if items.byte(tlv8::FLAGS).is_none_or(|f| f & tlv8::FLAG_TRANSIENT == 0) {
                    debug!("pair-setup without the transient flag, carrying on as transient");
                }
                let Some(srp) = Srp::new() else { return Step::Reply(error(2)) };
                let reply = tlv8::encode(&[
                    (tlv8::STATE, &[2]),
                    (tlv8::SALT, &srp.salt),
                    (tlv8::PUBLIC_KEY, &srp.b_pub.to_bytes_be()),
                ]);
                self.srp = Some(srp);
                Step::Reply(reply)
            }
            Some(3) => {
                let checked = self.srp.take().zip(items.get(tlv8::PUBLIC_KEY)).zip(items.get(tlv8::PROOF));
                if let Some((proof, key)) = checked.and_then(|((srp, a), m1)| srp.verify(a, m1)) {
                    Step::Done { reply: tlv8::encode(&[(tlv8::STATE, &[4]), (tlv8::PROOF, &proof)]), key }
                } else {
                    info!("pair-setup: wrong proof");
                    Step::Reply(error(4))
                }
            }
            other => {
                info!("pair-setup: unexpected state {other:?}");
                Step::Reply(error(other.unwrap_or(0).wrapping_add(1)))
            }
        }
    }
}

fn error(state: u8) -> Vec<u8> {
    tlv8::encode(&[(tlv8::STATE, &[state]), (tlv8::ERROR, &[tlv8::ERROR_AUTHENTICATION])])
}

/// HKDF-SHA512 of `secret` → a 32-byte key.
pub fn derive(secret: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    // 32 bytes is far below HKDF-SHA512's 255 × 64 limit.
    let _ = hkdf::Hkdf::<Sha512>::new(Some(salt.as_bytes()), secret).expand(info.as_bytes(), &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client following the same equations reaches the same key, and both proofs check.
    #[test]
    #[expect(clippy::many_single_char_names, reason = "SRP's own names (RFC 5054)")]
    fn client_and_server_agree() {
        let server = Srp::new().expect("group");
        let (n, g) = (&server.n, &BigUint::from(G));
        let a = BigUint::from_bytes_be(&[0x42; 32]);
        let a_pub = g.modpow(&a, n);
        let k = BigUint::from_bytes_be(&h(&[&n.to_bytes_be(), &pad(g)]));
        let u = BigUint::from_bytes_be(&h(&[&pad(&a_pub), &pad(&server.b_pub)]));
        let x = BigUint::from_bytes_be(&h(&[&server.salt, &h(&[USER, b":", TRANSIENT_CODE])]));
        // S = (B − k·g^x)^(a + u·x)
        let base = (&server.b_pub + n * &k - (&k * g.modpow(&x, n)) % n) % n;
        let key = h(&[&base.modpow(&(&a + &u * &x), n).to_bytes_be()]);
        let hng: Vec<u8> =
            h(&[&n.to_bytes_be()]).iter().zip(h(&[&g.to_bytes_be()])).map(|(a, b)| a ^ b).collect();
        let (a_be, b_be) = (a_pub.to_bytes_be(), server.b_pub.to_bytes_be());
        let m1 = h(&[&hng, &h(&[USER]), &server.salt, &a_be, &b_be, &key]);
        let (proof, server_key) = server.verify(&a_be, &m1).expect("proof accepted");
        assert_eq!(server_key, key);
        assert_eq!(proof, h(&[&a_be, &m1, &key]));
        assert!(server.verify(&a_be, &[0; 64]).is_none());
        assert!(server.verify(&n.to_bytes_be(), &m1).is_none());
    }

    #[test]
    fn group_prime_is_3072_bits() {
        assert_eq!(BigUint::parse_bytes(N_HEX, 16).map(|n| n.bits()), Some(3072));
    }
}
