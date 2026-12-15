//! xcom: place compile processes on other boxes at exec time.
//!
//! The worker and the broker are Linux only: the agent needs bwrap and FIFOs,
//! the broker needs pidfds. The device identity, the trust store, the TLS
//! channel, pairing by code and mDNS discovery run anywhere with a Unix
//! socket API, so a Mac can pair with a worker and see which paired devices
//! are on the network. `xcom doctor` of this machine and the MCP server run
//! there too; the MCP run tools say they need Linux. Those modules carry no
//! `cfg`; the rest do.

pub mod admission;
#[cfg(target_os = "linux")]
pub mod agent;
#[cfg(target_os = "linux")]
pub mod broker;
#[cfg(target_os = "linux")]
pub mod capacity;
pub mod device;
pub mod device_cmd;
#[cfg(target_os = "linux")]
pub mod discover;
pub mod discover_cmd;
#[cfg(target_os = "linux")]
pub mod doctor;
pub mod doctor_agent;
pub mod doctor_local;
#[cfg(target_os = "linux")]
pub mod eligibility;
#[cfg(target_os = "linux")]
pub mod fingerprint;
#[cfg(target_os = "linux")]
pub mod fs;
#[cfg(target_os = "linux")]
pub mod jobserver;
pub mod join_cmd;
#[cfg(target_os = "linux")]
pub mod launcher;
#[cfg(target_os = "linux")]
pub mod live;
pub mod mcp;
pub mod mdns;
pub mod pair;
pub mod pair_cmd;
#[cfg(target_os = "linux")]
pub mod peer;
#[cfg(target_os = "linux")]
pub mod placement;
pub mod private_dir;
#[cfg(target_os = "linux")]
pub mod probe;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod pump;
pub mod push;
#[cfg(target_os = "linux")]
pub mod remote;
#[cfg(target_os = "linux")]
pub mod rerun;
pub mod run_id;
pub mod seen;
#[cfg(target_os = "linux")]
pub mod serve;
#[cfg(target_os = "linux")]
pub mod sessions;
pub mod shell;
#[cfg(target_os = "linux")]
pub mod shutdown;
#[cfg(target_os = "linux")]
pub mod signals;
#[cfg(target_os = "linux")]
pub mod sink;
pub mod ssh;
#[cfg(target_os = "linux")]
pub mod stub;
pub mod sudo;
pub mod tls;
pub mod token_cmd;
#[cfg(target_os = "linux")]
pub mod top_cmd;
pub mod trust;
