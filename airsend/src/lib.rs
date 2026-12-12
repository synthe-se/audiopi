//! airsend: an AirPlay 2 sender. [`session::Session`] pairs with a receiver (aird, or Apple's)
//! and streams pushed audio as realtime ALAC, on an NTP clock of its own.

pub mod alac;
pub mod ntp;
pub mod session;
pub mod source;
