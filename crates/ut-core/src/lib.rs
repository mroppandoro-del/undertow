//! ut-core: the math and the wire format of Undertow.
//! GF(2^8) arithmetic, the coefficient generator, the sliding-window RLNC encoder/decoder,
//! and packet serialization. No I/O, no clock reads except `clock::now_us`.
//!
//! * [`gf256`]: field arithmetic (polynomial 0x11D) and row operations.
//! * [`rng`]: the bit-exact coefficient generator shared by sender and receiver.
//! * [`coding`]: [`coding::Encoder`] and [`coding::Decoder`] (online Gaussian elimination).
//! * [`wire`]: packet header, feedback and control encodings (big-endian).
//! * [`clock`]: process-monotonic microseconds.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod clock;
pub mod coding;
pub mod gf256;
pub mod rng;
pub mod wire;
