//! xcomfs, the worker's view of home's files (design rules 1, 4 and 7): a
//! FUSE daemon that answers from leases and a content cache, keeps the
//! files it writes in its own copies, and asks home over the frame stream
//! for everything else.

mod client;
pub mod content;
mod daemon;
pub mod invalidator;
pub mod lease;
mod lru;
pub mod nodes;
pub mod own;
mod shared;
pub mod wire;
pub mod worker;
mod write;
pub mod writers;
