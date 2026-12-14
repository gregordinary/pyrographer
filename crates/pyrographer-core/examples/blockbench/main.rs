//! A bench pass over the Block backend's read and write path, on real media.
//!
//! `blocklist` reports what the guards say about this machine's devices without
//! opening anything. This one opens a device and *uses* it: the open with its
//! `O_EXCL`/`O_DIRECT` refusals, the geometry, the partition read, the `dump`
//! verb, the range checks against a live device, and -- only when asked -- the
//! whole gated write path, `plan_write` to `flash` to `verify`, with the
//! per-window read-back doing its work in the middle.
//!
//! It is the instrument, not the backend. Everything it exercises is
//! `pyrographer-core`'s; what is here is the driving, the timing, and the
//! ceremony that keeps a bench run off the wrong disk.
//!
//! # Running
//!
//! The inventory needs no privilege:
//!
//! ```text
//! cargo run --example blockbench
//! ```
//!
//! Everything past it needs an open, which needs root or membership of `disk`.
//! Point it at a loop device backed by a scratch file, never at real media:
//!
//! ```text
//! truncate -s 256M /tmp/scratch.img
//! DEV=$(udisksctl loop-setup -f /tmp/scratch.img | grep -o '/dev/loop[0-9]*')
//! sudo ./target/release/examples/blockbench --target "$DEV" --confirm "$DEV" --write
//! ```
//!
//! The target is named twice, its backing file is printed before anything is
//! written, and a device larger than `--max-bytes` (8 GiB by default) is refused
//! outright: a bench that can reach a 2 TB disk by a typo is not a bench.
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
    eprintln!("blockbench runs on Linux only");
    std::process::exit(2);
}
