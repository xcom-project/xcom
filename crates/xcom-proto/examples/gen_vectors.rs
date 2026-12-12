//! Writes the golden vectors from the codec as it is now:
//!   cargo run -p xcom-proto --example gen_vectors [DIR]
//! DIR defaults to this crate's `vectors/`. The vectors pin the wire bytes,
//! so regenerate them only for a deliberate protocol change.

use std::path::{Path, PathBuf};

mod wire {
    pub use xcom_proto::file::*;
    pub use xcom_proto::*;
}

#[path = "../tests/support/cases.rs"]
mod cases;
#[path = "../tests/support/negative.rs"]
mod negative;

fn main() -> std::io::Result<()> {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors"));
    let written = cases::write_all(&dir)? + negative::write_all(&dir)?;
    println!("wrote {written} vector files under {}", dir.display());
    Ok(())
}
