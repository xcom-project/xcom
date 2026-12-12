//! The frame protocol, from the `xcom-proto` crate, under the path the rest
//! of xcom uses.

pub use xcom_proto::{
    decode, encode, read_frame, write_frame, ExitStatus, FileStats, Frame, Hello, Place, ProcId,
    RunTimes, Spawn, PROTOCOL_VERSION,
};
