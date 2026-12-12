//! Transient pair-setup, the HomeKit-style pairing of AirPlay 2 when no PIN is asked.
//!
//! SRP-6a over the RFC 5054 3072-bit group with SHA-512, user
//! `Pair-Setup`, the fixed code `3939`, computed as Apple's senders do (k and u over padded
//! values, the proofs over unpadded ones). Its session key K then keys the encrypted
//! control channel (see `secure`), and its first 32 bytes the audio (`shk`).
//!
//! [`PairSetup`] is the receiver's side, [`PairClient`] the sender's.

use crate::tlv8::{self, Items};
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

/// The group, and what both sides derive from it and the setup code.
struct Group {
    n: BigUint,
    g: BigUint,
    /// k = H(N | PAD(g))
    k: BigUint,
}

impl Group {
    fn new() -> Option<Self> {
        let n = BigUint::parse_bytes(N_HEX, 16)?;
        let g = BigUint::from(G);
        let k = BigUint::from_bytes_be(&h(&[&n.to_bytes_be(), &pad(&g)]));
        Some(Self { n, g, k })
    }

    /// x = H(salt | H(user ":" code))
    fn x(salt: &[u8]) -> BigUint {
        BigUint::from_bytes_be(&h(&[salt, &h(&[USER, b":", TRANSIENT_CODE])]))
    }

    /// u = H(PAD(A) | PAD(B))
    fn u(a_pub: &BigUint, b_pub: &BigUint) -> BigUint {
        BigUint::from_bytes_be(&h(&[&pad(a_pub), &pad(b_pub)]))
    }

    /// The client's proof: M1 = H(H(N) xor H(g) | H(user) | salt | A | B | K)
    fn m1(&self, salt: &[u8], a_be: &[u8], b_be: &[u8], key: &[u8]) -> SessionKey {
        let hng: Vec<u8> =
            h(&[&self.n.to_bytes_be()]).iter().zip(h(&[&self.g.to_bytes_be()])).map(|(a, b)| a ^ b).collect();
        h(&[&hng, &h(&[USER]), salt, a_be, b_be, key])
    }
}

/// The server side of one SRP exchange.
struct Srp {
    group: Group,
    salt: [u8; 16],
    v: BigUint,
    b: BigUint,
    b_pub: BigUint,
}

impl Srp {
    fn new() -> Option<Self> {
        let group = Group::new()?;
        let salt = random::<16>();
        let v = group.g.modpow(&Group::x(&salt), &group.n);
        let b = BigUint::from_bytes_be(&random::<32>());
        let b_pub = (&group.k * &v + group.g.modpow(&b, &group.n)) % &group.n;
        Some(Self { group, salt, v, b, b_pub })
    }

    /// Checks the client's proof M1 for its public key A; returns our proof and K.
    fn verify(&self, a_bytes: &[u8], m1: &[u8]) -> Option<(SessionKey, SessionKey)> {
        let n = &self.group.n;
        let a = BigUint::from_bytes_be(a_bytes);
        if (&a % n) == BigUint::ZERO {
            return None; // A ≡ 0 would make S known to anyone
        }
        let u = Group::u(&a, &self.b_pub);
        let s = (&a * self.v.modpow(&u, n)).modpow(&self.b, n);
        let key = h(&[&s.to_bytes_be()]);
        let (a_be, b_be) = (a.to_bytes_be(), self.b_pub.to_bytes_be());
        let expected = self.group.m1(&self.salt, &a_be, &b_be, &key);
        // Not constant-time: the setup code is public, there is nothing to leak.
        (expected.as_slice() == m1).then(|| (h(&[&a_be, &expected, &key]), key))
    }
}

pub enum Step {
    /// Send this TLV8 back; pairing goes on.
    Reply(Vec<u8>),
    /// Send this TLV8 back (it says so to the sender): pairing failed, for `reason`.
    Failed { reply: Vec<u8>, reason: &'static str },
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
                // Without the transient flag too: there is only one code to check against.
                let Some(srp) = Srp::new() else {
                    return Step::Failed { reply: error(2), reason: "SRP group" };
                };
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
                    Step::Failed { reply: error(4), reason: "wrong proof" }
                }
            }
            other => {
                Step::Failed { reply: error(other.unwrap_or(0).wrapping_add(1)), reason: "unexpected state" }
            }
        }
    }
}

/// The sender's side of a transient pair-setup: M1 out, M2 in, M3 out, M4 in.
pub struct PairClient {
    /// After M2: our expected M4 proof, and the session key.
    pending: Option<(SessionKey, SessionKey)>,
}

impl PairClient {
    /// Starts pairing; returns the client and the M1 body to POST to `/pair-setup`
    /// (with `X-Apple-HKP: 4`).
    #[must_use]
    pub fn start() -> (Self, Vec<u8>) {
        let m1 = tlv8::encode(&[
            (tlv8::METHOD, &[0]),
            (tlv8::STATE, &[1]),
            (tlv8::FLAGS, &[tlv8::FLAG_TRANSIENT]),
        ]);
        (Self { pending: None }, m1)
    }

    /// Takes the receiver's M2 (salt, B); returns the M3 body (A, proof).
    ///
    /// # Errors
    ///
    /// When M2 is an error, or lacks the salt or a valid public key.
    #[expect(clippy::many_single_char_names, reason = "SRP's own names (RFC 5054)")]
    pub fn m3(&mut self, m2: &[u8]) -> Result<Vec<u8>, &'static str> {
        let items = Items::decode(m2);
        if items.get(tlv8::ERROR).is_some() || items.byte(tlv8::STATE) != Some(2) {
            return Err("pair-setup refused (M2)");
        }
        let (Some(salt), Some(b_bytes)) = (items.get(tlv8::SALT), items.get(tlv8::PUBLIC_KEY)) else {
            return Err("M2 without salt or public key");
        };
        let group = Group::new().ok_or("SRP group")?;
        let (n, g, k) = (&group.n, &group.g, &group.k);
        let b_pub = BigUint::from_bytes_be(b_bytes);
        if (&b_pub % n) == BigUint::ZERO {
            return Err("B ≡ 0");
        }
        let a = BigUint::from_bytes_be(&random::<32>());
        let a_pub = g.modpow(&a, n);
        let u = Group::u(&a_pub, &b_pub);
        let x = Group::x(salt);
        // S = (B − k·g^x)^(a + u·x) mod N, kept positive
        let kgx = (k * g.modpow(&x, n)) % n;
        let base = (&b_pub + n - kgx) % n;
        let key = h(&[&base.modpow(&(&a + &u * &x), n).to_bytes_be()]);
        let (a_be, b_be) = (a_pub.to_bytes_be(), b_pub.to_bytes_be());
        let m1 = group.m1(salt, &a_be, &b_be, &key);
        self.pending = Some((h(&[&a_be, &m1, &key]), key));
        Ok(tlv8::encode(&[(tlv8::STATE, &[3]), (tlv8::PUBLIC_KEY, &a_be), (tlv8::PROOF, &m1)]))
    }

    /// Takes the receiver's M4 (its proof); returns the session key once it checks.
    ///
    /// # Errors
    ///
    /// When M4 is an error, or its proof is not the one expected.
    pub fn finish(self, m4: &[u8]) -> Result<SessionKey, &'static str> {
        let items = Items::decode(m4);
        let (expected, key) = self.pending.ok_or("M4 before M2")?;
        if items.byte(tlv8::STATE) != Some(4) || items.get(tlv8::ERROR).is_some() {
            return Err("pair-setup refused (M4)");
        }
        (items.get(tlv8::PROOF) == Some(&expected[..])).then_some(key).ok_or("wrong receiver proof")
    }
}

fn error(state: u8) -> Vec<u8> {
    tlv8::encode(&[(tlv8::STATE, &[state]), (tlv8::ERROR, &[tlv8::ERROR_AUTHENTICATION])])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two sides, through their TLV8 messages, end up with the same key.
    #[test]
    fn client_and_server_pair() {
        let mut server = PairSetup::default();
        let (mut client, m1) = PairClient::start();
        let Step::Reply(m2) = server.step(&m1) else { panic!("M2") };
        let m3 = client.m3(&m2).expect("M3");
        let Step::Done { reply: m4, key: server_key } = server.step(&m3) else { panic!("M4") };
        assert_eq!(client.finish(&m4).expect("receiver proof"), server_key);
    }

    #[test]
    fn a_wrong_proof_fails_both_ways() {
        let mut server = PairSetup::default();
        let (mut client, m1) = PairClient::start();
        let Step::Reply(m2) = server.step(&m1) else { panic!("M2") };
        let mut m3 = client.m3(&m2).expect("M3");
        let last = m3.len() - 1;
        m3[last] ^= 1; // the proof is the last item
        assert!(matches!(server.step(&m3), Step::Failed { .. }));
        assert!(client.finish(&tlv8::encode(&[(tlv8::STATE, &[4]), (tlv8::PROOF, &[0; 64])])).is_err());
    }

    #[test]
    fn group_prime_is_3072_bits() {
        assert_eq!(Group::new().map(|g| g.n.bits()), Some(3072));
    }
}
