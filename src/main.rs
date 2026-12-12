//! The xcom binary. On Linux it is the whole of xcom. Elsewhere it pairs and
//! discovers (`cli_portable`); the worker and the broker need Linux (bwrap,
//! FIFOs, pidfds).

#[cfg(target_os = "linux")]
mod cli;
#[cfg(not(target_os = "linux"))]
mod cli_portable;

#[cfg(target_os = "linux")]
fn main() {
    cli::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    cli_portable::main()
}
