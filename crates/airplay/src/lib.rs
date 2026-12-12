//! AirPlay 2 protocol pieces shared by a receiver (aird) and a sender: binary plists, TLV8,
//! transient SRP pairing, the encrypted channel of a paired connection, RTSP framing; and
//! the two helpers both sides lean on, the kernel's randomness and poison-tolerant locks.
//!
//! No I/O policy and no logging here: callers decide what to say and where.

pub mod bplist;
pub mod rtsp;
pub mod secure;
pub mod srp;
pub mod sync;
pub mod tlv8;

/// `N` bytes from the kernel's random generator.
///
/// # Panics
///
/// If the kernel cannot give any: not something to carry on from.
#[must_use]
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    if let Err(e) = getrandom::fill(&mut b) {
        panic!("getrandom: {e}");
    }
    b
}
