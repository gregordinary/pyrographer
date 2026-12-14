# bench

The bench runs pyrographer against real hardware, and against real firmware in an emulator, and
keeps a transcript of each run.

Every other test in this repository runs against a scripted transport: bytes in, bytes out, no
device. That makes the codecs and the verbs testable without hardware, but it cannot stand in
for a pass against a device that can refuse.

## The Block backend

`blockbench` is the harness for the Block backend. It is an example in `pyrographer-core`, so it
calls the library's own `block::open`, `verbs::dump`, `verbs::plan_write`, `verbs::flash` and
`verbs::verify` directly.

The bench measures pyrographer against the platform. A separate probe, kept outside this
repository, measures what Linux itself allows on a raw block device.

Run the bench with one command:

    ./bench/run-block-bench.sh [size]

The script prompts for a password once. It creates a scratch file in `/tmp`, binds a loop device
to it through udisks, and runs four passes. It tees the transcript to
`bench/reports/block-<timestamp>.log`, with your name left out of the mount points. On exit, it
deletes the loop device and the scratch file, whether or not the passes succeeded.

`SUDO= ./bench/run-block-bench.sh` runs it without root. The inventory is then measured, and each
later pass is refused and recorded as a failure.

| Pass | Privilege | What it proves |
| --- | --- | --- |
| 1. inventory | none | that geometry, bus, mounts and the running-system refusal are all readable with nothing opened |
| 2. a GPT read back | root | that `verbs::partitions` parses a table written by another tool, over a block device |
| 3. read and write | root | the open, `dump`, the range checks on a live device, `plan_write`, `flash` with its per-window read-back, `verify`, and a second open that finds the written bytes still present |
| 4. the mounted case | root | that `O_EXCL` refuses a device the kernel holds, the claim the whole backend depends on |

Each check prints `ok` or `FAIL` as it runs, and again in a summary. If any check fails, the
harness exits non-zero.

### Running it by hand

The harness takes the device as an argument, and a write requires the device to be named twice:

    cargo build --release --example blockbench
    ./target/release/examples/blockbench                       # the inventory
    sudo ./target/release/examples/blockbench --target /dev/loopN \
        --confirm /dev/loopN --write

`--help` lists the other options. Before a write, the harness applies three guards:

- The target and `--confirm` must name the same device.
- A device larger than `--max-bytes` (8 GiB by default) is refused, so a mistyped device name
  cannot reach a real disk.
- A device with anything mounted on it is refused, unless `--allow-mounted` is passed.

The backend's own refusal of every disk the running system depends on applies before all three
guards, and has no override.

### Limits of a loop device

A loop device has the block layer's semantics (`O_EXCL`, `O_DIRECT`, partition scanning, the
page cache), and the passes test those semantics. Its backing store is a file in the host's own
page cache. A durability result measured here therefore applies to the API path, not to a
physical medium. To test durability on a physical medium, run the same harness against a USB
stick. `--max-bytes` exists to allow that run.

## The U-Boot bench

`ubootbench` runs pyrographer's serial console against mainline U-Boot in QEMU. The console and
the U-Boot driver are pinned against a scripted serial line, and a script agrees with the code it
was written for. This bench puts the same code in front of U-Boot itself. The board is
`qemu-system-aarch64 -M virt`, its console is a pseudo-terminal, and each check runs
pyrographer's own CLI.

Run the bench with one command:

    ./bench/run-uboot-bench.sh

The script fetches U-Boot v2026.10 into a cache directory, builds three images, and runs
seventeen passes. It tees the transcript to `bench/reports/uboot-<timestamp>.log`, and it needs no
privilege. The cache is `~/.cache/pyrographer-bench`, or `$PYROGRAPHER_BENCH_CACHE`. A first run
takes a minute or two, and a later run reuses the build.

U-Boot is licensed GPL-2.0, so this repository holds neither its source nor an image built from
it. The three fragments in `bench/uboot/` are applied to U-Boot's own `qemu_arm64_defconfig`, and
the script checks that each line survives:

- `base.config` adds TFTP in all three directions, and the addresses OpenWrt's BPI-R3 U-Boot
  uses. The other two go on top of it.
- `bootmenu.config` adds a boot menu in the shape OpenWrt's BPI-R3 U-Boot has. Its two entries
  only print markers.
- `keyed.config` stops the countdown only for a string of its own, as some vendor loaders do.

| Pass | Image | What it proves |
| --- | --- | --- |
| 1. interrupted during its boot | base | that `uboot` waits through the boot log, stops the countdown before it runs out, and runs a command |
| 2. a prompt inside command output | base | that the line `crc32` prints with `==> ` comes back whole, and the next command reads its own output |
| 2b. the countdown, at a waiting prompt | base | that `uboot --interrupt-at countdown` asks a silent line once with Ctrl-C, and the prompt answers |
| 3. the port is claimed | base | that a second pyrographer and another program's lock are both refused while one holds the port, and that the port is free afterward |
| 3b. the countdown, during the boot | base | that `uboot --interrupt-at countdown` waits for the countdown, stops it, and runs a command |
| 3c. a keyed autoboot | keyed | that `uboot --interrupt ctrl-c,z,h` stops a countdown that does not stop for Ctrl-C alone, and clears the line once the prompt appears |
| 4. a carriage return at a boot menu | boot menu | that a carriage return, which the interrupt never sends, runs the menu's default entry at once |
| 5. Ctrl-C at a boot menu | boot menu | that `uboot` closes the menu and reaches the prompt with no entry run |
| 6. a person at the boot menu, with `term` | boot menu | that Ctrl-C typed in `term` closes the menu to the prompt, that a file `term` sends to `loady` arrives whole by U-Boot's own `crc32`, and that Ctrl-] then `q` leaves with the terminal's settings restored |
| 7. a push through U-Boot's prompt | base, on a network | that `tftp push --port` types `tftpsrv`, sends the file and checks it with U-Boot's `crc32`, and that the board's own `crc32` of what it loaded is the file's |
| 8. a push with no console | base, on a network | that `tftp push --to` is answered by a `tftpsrv` another run typed, in 512-byte lock-step, and that U-Boot took every byte, by its `crc32` |
| 9. a pull | base, on a network | that `tftp serve` reports and refuses a name it does not serve, which U-Boot does not ask for again, then serves its own name in the 16-block window `tftpboot` asks for, by U-Boot's `crc32` |
| 9b. a capture over the console | base, on a network | that `uboot --capture` reads the file pass 9 loaded back out of RAM with `md.b`, every chunk closed by U-Boot's own `crc32`, and that it is the file byte for byte |
| 9c. a pull through U-Boot's prompt | base, on a network | that `tftp serve --port` types `tftpboot`, serves the file it asks for, and checks the load with U-Boot's `crc32` |
| 9d. a name the board makes up | base, on a network | that `tftp serve --any-name` serves a name it was not told, and that `--linger` then refuses every request and reports it |
| 10. an upload | base, on a network | that `tftp receive` takes `tftpput`'s upload byte for byte, reports the file's CRC-32, and leaves no partial file |
| 10b. an upload past the wrap | base, on a network | that `tftp receive` takes a 96 MiB `tftpput`, whose block number wraps from 65535 to 0, and that the file agrees with the `crc32` U-Boot printed, which `--crc32` named |

`term` reads its keys from a terminal and refuses a pipe. Pass 6 gives it one with util-linux's
`script`, which runs the command on a pseudo-terminal of its own and passes on what the harness
types.

Each check prints `ok` or `FAIL` as it runs, and again in a summary. If any check fails, the
script exits non-zero.

### The network the TFTP passes run on

The TFTP passes need a network. The script runs the harness in an unprivileged user and network
namespace (`unshare -rn`), where the harness is root of a network nobody else can see. It makes a
tap device there at 192.168.1.254/24, the address the BPI-R3's U-Boot pulls from, and QEMU puts
the board's NIC on it at 192.168.1.1. Port 69 binds in that namespace with no privilege on the
real machine. If the host refuses the namespace, the script says so and runs passes 1 to 6.

### Host tools

The script checks for these, and names any that is missing:

- `git`, `make` and `python3`
- `qemu-system-aarch64`
- A cross compiler, `aarch64-linux-gnu-gcc` by default
- `bison` and `flex`
- `script`, from util-linux
- `unshare`, from util-linux, and `ip`, from iproute2, for the TFTP passes

U-Boot's build also needs OpenSSL's headers. If bison and flex are missing and the host has
`apt-get`, the script fetches them into the cache without root:

    ./bench/run-uboot-bench.sh --fetch-host-tools

`CROSS_COMPILE` names another cross compiler, and `UBOOT_REPO` another copy of U-Boot's
repository.

### A property of QEMU

In QEMU 8.2, a byte can reach the emulated UART before U-Boot has set the UART up. The
console's input then stays stuck for the rest of the session. `uboot` sends Ctrl-C as soon as it
opens the port. That is right for a board, where a byte sent before the UART is up is lost. The
harness therefore powers the board on first, and starts the CLI once U-Boot has printed its
first line. The CLI attaches partway through the boot log, as it does for a person who starts it
just after power-on.

## The modem bench

`modembench` sends a file by XMODEM and by YMODEM to lrzsz's `rx` and `rb`, the receivers a
Linux shell has. The U-Boot bench covers U-Boot's receiver, which answers the `EOT` that ends a
file at once. lrzsz answers it one second after it arrives. That is the length of one read, the
time pyrographer's sender waits for the answer to a block.

Run the bench with one command:

    ./bench/run-modem-bench.sh

The script tees the transcript to `bench/reports/modem-<timestamp>.log`, and it needs no
privilege. It needs `socat`, and lrzsz. If lrzsz is missing and the host has `apt-get`, the
script fetches it into the cache without root:

    ./bench/run-modem-bench.sh --fetch-lrzsz

`LRZSZ_DIR` names another directory that holds `rx` and `rb`. lrzsz is licensed GPL-2.0, so this
repository runs it and holds no copy of it.

| Pass | Receiver | What it proves |
| --- | --- | --- |
| 1. XMODEM, checksum | `rx` | that a file sent to a receiver that asks with a `NAK` arrives whole, and that one `EOT` goes out |
| 2. XMODEM, CRC | `rx -c` | the same, for a receiver that asks with a `C` |
| 3. YMODEM | `rb` | that the batch's header, file and closing block are each accepted, the file arrives at its own length, and one `EOT` goes out |

The near end of each pass is `terminal::run`, the session `term` and the window's terminal run,
on a pseudo-terminal from `socat`. The harness carries the bytes between that pseudo-terminal
and the receiver, and holds each read for 16 ms first, as a USB serial adapter can. With no
latency, lrzsz's answer and a one-second deadline arrive within a millisecond of each other, so
a pass could not fail reliably.

A second `EOT` is what the bench looks for, and lrzsz 0.12.21 showed why it matters:

- An `EOT` that reaches `rx` within a second of the first starts that second again. `rx` then
  answers `NAK`, and accepts the next `EOT` a second later.
- An `EOT` that reaches `rx` after its `ACK` finds it gone. The byte stays on the terminal for
  the shell that ran `rx`, which reads `0x04` as Ctrl-D.

The receiver runs on pipes. `rx` flushes its terminal as it leaves, and on a pseudo-terminal
that flush can discard its last `ACK` before the other side reads it. A UART has sent the `ACK`
by then.
