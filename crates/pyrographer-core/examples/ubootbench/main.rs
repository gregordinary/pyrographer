//! A bench pass of the serial console against a real U-Boot, run in QEMU.
//!
//! Everything the console and the U-Boot driver do is pinned against a scripted
//! serial line. A script agrees with the code that was written to it, so this pass
//! puts the same code in front of mainline U-Boot itself: the board is
//! `qemu-system-aarch64 -M virt`, its console is a pseudo-terminal, and the far end
//! of every check is pyrographer's own CLI.
//!
//! It is the instrument, not the driver. What it adds is the board's lifecycle.
//! QEMU starts with the CPU stopped, and the board is powered on through QEMU's QMP
//! socket. The CLI starts as soon as U-Boot has printed its first line, so it
//! attaches partway through the boot log and meets the countdown or the boot menu,
//! as it does when a person starts it just after power-on.
//!
//! # A property of QEMU, not of a board
//!
//! In QEMU 8.2, a byte that reaches the emulated PL011 before U-Boot has set the
//! UART up leaves the console's input stuck for the rest of the session. Nothing
//! typed afterwards arrives. The CLI sends Ctrl-C as soon as it opens the port,
//! which is right for a board, where a byte sent before the UART is up is lost.
//! So the CLI is never started before the board has spoken. The harness holds its
//! own handle on the port from power-on, and reads only that first output, so QEMU
//! sees a reader throughout and nothing the CLI needs is lost.
//!
//! # Running
//!
//! `bench/run-uboot-bench.sh` builds the three U-Boot images and runs this. By hand:
//!
//! ```text
//! cargo build --release -p pyrographer --bin pyrographer
//! cargo build --release -p pyrographer-core --example ubootbench
//! ./target/release/examples/ubootbench --cli target/release/pyrographer \
//!     --base <u-boot.bin> --menu <u-boot.bin with AUTOBOOT_MENU_SHOW> \
//!     --keyed <u-boot.bin with AUTOBOOT_KEYED>
//! ```
//!
//! It needs no privilege. Linux only: it watches `/proc` to know when the CLI has
//! opened the port.
//!
//! # A person at a terminal
//!
//! `term` reads its keys from a terminal and refuses a pipe. Pass 6 gives it one
//! with util-linux's `script`, which runs a command on a pseudo-terminal of its own
//! and passes what the harness writes to it on as keys.
//!
//! # TFTP
//!
//! With `--net`, four more passes drive `tftp push`, `tftp serve` and `tftp receive`
//! against the same U-Boot, over a network. The harness must then be root of a
//! network namespace of its own, which `unshare -rn` gives an unprivileged user.
//! It makes a tap device at `192.168.1.254/24`, the address OpenWrt's BPI-R3 U-Boot
//! pulls from, and QEMU puts the board's NIC on it. Port 69 binds there with no
//! privilege on the real machine. Every transfer is checked with U-Boot's own
//! `crc32`, or byte for byte for an upload.
//!
//! It runs on Linux alone, because it needs `/proc`, and QEMU's Unix sockets. Anywhere else it builds to a
//! program that says so, so the rest of the workspace's checks run there.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
use linux::main;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("ubootbench runs on Linux only");
    std::process::exit(2);
}
