//! The xcom frame protocol: the message types and their encoding, with no
//! I/O beyond `std::io::Read` and `Write`.
//!
//! `vectors/` holds the exact bytes of every frame variant; another
//! implementation can test against them.

pub mod file;
mod frame;

pub use frame::{
    decode, encode, read_frame, write_frame, ExitStatus, FileStats, Frame, Hello, Place, ProcId,
    RunTimes, Spawn, PROTOCOL_VERSION,
};
