//! AirPlay 2 protocol pieces shared by a receiver (aird) and a sender: binary plists, TLV8,
//! transient SRP pairing, the encrypted channel of a paired connection, RTSP framing.
//!
//! No I/O policy and no logging here: callers decide what to say and where.

pub mod bplist;
pub mod rtsp;
pub mod secure;
pub mod srp;
pub mod tlv8;
