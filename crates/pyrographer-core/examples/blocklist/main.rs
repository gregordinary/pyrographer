//! Exercise the Block backend's guards against whatever this machine has.
//!
//! It runs on Linux alone, because it needs the Block backend. Anywhere else it builds to a
//! program that says so, so the rest of the workspace's checks run there.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
use linux::main;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("blocklist runs on Linux only");
    std::process::exit(2);
}
