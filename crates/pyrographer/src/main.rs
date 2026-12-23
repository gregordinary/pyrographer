//! pyrographer: the command-line tool for flashing and recovering embedded devices.
//!
//! A thin consumer of `pyrographer-core`. It parses a subcommand, calls the
//! matching verb, and renders the result to the terminal. Core never prints, so
//! this binary writes every line of output. That includes the progress events a
//! long verb emits, and the hint an error carries.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::File;
use std::io::{BufReader, BufWriter, IsTerminal, Read, Write};
use std::net::IpAddr;
use std::process::ExitCode;
use std::time::Instant;

use pyrographer_core::agent::{DfuAgent, FlashAgent, RockusbAgent};
use pyrographer_core::block::{self, BlockDevice};
use pyrographer_core::bootstrap::ingenic::{self, CarriedIdentity, IngenicLoader, Stage};
use pyrographer_core::bootstrap::mediatek;
use pyrographer_core::bootstrap::starfive::{self, UartBootRequest};
use pyrographer_core::codec::console as console_codec;
use pyrographer_core::codec::ingenic_boot::BootRomIdentity;
use pyrographer_core::codec::rkboot;
use pyrographer_core::codec::rkfw;
use pyrographer_core::codec::rockusb::{ResetMode, StorageMedium};
use pyrographer_core::codec::splhdr::Origin;
use pyrographer_core::codec::wire::{self, Wire};
use pyrographer_core::console::{self, Seen};
use pyrographer_core::discovery::{self, DeviceInfo, Mode};
use pyrographer_core::fill::FillReport;
use pyrographer_core::firmware::{self, Package};
use pyrographer_core::image::{SyncReader, SyncWriter};
use pyrographer_core::layout::{Layout, ListTarget};
use pyrographer_core::partition::{Partition, PartitionTable, TableFormat};
use pyrographer_core::progress::{Cancel, Progress, describe_seconds, seconds_left};
use pyrographer_core::recovery::{self, RecoveryPlan, RecoveryRequest};
use pyrographer_core::soc::Soc;
use pyrographer_core::transport::{
    DEFAULT_BAUD, Serial, SerialTransport, Transport, UdpTransport, UsbTransport, Wiretap,
};
use pyrographer_core::uboot::agent::{PullRoute, UBootAgent};
use pyrographer_core::uboot::sysrq::LinuxReboot;
use pyrographer_core::uboot::{
    BootPlan, Gadget, GadgetDevice, HeldCapture, InterruptAt, InterruptKeys, Resume, UBoot,
};
use pyrographer_core::verbs::{
    ClonePlan, ConfirmedWrite, FirmwarePlan, FirmwareWrite, LoaderCapability, MediumAnswer,
    ParamAuthorSource, ParamMedium, SegmentedPlan, TableAction, Touches, Unpartitioned, WritePlan,
};
use pyrographer_core::{Error, Result, verbs};

use landing::Landing;

mod android;
mod landing;
mod term;
mod tftp;

const HELP: &str = "\
pyrographer - flashing and recovery for embedded devices

USAGE:
    pyrographer <COMMAND> [OPTIONS]

    The command comes first. `-h`/`--help` prints this guide, and
    `-V`/`--version` prints the version.

COMMANDS:
    list [--blocks]               List connected boards and the mode each is in,
                                  and with --blocks, this machine's disks
    db --loader <file>            Upload a loader to bring a maskrom board to
                                  loader mode
    usbboot --stage1 <file>       Bootstrap an Ingenic XBurst boot-ROM board to
                                  DFU mode (see USBBOOT OPTIONS)
    info                          Report the flash geometry of the connected device
    chipver                       Ask the loader which SoC it is running on, or
                                  an Ingenic boot ROM which chip it is
    capability                    Ask the loader what it says it can do
    storage                       Ask which storage medium the loader is addressing,
                                  or with --switch <medium>, point it at another
                                  (see STORAGE OPTIONS)
    partitions                    Print the device's partition table
    dump <lba> <sectors> <file>   Read sectors from the device into a file
                                  (refuses to overwrite <file> without --force)
    flash <lba> <file>            Write a file to the flash at <lba>
    clone                         Copy one board's whole flash onto another
    repair-table                  Rewrite a damaged GPT copy from the intact one:
                                  primary from backup, or backup from primary
                                  (needs --soc, see WRITE OPTIONS)
    repair-param                  Rewrite a damaged Rockchip parameter copy from an
                                  intact one, on raw NAND, which keeps several
                                  copies (needs --soc, see WRITE OPTIONS)
    author-param                  Write a fresh Rockchip parameter table from a
                                  layout (needs --soc, see AUTHOR OPTIONS)
    author-gpt                    Write a fresh GPT from a layout (needs --soc,
                                  see AUTHOR OPTIONS)
    write-idb --loader <file>     Write a loader's ID block at sector 64: the
                                  first stage the BootROM reads (needs --soc)
    firmware-info <file>          Read and check a Rockchip firmware package
                                  (update.img), and report what it holds
    flash-firmware <file>         Write a Rockchip firmware package: every
                                  partition image, the GPT its parameter
                                  describes, and the ID block (needs --soc)
    verify <lba> <file>           Compare the flash at <lba> against a file
    reset                         Reboot the connected device, or end its session
                                  another way (see RESET OPTIONS)
    recover                       Write a StarFive JH7110 board's boot flash over
                                  a serial line (see RECOVER OPTIONS)
    uartboot --rom <chip>         Boot a StarFive JH7110 or MediaTek MT7986 board
                                  into U-Boot over a serial line, writing nothing
                                  (see UARTBOOT OPTIONS)
    console                       Watch a serial console for the text that says a
                                  board worked, or that it did not (see CONSOLE
                                  OPTIONS)
    uboot                         Drive a U-Boot prompt over a serial line: start a
                                  rockusb or mass-storage gadget, boot from somewhere
                                  else for one boot, or type one command (see UBOOT
                                  OPTIONS)
    term --port <path>            Type at a serial console yourself, as a
                                  terminal program does (see TERM OPTIONS)
    tftp push <file>              Send a file to a board's TFTP server, or load
                                  it through a U-Boot prompt (see TFTP OPTIONS)
    tftp serve <file>             Serve one file to the board that asks for it
                                  by name (see TFTP OPTIONS)
    tftp receive <file>           Take one file a board writes by TFTP (see
                                  TFTP OPTIONS)
    fastboot info                 Read every variable an Android device in
                                  fastboot lists, and lay out its partitions
    fastboot getvar <name>        Read one fastboot variable
    fastboot reboot [<target>]    Reboot an Android device from fastboot to its
                                  system, the bootloader, fastbootd or recovery
    fastboot boot <image>         Boot a boot image from RAM, writing nothing
    fastboot flash <part> <image> Write an image to a named partition. Nothing
                                  is read back.
    fastboot unlock --via <cmd>   Unlock the bootloader, which erases the phone
                                  (needs a typed confirmation)
    fastboot set-active <slot>    Make a slot the one the device boots
    fastboot cmd <text>           Send one fastboot command, ungated
                                  (see FASTBOOT OPTIONS)
    sideload <package>            Send an update package to an Android
                                  recovery's sideload (see SIDELOAD OPTIONS)
    help                          Show this help

OPTIONS:
    --device <bus>:<address>      Which board to act on, as `list` prints it.
                                  Needed only when more than one is connected.
    --device <node>               Which block device to act on: a device node,
                                  as in /dev/sdb (see BLOCK DEVICES). Never
                                  optional: a disk is acted on only when it is
                                  named.
    --device ecnt@<port>          The vendor flash behind a Gemtek W1700K's stock
                                  loader, typed at its ECNT> prompt on <port>,
                                  for info, dump, flash and verify (see VENDOR
                                  FLASH OPTIONS). It opens from a power-on.

    --force                       For dump: overwrite the output file if it
                                  already exists (otherwise dump refuses).

    --loader <file>               The loader blob `db` uploads: an rkbin
                                  `_loader.bin` for the board's SoC. The SoC
                                  knowledge lives in this file, not in pyrographer.
                                  `db` prints the SoC the container says it was
                                  built for before uploading anything. `db` and
                                  `write-idb` also take a firmware package
                                  (update.img), and use the loader inside it.

    --code471 <file>              Raw download-boot stages for `db`, in place of
    --code472 <file>              --loader: the bare 471 (DRAM init) and 472
                                  (loader) payloads with no container around
                                  them, as mainline U-Boot's binman emits them
                                  (u-boot-rockchip-usb471.bin / -usb472.bin).
                                  Give one or both. 471 is always sent first.

    --partition <name>            Act on the partition the device's own table
                                  calls <name>, instead of on an LBA. Takes the
                                  place of <lba> (and, for dump, of <sectors>):

                                      pyrographer dump   --partition boot boot.img
                                      pyrographer flash  --partition boot boot.img
                                      pyrographer verify --partition boot boot.img

DB OPTIONS (db):
    --maskrom                     Upload to a board that `list` shows as a loader
                                  because it presents a serial string, when nothing
                                  answers on it
    --soc <soc>                   The SoC the board is, like rk3576. An rkbin
                                  container names the SoC it was built for, and
                                  db checks that name against this one. A file
                                  built for another SoC is refused before a byte
                                  is uploaded. Without it the container's claim
                                  is printed and nothing is checked.
                                  It is a weaker gate than the write path's.
                                  Whoever built the file wrote the claim, so the
                                  gate catches a wrong file, not a false claim. A
                                  maskrom board answers no chipver and its SRAM
                                  cannot be read back, so this is the only check
                                  there is. Bare --code471/--code472 stages carry
                                  no container and so name no SoC. Nothing is
                                  checked for those.

BLOCK DEVICES:
    An SD card in a reader, or a board that has come up as mass storage, is a
    target for `info`, `partitions`, `dump`, `flash`, `verify`, `clone` and the
    table commands. They run the same plan and the same mandatory
    window-by-window read-back as on a board. Name it by its node:
    --device /dev/sdb.

    The operating system also owns a block device. pyrographer asks the kernel
    for exclusive use of it. The kernel refuses if anything else holds it, such
    as a mounted filesystem, an active swap, or a volume stacked on it, and names
    the remedy. Reads and read-backs bypass the page cache, so what comes back is
    the device's answer and not a page the host is holding.

    Every disk the running system rests on is refused outright, transitively
    and with no override: `/` is routinely a volume over a container over a
    partition, and the disk underneath all of it is refused too.

    There is no loader on a disk, so --soc is refused here. The guards above
    protect the write instead. `list --blocks` needs no privilege. Every other
    command opens the device, even to build a plan, and opening it needs root or
    membership of the `disk` group. Linux only.

WRITE OPTIONS (flash, clone, repair-table, repair-param, author-param, author-gpt,
               write-idb, flash-firmware):
    --soc <soc>                   The SoC the board being written is, like rk3576.
                                  Every write is gated on the running loader's own
                                  answer matching it, byte for byte. Without it,
                                  the plan is shown and the write is refused. For
                                  clone, this names the destination.
    --dry-run                     Show what the write would touch, and stop
    --yes                         Do not ask for confirmation
    --backup <file>               For flash: once confirmed, copy the sectors the
                                  write overwrites to <file> before it starts,
                                  and print the command that puts them back.
                                  It reads the whole range, so on an eMMC it
                                  takes about as long as the write. A file that
                                  exists is refused.

VENDOR FLASH OPTIONS (flash --device ecnt@<port>):
    --via <route>                 How each block reaches the board's RAM:
                                  console  By loady over the serial line, at about
                                           10 KiB a second at 115200 baud. The
                                           default.
                                  pull     By the board's own tftpboot from this
                                           machine, well under a second a block.
                                           It needs a cable to the board's
                                           network port, an address on its
                                           subnet, and port 69 (see TFTP
                                           OPTIONS). One small load proves the
                                           route before the plan.
    --board-ip <address>          For --via pull: the board's address, set for
                                  this session (default the loader's ipaddr)

    Either way, the board checks each block with its own crc32 before anything
    is erased, and again after it is read back from the flash. serverip is set
    for the session only, and nothing is saved.

RESET OPTIONS (reset):
    --mode <mode>                 What the board does once it acknowledges. The
                                  mode is the reset command's subcode.
                                  reset     Reboot. The default, and the only mode
                                            a board has answered.
                                  msc       Reboot into USB mass storage, where the
                                            host operating system owns the board as
                                            a block device and rockusb does not
                                            answer. [COMMUNITY]
                                  poweroff  Power off rather than reboot.
                                            [COMMUNITY]
                                  maskrom   Reboot into maskrom. `db` then uploads
                                            a loader to bring it back.
                                            [COMMUNITY]
                                  The three tagged modes are the reference tools'
                                  subcodes, untried on a board. None writes flash.

STORAGE OPTIONS (storage):
    --switch <medium>             Point the loader at another medium, then ask it
                                  which medium it addresses and report the answer.
                                  It writes no flash. Every sector number after it
                                  names a place on the new medium, and a write plan
                                  says which. The media are emmc, sd (sd0), sd1,
                                  nand, spi-nor, spi-nand, mtd-nand, mtd-spi-nand,
                                  mtd-spi-nor, sata, pcie, ufs and ram, or an index.
                                  rkdeveloptool's `cs` uses 1 for eMMC, 2 for an SD
                                  card and 9 for SPI NOR (mtd-spi-nor). [COMMUNITY]

AUTHOR OPTIONS (author-param, author-gpt):
    --medium emmc|nand            author-param only: where the parameter copies go,
                                  and what a layout's offsets count from. eMMC keeps
                                  one copy at sector 0x2000, and raw NAND keeps
                                  several from sector 0. A GPT is absolute and takes
                                  no medium.
    --layout <file>               A native-format layout: one partition per line,
                                  `name first_lba sectors [type] [uuid=<GUID>]
                                  [bootable]`, hex or decimal, `-` to grow to the
                                  end, `#` for a comment. For author-gpt the type,
                                  the uuid=, and a `disk-guid <GUID>` line are read.
                                  author-param ignores them.
    --mtdparts <file>             A Rockchip partition list: a whole parameter file,
                                  its CMDLINE line, an `mtdparts=` token, or the bare
                                  list. author-gpt takes a parameter file only if it
                                  says TYPE: GPT, and author-param only if it does
                                  not.
    --from-block <file>           author-param only: an existing parameter's whole
                                  text, framed verbatim, with FIRMWARE_VER and every
                                  other key kept.
                                  author-param takes one of --layout, --mtdparts or
                                  --from-block. author-gpt takes one of --layout or
                                  --mtdparts.

CLONE OPTIONS:
    --from <bus>:<address>        The board to copy (read only)
    --to <bus>:<address>          The board to overwrite

RECOVER OPTIONS (StarFive JH7110, over a serial line):
    --port <path>                 The serial port, e.g. /dev/ttyUSB0 or COM3
    --agent <file>                The recovery agent (jh7110-recovery-*.bin)
    --spl <file>                  The SPL to write: u-boot-spl.bin, which is
                                  headered here, or u-boot-spl.bin.normal.out
    --uboot <file>                The U-Boot payload to write, sent as-is
    --dry-run                     Show what the recovery would write, and stop
    --yes                         Do not ask for confirmation
    --verbose                     Print each block sent and each answer to it
    --wire-log <file>             Write every byte sent and received to <file>,
                                  stamped, in hex and ASCII

    recover writes the board's QSPI NOR flash: the SPL at 0x0 and U-Boot at
    0x100000. It writes at least one of --spl or --uboot, and an SPL needs
    --uboot beside it, because the agent also writes a copy of the SPL inside
    the U-Boot region. The board must be strapped into UART recovery. recover
    types at the agent's menu only when the agent asks, and reads the agent's
    verdict after every file. Unlike every other write, a StarFive recovery is
    not read back, because the agent cannot read flash. OTP fuse burning is
    never offered.

UARTBOOT OPTIONS (boot U-Boot in RAM over a serial line):
    --port <path>                 The serial port, e.g. /dev/ttyUSB0 or COM3
    --rom <chip>                  The board's chip: jh7110 or mt7986. Required.
                                  The two BootROMs speak unrelated protocols, and
                                  a serial line does not say which one is there.
    --prompt <text>               U-Boot's prompt (default \"=> \")
    --verbose                     Print each step of the transfers as it happens
    --wire-log <file>             Write every byte sent and received to <file>,
                                  stamped, in hex and ASCII

  For --rom jh7110:
    --spl <file>                  A mainline SPL built with
                                  CONFIG_SPL_YMODEM_SUPPORT: u-boot-spl.bin, or
                                  u-boot-spl.bin.normal.out
    --uboot <file>                The u-boot.itb that SPL loads

    uartboot sends the SPL to the board's BootROM and U-Boot to the SPL, and
    stops U-Boot at its prompt. Nothing is written to the board, which must be
    strapped into UART recovery. `uboot --gadget ums` on the same port then hands
    the board's eMMC to this machine as a disk, and the block-device commands
    write it with a read-back of every window.

  For --rom mt7986:
    --bl2 <file>                  The raw bl2.bin of a TF-A built with
                                  BOOT_DEVICE=ram and RAM_BOOT_UART_DL=1. A BL2
                                  for a flash medium (*-preloader.bin) is refused.
    --fip <file>                  The FIP holding BL31 and U-Boot, such as
                                  OpenWrt's *-bl31-uboot.fip
    --bl2-baud <rate>             The rate BL2 is sent at (default 460800)
    --fip-baud <rate>             The rate the FIP is sent at (default 921600)

    uartboot probes for the BootROM, which listens for a moment after power-on:
    start it with the board off, then power the board on. It sends BL2 to the
    BootROM and checks the BootROM's checksum before BL2 runs, sends the FIP to
    BL2 in packets BL2 checks, and stops U-Boot at its prompt. Nothing is written
    to the board. The console runs at 115200 baud before and after. A lower rate
    helps an adapter or a line that cannot carry the defaults.

CONSOLE OPTIONS (watch a serial line):
    --port <path>                 The serial port, e.g. /dev/ttyUSB0 or COM3
    --baud <rate>                 The console's rate (default 115200)
    --expect <pattern>            Text that means it worked. Repeatable.
    --or-fail <pattern>           Text that means the board reported a failure.
                                  Repeatable. A match exits non-zero.
    --reads <n>                   How many quiet reads in a row the wait allows
                                  (default 30). Each quiet read lasts about a
                                  second, and a board that is printing keeps the
                                  wait open.
    --wire-log <file>             Write every byte received to <file>, stamped,
                                  in hex and ASCII

    Patterns are matched as bytes, with no line splitting and no normalization, so
    a trailing space is part of the pattern. To write a byte the shell would remove
    or interpret, use \\n, \\r, \\t, \\0, \\\\, or \\xNN. The pattern the board
    printed first is the one reported, whatever order the patterns were given in.

    console reports what appeared and does not assert a result. If nothing matches
    before the line falls quiet, console reports that the pattern did not appear.
    The cause can be a failure, a slow boot, a wrong baud rate, or a console on
    another UART.

UBOOT OPTIONS (drive a bootloader prompt over a serial line):
    --port <path>                 The serial port the board's console is on
    --baud <rate>                 Its rate (default 115200)
    --prompt <text>               The prompt to match (default \"=> \"). Boards
                                  use different prompts, and pyrographer keeps no
                                  catalog of them.
    --reads <n>                   How many quiet reads in a row each wait allows
                                  (default 30)
    --wire-log <file>             Write every byte sent and received to <file>,
                                  stamped, in hex and ASCII

    --gadget rockusb|ums          Start a U-Boot gadget, handing the board's flash
                                  to the USB side: rockusb answers as a loader in
                                  `list`, and ums (USB mass storage) appears as a
                                  disk in `list --blocks`. This completes the
                                  RAM-boot that `db` or `uartboot` starts.
    --gadget-dev <if>:<index>     Which block device the gadget exposes (default
                                  mmc:0). Write <controller>:<if>:<index> when the
                                  gadget is not on USB controller 0.

    --boot-from <targets>         Set U-Boot's boot_targets and boot, for this boot
                                  only. Nothing is saved: U-Boot keeps its
                                  environment in RAM until `saveenv` writes it, and
                                  --boot-from never sends `saveenv`. The next reset
                                  restores the board's own order. --dry-run asks the
                                  board what it boots from now, and stops. --yes
                                  skips the question.

    --cmd <line>                  Type one command at the prompt and print what came
                                  back. Warning: this is ungated. U-Boot runs
                                  whatever you type, `saveenv` included, with no
                                  plan and no confirmation.

    --capture <hex>               Copy the board's RAM from this address to a file,
    --length <hex>                over the console: md.b for each 64 KiB, closed by
    --out <file>                  the board's own crc32 of it (or a second read, on
                                  a board with no crc32). It types nothing else and
                                  writes nothing on the board. Fill the RAM first,
                                  with --cmd. The file is written as <file>.partial
                                  and renamed once whole, its SHA-256 is printed,
                                  and none of the bytes are shown. About 2.3 KiB a
                                  second at 115200 baud. --force overwrites <file>,
                                  and replaces a <file>.partial.
    --resume                      Continue the capture <file>.partial holds, from
                                  its last whole chunk. The board's own crc32 must
                                  vouch for those bytes first, so a board with no
                                  crc32 cannot resume. With no <file>.partial, the
                                  capture starts at the beginning.
    --capture-baud <rate>         Run the console at this rate for the capture,
                                  then go back to --baud. It types setenv
                                  baudrate, which U-Boot keeps in RAM, and never
                                  saveenv, so a reset restores the board's own
                                  rate. 115200 reads three times as fast as 38400.
                                  The rate goes back whether the capture finished
                                  or failed. Ctrl-C ends pyrographer itself, so
                                  the console stays at this rate, and the next
                                  command takes it as --baud.

    --interrupt-at start|countdown
                                  When the first Ctrl-C goes out (default start,
                                  at once). countdown sends nothing until the
                                  board prints its autoboot countdown or a boot
                                  menu, for a loader that hangs on a key pressed
                                  during its boot. A line silent from the start
                                  gets one Ctrl-C, for a board already at its
                                  prompt.
    --interrupt <keys>            The keys that stop the countdown, in order and
                                  separated by commas (default ctrl-c). A key is
                                  ctrl-c, esc, space, or letters, as in
                                  ctrl-c,z,h. They answer the countdown or the
                                  board's own autoboot notice, and never a boot
                                  menu, which gets Ctrl-C. A digit and Enter are
                                  refused, because a boot menu runs the entry
                                  they pick. One Ctrl-C at the prompt then clears
                                  what the keys left on the line. A countdown is
                                  U-Boot's own banner, or the bare seconds a
                                  loader with no banner prints.
    --from-linux sysrq            The board is running Linux on this console.
                                  Reboot it into its bootloader first, with no
                                  login: a BREAK and SysRq s (sync), a BREAK and
                                  u (remount read-only), and a BREAK and b
                                  (reset), each sent only after the kernel
                                  answered the one before. Programs on the board
                                  are not stopped, so unsaved work is lost. It
                                  asks first. --yes skips the question, and
                                  --dry-run says what it would send and sends
                                  nothing. The kernel takes SysRq from its serial
                                  console only when SysRq is on and the kernel is
                                  built with CONFIG_MAGIC_SYSRQ_SERIAL.

    uboot takes exactly one of --gadget, --boot-from, --cmd and --capture. Every
    form first sends Ctrl-C to interrupt autoboot, and sends nothing else until
    the prompt appears, unless --interrupt names other keys. Ctrl-C stops a
    countdown and closes a boot menu without running an entry. On a board already at a prompt it only produces another
    prompt. A command is typed and its echo checked before Enter is pressed. A
    line that comes back different is discarded with Ctrl-C and typed again one
    byte at a time, so a loader that drops bytes never runs a command nobody
    typed.

TERM OPTIONS (type at a serial console):
    --port <path>                 The serial port, e.g. /dev/ttyUSB0 or COM3
    --baud <rate>                 Its rate (default 115200)
    --enter cr|lf|crlf            What Enter sends (default cr, which U-Boot and
                                  StarFive's recovery agent read)
    --hex                         Show every byte each way in hex and ASCII, as the
                                  wire log lays it out, in place of the text
    --timestamps                  Start each line with the time it arrived
    --send-xmodem <file>          The file Ctrl-] then s sends by XMODEM, once a
    --send-ymodem <file>          receiver asks for it, such as U-Boot's loadx or
                                  loady typed at the prompt. Give one.
    --verbose                     Print each step of a file transfer
    --wire-log <file>             Write every byte sent and received to <file>,
                                  stamped, in hex and ASCII

    Keys go to the board as you press them, Ctrl-C included. Ctrl-] is the
    escape: then q leaves, b sends a break, d and r toggle DTR and RTS, s sends
    the file, a second Ctrl-] sends one, and ? lists them. Warning: this is
    ungated. U-Boot runs whatever it is sent, `saveenv` included, with no plan and
    no confirmation. When the port is lost, term waits for it to come back, by its
    /dev/serial/by-id name where it has one. On Windows, term reads a line at a
    time and Enter sends it. A line that starts with Ctrl-] is a command there.

TFTP OPTIONS (a board's network port):
    --to <address>[:<port>]       For push: the board's TFTP server, on port 69
                                  unless a port is named
    --port <path>                 For push and serve: a U-Boot prompt on this
                                  serial port instead. push types tftpsrv at it
                                  and sends the file. serve sets U-Boot's
                                  serverip to this machine for the session,
                                  types tftpboot, and serves the file it asks
                                  for. Either checks what landed with U-Boot's
                                  crc32. Nothing is written to the board's
                                  storage, so neither asks a confirmation. --to
                                  then sets U-Boot's ipaddr for this session,
                                  and --baud, --prompt, --reads, --interrupt-at,
                                  --interrupt and --wire-log work as they do for
                                  uboot.
    --addr <hex>                  For push and serve with --port: where U-Boot
                                  loads the file (default its loadaddr)
    --as <name>                   For push and serve: the name the board is told
                                  or asks for (default the file's own name)
    --wait <seconds>              For push with no console: how long to keep
                                  asking for the server (default 30)
    --any-name                    For serve with no console: serve the file under
                                  whatever name a board reads, and print each
                                  name. For a board that asks for a name made
                                  from its address, or a new name each boot.
                                  Every client that reads from this port then
                                  gets the file.
    --linger <seconds>            For serve with no console: after the transfer,
                                  listen this much longer, serve nothing more,
                                  and print any datagram that is not TFTP. Some
                                  boards report their result that way.
    --bind <address>[:<port>]     For serve and receive: where to listen
                                  (default 0.0.0.0:69)
    --name <name>                 For receive: the name the board writes. Only
                                  that name is taken.
    --force                       For receive: overwrite the output file
    --crc32 <hex>                 For receive: the CRC-32 the file must have, such
                                  as the one U-Boot's crc32 printed for the range
                                  it sends
    --sha256 <hex>                For receive: the SHA-256 the file must have
    --max-size <bytes>            For receive: the most the file can hold, such
                                  as 512M or 8G (default 4G). A write larger
                                  than this is refused.
    --yes                         For push and serve with no console: confirm
                                  without asking
    --dry-run                     For push and serve with no console: print the
                                  plan and stop
    --verbose                     Print each block, acknowledgment and silence

    A push or a serve with no console reaches a board's recovery mode, which can
    write what it receives. Each shows a plan and asks first. Warning: neither
    is read back. TFTP carries no checksum the board checks, and with no console
    nothing can ask the board what it received.

    serve answers only its one name unless --any-name, refuses every other
    request, and prints each name a board asks for. It ends after one complete
    transfer, or after --linger once that runs out. receive
    takes the first write of its name. It writes <file>.partial and renames it
    to <file> only once the transfer ended whole and agrees with any --crc32 or
    --sha256. A file that disagrees stays under the .partial name.

    serve and receive listen on port 69. On Linux that needs root, or this
    capability on the program, granted again after each install:
    sudo setcap cap_net_bind_service=+ep \"$(command -v pyrographer)\"
    A push needs no privilege.

FASTBOOT OPTIONS (an Android device in fastboot):
    --device <bus>:<address>      Which device, as `list` prints it. Needed only
                                  when more than one is in fastboot.
    --wire-log <file>             Write every command and reply to <file>, stamped,
                                  in hex and ASCII

    --slot active|other|<letter>  For flash: which slot of a partition with slots
                                  (default active). Refused on a partition with
                                  none.
    --product <codename>          For flash: refuse unless the device answers this
                                  product, as in `--product dumpling`.
    --via flashing|oem            For unlock: the command the phone takes.
                                  flashing sends `flashing unlock`, which current
                                  bootloaders take. oem sends `oem unlock`, which
                                  older ones take. Required: pyrographer never
                                  tries one after the other.
    --yes                         For flash: confirm without asking. For unlock:
                                  confirm without typing the device back, taken
                                  only with --device.
    --dry-run                     For flash and unlock: print the plan and stop.

    reboot takes system (the default), bootloader, fastboot or recovery. fastboot
    is fastbootd, the fastboot in Android's userspace. A bootloader that does not
    know a target refuses it, and says so.

    boot takes a boot image (it begins `ANDROID!`) that fits one download, and
    runs it without writing flash. Most bootloaders refuse it while locked.

    flash writes an image to the partition the device names. The plan names the
    partition and its slot, what the file is, what it lays down against what the
    partition holds, and how many downloads it takes. It refuses a zip, a boot
    image aimed at vbmeta and the like, an image larger than its partition, and a
    logical partition. Warning: fastboot reads no partition back. The device's
    OKAY says it took the image, not that the partition holds it.

    unlock erases everything on the phone. It prints the exact command, the lock
    state the phone reports, and a warning, then asks for the device to be typed
    back. The phone asks on its own screen as well. Locking is not offered.

    cmd sends one command as it is, such as `cmd \"oem unlock <code>\"` for a
    maker's unlock code. Warning: this is ungated. It reaches every command the
    actions above gate or leave out, locking included, with no plan and no
    confirmation.

    An Android device has no flash agent: fastboot reads no partition back. The
    block verbs refuse a phone, and the fastboot commands drive it.

SIDELOAD OPTIONS (an Android recovery, at Apply update, Apply from ADB):
    --device <bus>:<address>      Which device, as `list` prints it. Needed only
                                  when more than one is serving ADB.
    --wire-log <file>             Write every message to <file>, stamped, in hex
                                  and ASCII. A whole package is in it.
    --yes                         Confirm without asking.
    --dry-run                     Print the plan and stop.

    The plan names the state the phone connected in, the device it says it is,
    and the device the package names in its own metadata. A package for another
    device is refused before anything is sent. Recovery checks the package's
    signature itself, and reads it twice: once to verify it and once to install
    it. A sideload is not read back. Recovery's own checks are what stand
    behind it.

USBBOOT OPTIONS (Ingenic XBurst boot ROM -> DFU; flash takes them too):
    --stage1 <file>               The DRAM-init stage (the SPL), uploaded first
    --stage1-addr <hex>           Where stage1 loads, e.g. 0x80001000
    --stage1-entry <hex>          Where stage1 starts. By default, 0x800 past
                                  where it loads for a stage1 that starts with a
                                  flash boot header, and where it loads otherwise
    --stage2 <file>               The DFU-capable U-Boot, uploaded after stage1
    --stage2-addr <hex>           Where stage2 loads and runs, e.g. 0x80100000
    --dram-settle-ms <n>          Wait after stage1 for DRAM to come up
                                  (default 2000)

    Supply the stages and their load addresses for your board. usbboot has no
    default addresses. stage1 alone brings up DRAM and stops. The boot ROM is asked which chip it is before anything
    is uploaded, and the answer is printed. On success the board re-enumerates
    as a DFU device, and usbboot watches the board's USB port for it.

    flash takes the same options for a board in its Ingenic boot ROM. It
    bootstraps the board, then writes through the DFU gadget that comes up on
    the same port, and the write gate compares what the boot ROM said about the
    chip. A dry run bootstraps too, and writes nothing to flash.

    The boot ROM runs a stage1 once per power-up. Power the board off and on
    again before another try. The whole sequence is unverified against
    hardware.

console, uboot and uartboot take no --device. Name the serial port with --port,
as for recover. uboot completes the RAM-boot that db or uartboot starts. db loads
a U-Boot into DRAM over USB, and uartboot over the serial port. Either way the
board then answers on its serial port rather than on the bus.

On a board over USB, every device-bound command except db and usbboot needs a
board in loader mode, or in DFU for an Ingenic one. db needs one in maskrom, and
usbboot one in an Ingenic boot ROM. Each of the two brings a board to a usable
mode. chipver also asks an Ingenic boot ROM, and flash given --stage1 bootstraps
one first. fastboot needs an Android device in fastboot, and sideload one in its
recovery's sideload. A disk (--device /dev/sdb) and a vendor flash (--device
ecnt@<port>) are in no mode, and need none.

clone needs both boards named, even when only two are connected. That choice
decides which board is overwritten, so clone does not infer it.

flash, clone, repair-table, repair-param, author-param, author-gpt, write-idb, and
flash-firmware overwrite a board. They read back every window they write, and
that cannot be turned off. Nothing they do can be undone.

flash-firmware writes a Rockchip firmware package (update.img) as one plan. It
reads the whole package first and checks it: the archive's checksum, the loader
the ID block is built from, and every hash the ID block's header records. Then it
writes each partition image into the partition the package's parameter names, a
GPT built from that parameter, and the ID block, last. A board in maskrom takes
`db --loader update.img` first. firmware-info makes the same checks with no
device.

write-idb builds the ID block from a loader container's flash stages, each placed
where the container's own RKNS header says, and writes it at sector 64. It writes
through a loader that claims NEW_IDB, which `capability` reports.

flash refuses a firmware package or a loader container written raw, because
neither boots that way.

repair-table rewrites whichever copy of a GPT is damaged from the intact one: a
damaged or overwritten primary from the backup in the last sector, or a stale,
damaged, or missing backup from the primary. It also restores the protective MBR
in sector 0 where that is gone, and keeps every other byte of the sector. A
sector 0 that holds something else is left alone, and the plan says so.

repair-param does the same for a Rockchip parameter block, which raw NAND keeps
several copies of. An eMMC keeps a single copy, so a damaged one there has no
other copy to rebuild from. Author a fresh table instead. Neither repair authors
a table from nothing.

An image written to a larger card leaves its backup GPT short of the card's end.
repair-table writes one at the end, then rewrites the primary's header sector to
name it.

author-param writes a fresh Rockchip parameter table from a layout you supply. A
layout builds a minimal block. --from-block frames an existing parameter's whole
text, keeping FIRMWARE_VER and the rest.

author-gpt writes a fresh GPT from the same native or mtdparts layout: a
protective MBR, a primary, and a backup at the end of the device. Each
partition's type comes from its type token (esp, linux, swap, jh7110-spl, or a
raw type GUID), and the default is Linux data. A `-` size grows a partition to
the last sector before the backup GPT. The disk GUID and each unique GUID are
synthesized, so authoring the same layout twice yields the same table. To pin a
specific GUID, add a `disk-guid` line or a `uuid=` attribute to the layout. On a
StarFive JH7110 boot disk, author-gpt and repair-table keep the boot ROM's eMMC
fix-up, and the plan says so.

A write names its target in one of two ways, and they are not equally safe. An
<lba> is a number you supply. --partition names a partition in the device's own
table, which records where the partition ends. Only --partition can refuse an
image too big to fit. Either way, the plan names the partitions the write lands
in before anything is written.";

/// A run that did not succeed: a usage error, a core failure, or a finding.
///
/// The CLI is responsible for its own command line, and not for a device. The two
/// are separate variants. A mistyped sector count is therefore never reported as
/// an [`Error::Io`], with the hint for a device that does not answer.
#[derive(Debug)]
enum CliError {
    /// The command line was wrong: an unknown command, a missing or unparsable
    /// argument, or a request this build cannot carry out. Nothing was opened and
    /// nothing was sent.
    Usage(String),

    /// A device or a file failed, as reported by core. Only this variant carries
    /// a [`hint`](Error::hint).
    Core(Error),

    /// The command ran to a conclusion, and what it found is not success.
    ///
    /// Nothing malfunctioned. A `console` watch saw the pattern that means the far
    /// end reported a failure. That is a finding about the board, not a fault in
    /// pyrographer or in the request. It is an error only to a script, because the
    /// process exits non-zero. It prints as a plain sentence, with no `error:`
    /// prefix and no hint after it.
    Finding(String),
}

impl From<Error> for CliError {
    fn from(err: Error) -> Self {
        CliError::Core(err)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CliError::Usage(message) => write!(f, "{message}"),
            CliError::Core(err) => write!(f, "{err}"),
            CliError::Finding(message) => write!(f, "{message}"),
        }
    }
}

/// The result of a subcommand: it ran, or it ended in one of the [`CliError`]
/// variants.
type Run = std::result::Result<(), CliError>;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        // A finding is not a fault: the command worked and the board answered
        // with the thing that was being watched for. It exits non-zero because a
        // script needs it to, and it says only what was seen.
        Err(CliError::Finding(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("error: {err}");
            // Only core diagnoses a device, so only core has a next step to
            // offer. A usage message is its own next step. Core's hint names the
            // action, and the line after it names the command that takes it.
            if let CliError::Core(err) = err {
                if let Some(hint) = err.hint() {
                    eprintln!("\nhint: {hint}");
                }
                if let Some(step) = error_next_step(&err) {
                    eprintln!("{step}");
                }
            }
            ExitCode::FAILURE
        }
    }
}

fn run() -> Run {
    let mut args = pico_args::Arguments::from_env();

    // `--version` and top-level `--help` are answered before the subcommand is
    // read, so they work with nothing after them.
    if args.contains(["-V", "--version"]) {
        println!("pyrographer {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let command = args
        .subcommand()
        .map_err(|e| CliError::Usage(format!("{e}\n\n{SEE_HELP}")))?;

    // `-h`/`--help` anywhere prints the guide -- including `pyrographer flash -h`,
    // which the per-subcommand parsers would otherwise have died on. Stripped here,
    // before dispatch, so it reaches every subcommand the same way.
    if args.contains(["-h", "--help"]) {
        println!("{HELP}");
        return Ok(());
    }

    match command.as_deref() {
        Some("list") => cmd_list(args),
        Some("db") => cmd_db(args),
        Some("usbboot") => cmd_usbboot(args),
        Some("info") => cmd_info(args),
        Some("chipver") => cmd_chipver(args),
        Some("capability") => cmd_capability(args),
        Some("storage") => cmd_storage(args),
        Some("partitions") => cmd_partitions(args),
        Some("dump") => cmd_dump(args),
        Some("flash") => cmd_flash(args),
        Some("verify") => cmd_verify(args),
        Some("reset") => cmd_reset(args),
        Some("clone") => cmd_clone(args),
        Some("repair-table") => cmd_repair_table(args),
        Some("repair-param") => cmd_repair_param(args),
        Some("author-param") => cmd_author_param(args),
        Some("author-gpt") => cmd_author_gpt(args),
        Some("write-idb") => cmd_write_idb(args),
        Some("firmware-info") => cmd_firmware_info(args),
        Some("flash-firmware") => cmd_flash_firmware(args),
        Some("recover") => cmd_recover(args),
        Some("uartboot") => cmd_uartboot(args),
        Some("console") => cmd_console(args),
        Some("uboot") => cmd_uboot(args),
        Some("term") => term::cmd_term(args),
        Some("tftp") => tftp::cmd_tftp(args),
        Some("fastboot") => android::cmd_fastboot(args),
        Some("sideload") => android::cmd_sideload(args),
        Some("help") => {
            println!("{HELP}");
            Ok(())
        }
        // No subcommand. With a clean command line that is a plain help request;
        // but a leading dash-argument (`--device 003:12 info`) makes `subcommand()`
        // stop before the verb, and silently printing help would then swallow
        // everything after it. So a bare invocation prints help, and a non-empty one
        // says the subcommand has to come first.
        None => {
            let left = args.finish();
            if left.is_empty() {
                println!("{HELP}");
                Ok(())
            } else {
                Err(CliError::Usage(format!(
                    "put the subcommand first, before any options: pyrographer <command> \
                     [options]\n\n{SEE_HELP}"
                )))
            }
        }
        Some(other) => Err(CliError::Usage(format!(
            "unknown command '{other}'\n\n{SEE_HELP}"
        ))),
    }
}

/// Where to read what a command takes, printed after a usage error.
///
/// The guide is hundreds of lines. Printed after the error, it would scroll the one
/// line that says what was wrong off the screen.
const SEE_HELP: &str = "Run `pyrographer help` for the commands and what each one takes.";

/// Refuse anything left on the command line that nothing read.
///
/// pico-args returns what it is asked for and leaves the rest unread. Without
/// this check, a stray argument is silently ignored. On a command that overwrites
/// a board, that changes what is written: `flash --partition boot 64 boot.img`
/// would take `64` as the file to write, and never mention `boot.img`.
fn no_more(args: pico_args::Arguments) -> std::result::Result<(), CliError> {
    let left = args.finish();
    if left.is_empty() {
        return Ok(());
    }

    let left: Vec<String> = left
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    Err(CliError::Usage(format!(
        "unexpected arguments: {}\n\n{SEE_HELP}",
        left.join(" ")
    )))
}

fn cmd_list(mut args: pico_args::Arguments) -> Run {
    let blocks_too = args.contains("--blocks");
    no_more(args)?;

    let devices = verbs::list()?;
    if devices.is_empty() {
        println!("No boards found.");
        // Said here and not always: somebody with a card reader plugged in and
        // no board has found nothing, and the answer to what they are looking
        // for is one flag away. Somebody who can see their board does not need
        // to be told about disks.
        if !blocks_too {
            println!("`list --blocks` also lists the disks this machine has.");
        }
    }
    for device in devices {
        println!(
            "{:04x}:{:04x}  {:<12}  bus {} address {}  (bcdUSB {:04x})",
            device.vendor_id,
            device.product_id,
            device.mode.name(),
            device.bus_id,
            device.device_address,
            device.bcd_usb,
        );
    }

    // Behind a flag, and deliberately. A board in maskrom or DFU is on this bus
    // because somebody put it there, and listing it is telling them what they
    // already did. Every disk on the machine is a different matter: the list
    // includes the one this is running from, and printing it beside a board with
    // no distinction is the beginning of the mistake this backend exists to
    // refuse.
    if !blocks_too {
        return Ok(());
    }
    let blocks = blockcli::list()?;
    if blocks.is_empty() {
        println!("\nNo block devices found.");
        return Ok(());
    }
    println!("\nBlock devices:");
    println!("{}", block_lines(&blocks));
    println!(
        "\nA block device is acted on only when it is named: --device <node>.\n\
         `[refused: running system]` cannot be opened at all, and has no override.\n\
         `[read-only: no write]` and `[no write]` still dump, verify and list partitions."
    );
    if blocks.iter().any(|device| device.system_disks_unknown) {
        println!(
            "`[refused: system disks unknown]`: the disks the system runs from could not be \
             determined, so every disk is refused. The root filesystem names no block device \
             pyrographer can follow, as on ZFS, an overlay or a network root."
        );
    }
    Ok(())
}

fn cmd_info(mut args: pico_args::Arguments) -> Run {
    let device = choose_target(device_option(&mut args)?.as_ref())?;
    no_more(args)?;

    print!("{}", device.describe());

    let info = pollster::block_on(async {
        let mut agent = device.open_to_read().await?;
        verbs::info(&mut agent).await
    })?;

    match (&device, &info.chip_id) {
        // The stock loader names its chip in words, and the open printed it whole.
        (Chosen::Ecnt(_), Some(id)) => println!("Flash chip:   {}", String::from_utf8_lossy(id)),
        (_, Some(id)) => {
            println!("Flash ID:     {}", hex(id));
        }
        (_, None) => {}
    }
    println!(
        "Flash size:   {} ({} sectors of {} bytes)",
        human_bytes(info.size_bytes),
        info.size_bytes / u64::from(info.sector_size),
        info.sector_size,
    );
    Ok(())
}

/// Print the device's partition table.
///
/// A device with no table is reported as a normal device, not as a failure. A
/// board holding a raw image, or a blank one, has no table and is not broken. A
/// table that is present and fails its own checksum is a failure, and the error
/// says what failed. An empty list in its place would hide a half-written table
/// from a person about to write to the board again.
fn cmd_partitions(mut args: pico_args::Arguments) -> Run {
    let device = choose_target(device_option(&mut args)?.as_ref())?;
    no_more(args)?;

    print!("{}", device.describe());

    let (table, sector_size) = pollster::block_on(async {
        let mut agent = device.open_to_read().await?;
        let table = verbs::partitions(&mut agent).await?;
        Ok::<_, Error>((table, agent.sector_size()))
    })?;

    let Some(table) = table else {
        println!("\nThis device has no partition table.");
        return Ok(());
    };

    print!("{}", render_partitions(&table, sector_size));
    Ok(())
}

/// Render a partition table for a person deciding what to dump or overwrite.
///
/// The columns are the ones a flashing tool is asked for: a partition's name,
/// where it begins, and how far it runs. A table that marks a partition bootable
/// gains a column saying which, because U-Boot looks there for what to boot. A GPT
/// also records type and instance GUIDs and its other attribute bits. None of
/// those changes what a person does next, so none of them is shown.
fn render_partitions(table: &PartitionTable, sector_size: u32) -> String {
    let mut out = String::new();

    // A table recovered from the backup leads with why: the partitions are good,
    // but the device's primary copy is damaged, and a person reading a table off
    // a board they are about to write to should know that before the list.
    if let Some(recovery) = &table.recovery {
        out.push_str(&format!("\nWarning: {}\n", recovery.describe()));
    }

    // The bootable column is drawn only where a partition carries the mark, so a
    // table without one reads as it always has.
    let marks = table.partitions.iter().any(|partition| partition.bootable);
    let row = |name: &str, first: &str, sectors: &str, size: &str, bootable: &str| {
        let line = if marks {
            format!("  {name:<20} {first:>12} {sectors:>12}  {size:<10}  {bootable}")
        } else {
            format!("  {name:<20} {first:>12} {sectors:>12}  {size}")
        };
        format!("{}\n", line.trim_end())
    };

    out.push_str(&format!(
        "\nPartition table: {} ({} partitions)\n\n{}",
        table.format.name(),
        table.partitions.len(),
        row("NAME", "FIRST LBA", "SECTORS", "SIZE", "BOOTABLE"),
    ));

    for partition in &table.partitions {
        out.push_str(&row(
            &partition.name,
            &partition.first_lba.to_string(),
            &partition.sectors.to_string(),
            &human_bytes(partition.sectors.saturating_mul(u64::from(sector_size))),
            if partition.bootable { "yes" } else { "" },
        ));
    }

    out.push_str(
        "\nA partition can be named instead of an LBA:  --partition <name>\n\
         The table records where each partition ends, so on a write, only a name\n\
         can refuse an image too big to fit in it.\n",
    );
    out
}

/// Ask the loader what SoC it is running on, and print its answer raw.
///
/// The bytes are printed and not decoded. The armed wrong-loader gate compares the
/// reply's length and its pinned bytes, not a decoded shape. The raw bytes are what
/// pins a new SoC, and what the gate itself checks.
///
/// Both hex and ASCII are shown, because either can make a reply legible. A chip
/// identifier that reads as text shows in the ASCII column (an RK3576's reads
/// "6753", byte-reversed). An identifier that does not read as text shows in the
/// hex.
fn cmd_chipver(mut args: pico_args::Arguments) -> Run {
    let device = choose_target(device_option(&mut args)?.as_ref())?;
    let board = device.usb("chipver")?;
    no_more(args)?;

    print!("{}", device.describe());

    // An Ingenic board's chip is asked of its boot ROM, before any bootstrap. The
    // DFU gadget a bootstrap brings up can be asked nothing about it.
    if board.vendor == discovery::Vendor::Ingenic && board.mode == Mode::BootRom {
        let identity = pollster::block_on(async {
            let mut transport = UsbTransport::open(board).await?;
            verbs::ingenic_identify(&mut transport).await
        })?;
        print!("{}", render_identity(&identity));
        println!("The boot ROM took no upload, and still takes a bootstrap.");
        return Ok(());
    }

    let version = pollster::block_on(async {
        let mut agent = device.open().await?;
        verbs::chip_version(&mut agent).await
    })?;

    println!("Chip version: {} bytes", version.len());
    println!("  hex         {}", hex(&version));
    println!("  ascii       {}", ascii(&version));
    Ok(())
}

/// Ask the loader what it says it can do, and print the flags it set.
///
/// The flags are the device's own account of itself, which is a separate question
/// from what pyrographer implements. They are printed as the loader's claims, and
/// nothing is gated on them. Nothing here writes.
fn cmd_capability(mut args: pico_args::Arguments) -> Run {
    let device = choose_target(device_option(&mut args)?.as_ref())?;
    no_more(args)?;

    print!("{}", device.describe());

    let capability = pollster::block_on(async {
        let mut agent = device.open().await?;
        verbs::capability(&mut agent).await
    })?;

    let Some(capability) = capability else {
        println!("\nThis device does not answer a capability query.");
        return Ok(());
    };

    println!("Capability:   {}", hex(capability.raw()));

    let flags = [
        ("direct LBA", capability.direct_lba()),
        ("vendor storage", capability.vendor_storage()),
        ("first 4M access", capability.first_4m_access()),
        ("read LBA", capability.read_lba()),
        ("read COM log", capability.read_com_log()),
        ("read IDB config", capability.read_idb_config()),
        ("read secure mode", capability.read_secure_mode()),
        ("new IDB", capability.new_idb()),
        ("switch storage", capability.switch_storage()),
    ];
    for (name, set) in flags {
        println!("  {} {name}", if set { "yes" } else { " no" });
    }

    // A flag the table cannot name is a finding, not noise: the loader set a bit
    // pyrographer has no account of, and saying so is more use than hiding it.
    let unnamed = capability.unnamed_bits();
    if unnamed.iter().any(|byte| *byte != 0) {
        println!(
            "\nThis loader set bits pyrographer has no name for: {}",
            hex(&unnamed)
        );
    }
    Ok(())
}

/// Ask which storage medium the loader is currently addressing.
///
/// Every LBA the other verbs take is an offset into this medium. On a board with
/// more than one medium populated, the answer says which one a sector number
/// addresses. `--switch` points the loader at another one and confirms it. No
/// flash is written either way.
fn cmd_storage(mut args: pico_args::Arguments) -> Run {
    // Parsed before a device is chosen, so a name that is not a medium is a usage
    // problem and nothing is opened.
    let switch = match args.opt_value_from_str::<_, String>("--switch") {
        Ok(Some(name)) => Some(StorageMedium::parse(&name).ok_or_else(|| {
            CliError::Usage(format!(
                "--switch: '{name}' is not a storage medium. Name one of emmc, sd, sd1, nand, \
                 spi-nor, spi-nand, mtd-nand, mtd-spi-nand, mtd-spi-nor, sata, pcie, ufs, ram, or \
                 give its index"
            ))
        })?),
        Ok(None) => None,
        Err(e) => return Err(CliError::Usage(format!("--switch names a medium: {e}"))),
    };
    let device = choose_target(device_option(&mut args)?.as_ref())?;
    device.usb("storage")?;
    no_more(args)?;

    print!("{}", device.describe());

    if let Some(medium) = switch {
        let answered = pollster::block_on(async {
            let mut agent = device.open().await?;
            verbs::switch_storage(&mut agent, medium).await
        })?;
        println!(
            "Storage:      {}, confirmed by the loader\n\n\
             Sector numbers now name places on the {}. A write plan made from here on says \
             so.",
            answered.name(),
            answered.name()
        );
        return Ok(());
    }

    let medium = pollster::block_on(async {
        let mut agent = device.open().await?;
        verbs::storage_medium(&mut agent).await
    })?;

    match medium {
        Some(StorageMedium::Unknown(index)) => println!(
            "Storage:      index {index}, which pyrographer has no name for\n\n\
             The loader answered, and the answer is outside the table taken from the\n\
             reference tools. The index is what it reported."
        ),
        Some(medium) => println!("Storage:      {}", medium.name()),
        None => println!("\nThis device addresses no single storage medium."),
    }
    Ok(())
}

/// Render bytes as spaced hex.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Render bytes as printable ASCII, standing in a dot for everything else.
///
/// It prints one character per byte, so it does not align column for column with
/// the hex line printed before it. It exists only to be read against that hex.
fn ascii(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        })
        .collect()
}

/// Where a verb acts: a place a person worked out, or a place the device names.
///
/// The two are not equally safe. An LBA is arithmetic a person did, and nothing
/// can check it. A name is resolved against the device's own table, which records
/// where the partition ends as well as where it begins. A name is therefore the
/// only form that can refuse an image too big to fit.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// A raw logical block address.
    Lba(u64),
    /// A partition, by the name the device's table gives it.
    Partition(String),
}

/// Read a `--partition` option, if there is one.
///
/// It must be read before the positional arguments. pico-args takes free
/// arguments from the front of whatever is left, so an option still in the vector
/// would be read as a free argument.
fn partition_option(
    args: &mut pico_args::Arguments,
) -> std::result::Result<Option<String>, CliError> {
    args.opt_value_from_str("--partition")
        .map_err(|e| CliError::Usage(format!("--partition names a partition: {e}")))
}

/// Where `dump` reads from: an LBA and a count, or a partition, whose own extent
/// is both.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DumpTarget {
    /// A raw range: a first sector and how many.
    Range { lba: u64, sectors: u64 },
    /// A partition. It takes no sector count, because the device's table already
    /// records one.
    Partition(String),
}

/// What `dump` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct DumpArgs {
    target: DumpTarget,
    path: String,
}

/// Read `dump`'s arguments.
///
/// With `--partition`, the command takes neither an LBA nor a sector count. The
/// device's table records both, and a count a person restates is a count they can
/// get wrong.
///
/// A missing or unparsable argument is a usage error only. The command line is
/// wrong, no device has been opened, and no file has been created.
fn parse_dump(args: &mut pico_args::Arguments) -> std::result::Result<DumpArgs, CliError> {
    let target = match partition_option(args)? {
        Some(name) => DumpTarget::Partition(name),
        None => {
            let lba = args
                .free_from_str()
                .map_err(|e| CliError::Usage(format!("dump needs an LBA to start at: {e}")))?;
            let sectors = args
                .free_from_str()
                .map_err(|e| CliError::Usage(format!("dump needs a sector count: {e}")))?;
            DumpTarget::Range { lba, sectors }
        }
    };

    let path = args
        .free_from_str()
        .map_err(|e| CliError::Usage(format!("dump needs a file to write: {e}")))?;

    Ok(DumpArgs { target, path })
}

fn cmd_dump(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let force = args.contains("--force");
    let DumpArgs { target, path } = parse_dump(&mut args)?;
    no_more(args)?;

    // The host's files are guarded as carefully as the board's flash. An existing
    // file is refused before a device is opened, unless `--force` says overwrite,
    // and the read goes to `<file>.partial` until it is whole. A dump that fails
    // leaves `<file>` as it was, even with `--force`, and keeps what it read under
    // the partial name: from a failing eMMC, the sectors that did come back can be
    // the only copy there is.
    landing::check(&path, force)?;

    let device = choose_target(selector.as_ref())?;
    let mut render = ProgressRenderer::new("Reading", "Read");
    // The token is here so the seam is honest: the GUI flips it from a button, and
    // here nothing does. Ctrl-C ends the process outright.
    let cancel = Cancel::new();

    let fill = pollster::block_on(async {
        let mut agent = device.open_to_read().await?;

        let (lba, sectors) = match &target {
            DumpTarget::Range { lba, sectors } => {
                // A DFU board addresses named regions, not a device-wide LBA, so a
                // raw range names nothing it can serve. Refused before the file is
                // created, pointing at the form that works.
                if !agent.caps().can_address_raw_lba {
                    return Err(raw_lba_unsupported("dump"));
                }
                (*lba, *sectors)
            }
            DumpTarget::Partition(name) => {
                // Resolved against the device's own table, and then said out
                // loud: a person who named the wrong partition should see the
                // range before the read runs, not work it out from the file
                // afterwards.
                let partition = verbs::find_partition(&mut agent, name).await?;
                println!(
                    "Partition:    {} (LBA {}, {} sectors, {})",
                    partition.name,
                    partition.first_lba,
                    partition.sectors,
                    // Saturating: the sector count came off the device, and a
                    // table that named a partition running to the end of the
                    // 64-bit address space would overflow a byte count. The read
                    // itself is bounded by the flash's geometry; only this
                    // rendering of it could be made to panic.
                    human_bytes(
                        partition
                            .sectors
                            .saturating_mul(u64::from(agent.sector_size()))
                    ),
                );
                (partition.first_lba, partition.sectors)
            }
        };

        // A range past the end would read the whole device first and fail at its
        // last window, hours in. The device knows its size, so it is asked now.
        verbs::check_read_range(&mut agent, lba, sectors).await?;

        // The image seam is async, because the browser's file APIs are. Core ships
        // the adapter that presents a blocking writer across it, so the CLI hands
        // over a file that lands whole and nothing else changes.
        let mut out = SyncWriter::new(Landing::at(&path));

        let outcome = verbs::dump(
            &mut agent,
            lba,
            sectors,
            &mut out,
            &mut |event| render.render(event),
            &cancel,
        )
        .await;

        match outcome {
            // No flush here: `dump` commits the sink before it returns, because a
            // browser's writable stream holds bytes until it is told not to and a
            // dump that returned before they landed would report a file that is
            // not there.
            Ok(fill) => Ok((fill, out.into_inner().land()?)),
            Err(error) => {
                // What was read stays under the partial name, and the chosen
                // name is untouched. Said, so a truncated read is never mistaken
                // for the dump.
                if let Some(partial) = out.into_inner().kept() {
                    eprintln!(
                        "Warning: the dump did not finish. What was read is in {partial}, and \
                         {path} was left as it was."
                    );
                }
                Err(error)
            }
        }
    })?;
    let (fill, digest) = fill;

    println!("Wrote {path}");
    println!("SHA-256:      {}", hex_lower(&digest));
    report_fill(&fill);
    Ok(())
}

/// Bytes as lowercase hex with no separator, as `sha256sum` prints a digest.
fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What `flash` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct FlashArgs {
    /// Where the image lands: an LBA, or a partition the device names.
    target: Target,
    path: String,
    /// Which board, when more than one is connected.
    device: Option<DeviceSelector>,
    /// Skip the confirmation prompt. A script passes it, and so does a person
    /// with no terminal to be asked on.
    yes: bool,
    /// Produce the plan and stop. The dry run is the write's own code path,
    /// ended a step early.
    dry_run: bool,
    /// The SoC the caller says this board is, for the wrong-loader gate.
    /// Parsed up front, so a name with no pinned reply fails before a device
    /// is opened.
    soc: Option<Soc>,
    /// The stages to bootstrap an Ingenic boot-ROM board with before the write,
    /// where `--stage1` was given.
    bootstrap: Option<UsbBootArgs>,
    /// How each block reaches a bootloader prompt's RAM, where `--via` named one.
    via: Option<Via>,
    /// Where to copy what the write overwrites before it starts, where `--backup`
    /// named a file.
    backup: Option<String>,
}

/// How each block of a write reaches the RAM of a board driven at its bootloader
/// prompt, as `--via` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    /// By `loady`, over the console. The default.
    Console,
    /// By the board's own `tftpboot`, from this machine, with the board's address
    /// where `--board-ip` named one.
    Pull { board: Option<IpAddr> },
}

/// Read `--via` and `--board-ip`, the route a write to a bootloader prompt takes.
fn via_option(args: &mut pico_args::Arguments) -> std::result::Result<Option<Via>, CliError> {
    let via: Option<String> = args
        .opt_value_from_str("--via")
        .map_err(|e| CliError::Usage(format!("--via names a route, console or pull: {e}")))?;
    let board: Option<IpAddr> = args.opt_value_from_str("--board-ip").map_err(|e| {
        CliError::Usage(format!(
            "--board-ip takes the board's address, like 192.168.0.1: {e}"
        ))
    })?;
    match (via.as_deref(), board) {
        (None, None) => Ok(None),
        (None | Some("pull"), board) => Ok(Some(Via::Pull { board })),
        (Some("console"), None) => Ok(Some(Via::Console)),
        (Some("console"), Some(_)) => Err(CliError::Usage(
            "--board-ip is for --via pull, where the board fetches each block over the network"
                .to_string(),
        )),
        (Some(other), _) => Err(CliError::Usage(format!(
            "--via takes console or pull, and {other:?} is neither"
        ))),
    }
}

/// Read `flash`'s target, its file, and its flags.
///
/// It takes no sector count, for the same reason `verify` takes none. The file's
/// length is how much is written, and a length a person restates is a length
/// they can get wrong.
fn parse_flash(args: &mut pico_args::Arguments) -> std::result::Result<FlashArgs, CliError> {
    // The flags come out first. pico-args reads free arguments off the front of
    // what is left, so a flag still sitting in the vector would be read as the
    // LBA -- and an LBA that failed to parse is a better outcome than one that
    // did not.
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let device = device_option(args)?;
    let soc = soc_option(args)?;
    let bootstrap = match args.opt_value_from_str::<_, String>("--stage1") {
        Ok(Some(stage1)) => Some(usbboot_rest(stage1, args)?),
        Ok(None) => None,
        Err(e) => return Err(CliError::Usage(format!("--stage1 names a file: {e}"))),
    };
    let via = via_option(args)?;
    let backup = args
        .opt_value_from_str::<_, String>("--backup")
        .map_err(|e| CliError::Usage(format!("--backup names a file: {e}")))?;

    let target = match partition_option(args)? {
        Some(name) => Target::Partition(name),
        None => Target::Lba(
            args.free_from_str()
                .map_err(|e| CliError::Usage(format!("flash needs an LBA to write at: {e}")))?,
        ),
    };

    let path = args
        .free_from_str()
        .map_err(|e| CliError::Usage(format!("flash needs a file to write: {e}")))?;

    Ok(FlashArgs {
        target,
        path,
        device,
        yes,
        dry_run,
        soc,
        bootstrap,
        via,
        backup,
    })
}

/// Which ending `reset` asks the board for, defaulting to the plain reboot.
///
/// It is parsed the way `--soc` is. Core owns the names, and a name that is not
/// one of them is a usage error rather than a device fault. The refusal lists
/// the names there are. A `reset` with no `--mode` reboots the board.
fn reset_mode_option(args: &mut pico_args::Arguments) -> std::result::Result<ResetMode, CliError> {
    match args.opt_value_from_str::<_, String>("--mode") {
        Ok(Some(name)) => {
            ResetMode::parse(&name).map_err(|e| CliError::Usage(format!("--mode: {e}")))
        }
        Ok(None) => Ok(ResetMode::default()),
        Err(e) => Err(CliError::Usage(format!("--mode names a reset mode: {e}"))),
    }
}

/// Read `--soc <name>`, the SoC a write is gated against, if it was given.
///
/// It is parsed here rather than at the plan. A name with no pinned chipver reply
/// gives the gate nothing to compare against. It is therefore refused before any
/// device is opened, and the refusal lists the pinned names.
fn soc_option(args: &mut pico_args::Arguments) -> std::result::Result<Option<Soc>, CliError> {
    match args.opt_value_from_str::<_, String>("--soc") {
        // A name with no pinned reply is a usage problem -- the person named a SoC
        // the gate cannot compare against -- not a device fault, so it is classed
        // `Usage`, not `Core`.
        Ok(Some(name)) => Soc::parse(&name)
            .map(Some)
            .map_err(|e| CliError::Usage(format!("--soc: {e}. {RUN_CHIPVER}"))),
        Ok(None) => Ok(None),
        Err(e) => Err(CliError::Usage(format!(
            "--soc takes the board's SoC, like rk3576: {e}"
        ))),
    }
}

fn cmd_flash(mut args: pico_args::Arguments) -> Run {
    let FlashArgs {
        target,
        path,
        device: selector,
        yes,
        dry_run,
        soc,
        bootstrap,
        via,
        backup,
    } = parse_flash(&mut args)?;
    no_more(args)?;

    // A file a tool unpacks first, written raw, is refused before a device is
    // chosen. `flash` makes the same refusal on the image's first bytes.
    let head = refuse_packed_image(&path)?;

    // A backup never overwrites a file. It is what puts the flash back if the
    // write was the wrong one, so a name already taken is refused before the
    // device is chosen, `.partial` included.
    if let Some(backup) = &backup {
        for existing in [backup.clone(), format!("{backup}.partial")] {
            if std::path::Path::new(&existing).exists() {
                return Err(CliError::Usage(format!(
                    "{existing} already exists, and a backup never overwrites a file. Name \
                     another"
                )));
            }
        }
    }

    let file = File::open(&path).map_err(|e| Error::Io(format!("cannot open {path}: {e}")))?;
    let image_bytes = file
        .metadata()
        .map_err(|e| Error::Io(format!("cannot measure {path}: {e}")))?
        .len();
    let mut image = SyncReader::new(BufReader::new(file));

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    if via.is_some() && !matches!(device, Chosen::Ecnt(_)) {
        return Err(CliError::Usage(format!(
            "--via chooses how each block reaches the RAM of a board driven at its bootloader \
             prompt, and {} is not one. Drop --via",
            device.selector_form()
        )));
    }

    // A board in its Ingenic boot ROM has no flash to write. Given the stages, it
    // is bootstrapped here, and the write goes to the DFU gadget that comes up on
    // its port, carrying what the boot ROM said about the chip to the gate. A dry
    // run bootstraps too, which puts a loader in the board's RAM and writes
    // nothing to its flash.
    let (device, identity) = match (device, bootstrap) {
        (Chosen::Usb(board), Some(stages)) => {
            let (gadget, identity) = bootstrap_for_write(&board, stages)?;
            (gadget, Some(identity))
        }
        (Chosen::Block(disk), Some(_)) => {
            return Err(CliError::Usage(format!(
                "--stage1 bootstraps an Ingenic board in its boot ROM before the write, and `{}` \
                 is a block device",
                disk.node
            )));
        }
        (Chosen::Ecnt(port), Some(_)) => {
            return Err(CliError::Usage(format!(
                "--stage1 bootstraps an Ingenic board in its boot ROM before the write, and \
                 ecnt@{port} is a bootloader prompt"
            )));
        }
        (device, None) => (device, None),
    };

    let mut render = ProgressRenderer::new("Writing", "Wrote");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;
        if let (Some(identity), FlashAgent::Dfu(dfu)) = (identity, &mut agent) {
            dfu.carry_identity(identity);
        }
        if let (Some(Via::Pull { board }), FlashAgent::UBoot(uboot)) = (via, &mut agent) {
            eprintln!(
                "Proving the network route: the board fetches {} bytes from this machine by \
                 tftpboot.",
                pyrographer_core::uboot::agent::PROBE_BYTES
            );
            uboot
                .route_by_pull(UdpTransport::new(), PullRoute { board })
                .await?;
        }

        // The plan first, always. It asks the device and sends nothing that
        // changes it, so this much happens whether or not anybody says yes.
        //
        // The two ways of aiming a write differ in what they can check, and not
        // in what they are gated on: both produce a plan, both need it confirmed,
        // and both read back every window. What naming a partition buys is that
        // core can refuse an image too big for it -- which the LBA form cannot
        // do, because an LBA does not know where anything ends.
        let mut plan = match &target {
            Target::Lba(lba) => {
                // As in `dump` and `verify`: a DFU board serves a named region,
                // not a raw LBA. Core's plan refuses it too, and this refusal
                // names the flag that works.
                if !agent.caps().can_address_raw_lba {
                    return Err(raw_lba_unsupported("flash").into());
                }
                verbs::plan_write(&mut agent, *lba, image_bytes, soc).await?
            }
            Target::Partition(name) => {
                verbs::plan_write_partition(&mut agent, name, image_bytes, soc).await?
            }
        };
        // A bootloader image aimed at a sector its BootROM does not read is said
        // on the plan, where the person deciding reads it.
        plan.note_placement(&agent, &head);
        // The gate, asked rather than tripped over. It refuses the same write on
        // the same answer a moment later, so asking somebody to confirm one
        // first would be asking them to agree to something that was never going
        // to happen. They have already read the plan, and the plan carries the
        // comparison this refuses on.
        let refused = verbs::plan_refusal(&agent, &plan);
        let plan_text = render_plan(&device, &path, &plan, backup.as_deref());
        if !agreed(&plan_text, refused, dry_run, yes, || confirmed(yes))? {
            return Ok(());
        }

        // `confirm` consumes the plan, so the value that unlocks the write is
        // the one the person just read. Core cannot be reached any other way.
        let write = plan.confirm();
        if let Some(backup) = &backup {
            back_up(&mut agent, &write, backup, &cancel).await?;
        }
        verbs::flash(
            &mut agent,
            write,
            &mut image,
            &mut |event| render.render(event),
            &cancel,
        )
        .await?;

        println!("Wrote {path} and read every window of it back.");
        if let Some(backup) = &backup {
            let at = match &target {
                Target::Lba(lba) => lba.to_string(),
                Target::Partition(name) => format!("--partition {name}"),
            };
            let soc = soc
                .map(|soc| format!(" --soc {}", soc.name()))
                .unwrap_or_default();
            println!(
                "To put back what was there: pyrographer flash --device {}{soc} {at} {backup}",
                device.selector_form()
            );
        }
        Ok::<(), CliError>(())
    })?;

    Ok(())
}

/// Copy what a confirmed write overwrites to `path`, before the write starts.
///
/// The copy lands as dump's does: under `<path>.partial`, renamed over `<path>`
/// only once whole, with its SHA-256 printed. A copy that fails leaves the flash
/// untouched, because the write has not started, and says so.
async fn back_up<T: Transport>(
    agent: &mut FlashAgent<T>,
    write: &ConfirmedWrite,
    path: &str,
    cancel: &Cancel,
) -> std::result::Result<(), CliError> {
    let mut out = SyncWriter::new(Landing::at(path));
    let mut render = ProgressRenderer::new("Backing up", "Backed up");
    let outcome = verbs::back_up(
        agent,
        write,
        &mut out,
        &mut |event| render.render(event),
        cancel,
    )
    .await;
    let fill = match outcome {
        Ok(fill) => fill,
        Err(error) => {
            // The error says that nothing was written. This says where the part of
            // the copy that was read is.
            if let Some(partial) = out.into_inner().kept() {
                eprintln!("Warning: the backup did not finish. What was read is in {partial}.");
            }
            return Err(error.into());
        }
    };
    let digest = out
        .into_inner()
        .land()
        .map_err(|error| Error::BackupFailed(Box::new(error)))?;
    println!("Backed up what the write overwrites to {path}");
    println!("SHA-256:      {}", hex_lower(&digest));
    report_fill(&fill);
    Ok(())
}

/// How many partitions a plan lists before it stops naming them one by one.
///
/// A `clone` overwrites the whole device, so its plan lists every partition on
/// the board, and an Android layout can run to thirty. The cap keeps the plan
/// screen readable. The line that replaces the rest says how many were dropped,
/// because a list that stopped silently would read as a shorter list.
const PARTITIONS_LISTED: usize = 12;

/// Render what a planned write lands in.
///
/// The plan reads the partition table to print this `touches` line. "LBA 16384,
/// 8192 sectors" is arithmetic, and a person cannot check it against anything they
/// know. "The whole of `uboot`" is a fact about their board, and they can check
/// it. This line is how a person catches a write aimed at the wrong place. A
/// flashing tool without a table cannot print it.
///
/// Under each partition the plan read, a second line says what it holds now:
/// "now holds an ext4 filesystem". That is what the write destroys, where the
/// first line says only where it lands. A write that begins outside every
/// partition, on a format the plan recognized there, leads with core's sentence
/// for it: "sectors 64-8063 lie outside every partition, and hold a Rockchip ID
/// block (RKNS)". That is the bootloader the write replaces.
///
/// It also states what it does not know. A device with no table, and a device
/// whose table is damaged, both still get a planned write, and the plan says so
/// plainly. An empty list of partitions would read as "this write touches
/// nothing", on a board where it can touch everything.
///
/// Every stretch of the range outside the partitions gets a line too, up to
/// [`PARTITIONS_LISTED`] of them. A write that runs out of a partition into a gap is
/// then not read as a write that ends with the partition.
fn render_touches(touches: &Touches, unpartitioned: &[Unpartitioned]) -> String {
    let mut lines: Vec<String> = unpartitioned
        .iter()
        .take(PARTITIONS_LISTED)
        .map(Unpartitioned::describe)
        .collect();
    let dropped = unpartitioned.len().saturating_sub(PARTITIONS_LISTED);
    if dropped > 0 {
        lines.push(format!("... and {dropped} more stretches outside them"));
    }
    lines.extend(match touches {
        Touches::NoTable => {
            vec!["nothing that can be named: this device has no partition table".to_string()]
        }

        Touches::UnreadableTable { format, detail } => vec![
            format!("unknown: the {format} on this device is damaged,"),
            "so the plan cannot name what these sectors hold:".to_string(),
            detail.clone(),
        ],

        // The sentence above already says the sectors lie outside every partition.
        Touches::Partitions(overlaps) if overlaps.is_empty() && !unpartitioned.is_empty() => {
            Vec::new()
        }
        Touches::Partitions(overlaps) if overlaps.is_empty() => {
            vec!["no partition: these sectors lie outside every one of them".to_string()]
        }

        Touches::Partitions(overlaps) => {
            let mut lines = Vec::new();
            for overlap in overlaps.iter().take(PARTITIONS_LISTED) {
                let extent = if overlap.is_whole() {
                    format!("the whole of it ({} sectors)", overlap.total)
                } else {
                    format!("{} of its {} sectors", overlap.covered, overlap.total)
                };
                lines.push(format!("{:<16} {extent}", overlap.name));
                if let Some(holds) = &overlap.holds {
                    lines.push(format!("{:<16} now {}", "", holds.describe()));
                }
            }

            if let Some(dropped) = overlaps.len().checked_sub(PARTITIONS_LISTED)
                && dropped > 0
            {
                lines.push(format!("... and {dropped} more"));
            }
            lines
        }
    });

    // The first line carries the label, and the rest line up under its value.
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| match index {
            0 => format!("  touches      {line}\n"),
            _ => format!("               {line}\n"),
        })
        .collect()
}

/// [`render_touches`] for a write's plan, followed by what the write does to a FIT
/// it covers, as [`WritePlan::describe_fit`] says it.
///
/// `render_touches` always prints at least one line, so the FIT's sentences follow
/// as continuation lines under the same label.
fn render_write_touches(plan: &WritePlan) -> String {
    let mut rendered = render_touches(&plan.touches, &plan.unpartitioned);
    for sentence in plan.describe_fit().unwrap_or_default() {
        rendered.push_str(&format!("               {sentence}\n"));
    }
    // The names above came from the copy that survived, which can be the older one.
    if let Some(recovery) = &plan.recovery {
        rendered.push_str(&format!(
            "               Warning: {}\n",
            recovery.describe()
        ));
    }
    rendered
}

/// Render a [`WritePlan`] for a person about to decide whether to allow it.
///
/// It shows what a person needs to see that this is not the write they meant,
/// before the write runs:
///
/// - Which board
/// - Which loader is running on it
/// - Where the bytes land
/// - Which of the board's partitions they land in, and how much of each
///
/// The loader's answer is shown raw, because the raw bytes are what the gate
/// compares. The refusal turns on the reply's length and the bytes pinned for the
/// named SoC, not on a decoded shape. A decoded reading would show a person
/// something other than what is checked. The verdict is the next line of the
/// plan, from [`verbs::plan_refusal`], the same function the write enforces.
fn render_plan(device: &Chosen, path: &str, plan: &WritePlan, backup: Option<&str>) -> String {
    let sector_size = u64::from(plan.flash.sector_size);
    let last_lba = (plan.lba + plan.sectors).saturating_sub(1);
    let first_byte = plan.lba * sector_size;
    let last_byte = ((plan.lba + plan.sectors) * sector_size).saturating_sub(1);
    let total = plan.image_bytes + plan.padding_bytes;

    let padding = match (plan.padding_bytes, plan.pad_byte) {
        (0, _) => String::new(),
        (bytes, 0) => format!(
            ", padded with {} to {}",
            human_bytes(bytes),
            human_bytes(total)
        ),
        (bytes, pad) => format!(
            ", padded with {} of {pad:#04x} to {}",
            human_bytes(bytes),
            human_bytes(total)
        ),
    };

    format!(
        "\n\
         This will overwrite {} of {}.\n\
         \n  \
         image        {path}\n               \
         {}{padding}\n  \
         LBA range    {} through {last_lba} ({} sectors)\n  \
         byte range   {first_byte} through {last_byte}\n\
         {}  \
         {:<12} {} ({} sectors of {sector_size} bytes)\n\
         {}\
         {}\
         \n\
         {}\
         {}\n\
         {}\
         {}\
         {}\
         Nothing here can be undone.\n",
        human_bytes(total),
        device.subject(),
        human_bytes(plan.image_bytes),
        plan.lba,
        plan.sectors,
        render_write_touches(plan),
        device.medium_word(),
        human_bytes(plan.flash.size_bytes),
        plan.flash.size_bytes / sector_size,
        render_medium("medium", &plan.medium),
        device.render_gate(&plan.soc, &plan.chip_version),
        plan.hardware()
            .map(|sentence| format!("{sentence}\n"))
            .unwrap_or_default(),
        plan.read_back.describe(),
        route_line(plan),
        backup_line(plan, backup),
        misplaced_line(plan),
    )
}

/// The plan's caution for a bootloader image aimed at a sector its BootROM does
/// not read, in core's words, or nothing.
fn misplaced_line(plan: &WritePlan) -> String {
    plan.misplaced
        .as_ref()
        .map(|misplaced| format!("Warning: {}\n", misplaced.describe()))
        .unwrap_or_default()
}

/// The plan's sentence about the copy `--backup` makes, or nothing.
fn backup_line(plan: &WritePlan, backup: Option<&str>) -> String {
    backup
        .map(|backup| {
            format!(
                "The {} sectors it overwrites are copied to {backup} before the write starts.\n",
                plan.sectors
            )
        })
        .unwrap_or_default()
}

/// The plan's route sentence on a line of its own, where the backend has more than
/// one way to carry a window, or nothing.
fn route_line(plan: &WritePlan) -> String {
    plan.route
        .as_deref()
        .map(|route| format!("{route}\n"))
        .unwrap_or_default()
}

impl Chosen {
    /// What the plan says is about to be overwritten, in the sentence that
    /// names it.
    fn subject(&self) -> String {
        match self {
            Chosen::Usb(device) => {
                format!(
                    "flash on {:04x}:{:04x}",
                    device.vendor_id, device.product_id
                )
            }
            // A disk is not flash, whatever it is made of, and calling it that
            // would be the one line of the plan a person reads to check they are
            // pointed at the right thing.
            Chosen::Block(device) => device.node.clone(),
            Chosen::Ecnt(port) => format!("the vendor flash behind {port}"),
        }
    }

    /// Refuse a `--soc` that this device has no use for.
    ///
    /// `--soc` arms the wrong-loader gate, and a block device has no loader to
    /// gate on. The flag is refused rather than ignored. The plan renders no SoC
    /// line for a block device, so a person who passed `--soc` would see no sign
    /// of it. They could then read the write as gated on the SoC, and it is not.
    /// The refusal tells them so.
    fn reject_soc(&self, soc: Option<Soc>) -> std::result::Result<(), CliError> {
        match (self, soc) {
            (Chosen::Block(device), Some(soc)) => Err(CliError::Usage(format!(
                "--soc {} gates a write on the answer a loader gives, and `{}` is a block \
                 device with no loader on it to ask. This write is guarded instead by the \
                 kernel's exclusive open, and no disk the running system rests on can be \
                 opened. Drop --soc.",
                soc.name(),
                device.node
            ))),
            (Chosen::Ecnt(port), Some(soc)) => Err(CliError::Usage(format!(
                "--soc {} gates a write on the answer a loader gives, and ecnt@{port} runs the \
                 board's own loader. This write is gated instead on the medium: the part the \
                 banner names, and both of the vendor's tables, read again before the first \
                 block. Drop --soc.",
                soc.name()
            ))),
            _ => Ok(()),
        }
    }

    /// The device named as fully as it can be, for a plan that has to tell two
    /// devices apart.
    ///
    /// A clone with its source and destination swapped overwrites the board it
    /// was meant to copy. Two lines that look alike stop a person catching that.
    /// This is therefore the long form, with everything that distinguishes one
    /// device from another of the same kind.
    fn coordinates(&self) -> String {
        match self {
            Chosen::Usb(device) => format!(
                "{:04x}:{:04x} on bus {} address {}",
                device.vendor_id, device.product_id, device.bus_id, device.device_address
            ),
            Chosen::Block(device) => {
                let about: Vec<String> = device
                    .model
                    .iter()
                    .cloned()
                    .chain(
                        device
                            .serial
                            .iter()
                            .map(|serial| format!("serial {serial}")),
                    )
                    .collect();
                if about.is_empty() {
                    device.node.clone()
                } else {
                    format!("{} ({})", device.node, about.join(", "))
                }
            }
            Chosen::Ecnt(port) => format!("the stock loader's vendor flash on {port}"),
        }
    }

    /// The device spelled the way `--device` takes it.
    ///
    /// It is the one identifier a person is asked to type. It uses the CLI's own
    /// spelling rather than a form invented for the prompt. The two spellings are
    /// `003:12` for a board and `/dev/sdb` for a disk, and the leading slash
    /// separates them.
    fn selector_form(&self) -> String {
        match self {
            Chosen::Usb(device) => format!("{}:{}", device.bus_id, device.device_address),
            Chosen::Block(device) => device.node.clone(),
            Chosen::Ecnt(port) => format!("ecnt@{port}"),
        }
    }

    /// The device alone, where the sentence around it already says what part of
    /// it is being written.
    fn subject_short(&self) -> String {
        match self {
            Chosen::Usb(device) => {
                format!("{:04x}:{:04x}", device.vendor_id, device.product_id)
            }
            Chosen::Block(device) => device.node.clone(),
            Chosen::Ecnt(port) => format!("ecnt@{port}"),
        }
    }

    /// The label on the geometry line: what the sectors belong to.
    fn medium_word(&self) -> &'static str {
        match self {
            Chosen::Usb(_) | Chosen::Ecnt(_) => "flash",
            Chosen::Block(_) => "device",
        }
    }

    /// The gate's own lines of the plan.
    ///
    /// The wrong-loader gate compares a loader's answer against pinned bytes. On
    /// a board, those two lines are the evidence and the verdict. A block device
    /// has no loader, so there is no answer to print. The USB form would print
    /// *the write will be refused until a SoC is named*. That is false for this
    /// backend, and would teach a person to distrust the line.
    ///
    /// The block form prints what does guard this write. The disks the running
    /// system rests on are refused outright, and the kernel has granted this
    /// device exclusively. That grant exists before any plan does, because
    /// [`crate::blockcli::open`] produced the agent.
    fn render_gate(&self, soc: &Option<Soc>, chip_version: &[u8]) -> String {
        match self {
            Chosen::Usb(_) => format!(
                "  loader says  {}  \"{}\"\n  named SoC    {}\n",
                hex(chip_version),
                ascii(chip_version),
                render_gate(soc, chip_version)
            ),
            Chosen::Block(device) => format!(
                "  held         exclusively by this command. The kernel granted `{}` with \
                 nothing else\n               holding it. No disk the running system rests on \
                 can be opened.\n",
                device.name
            ),
            // The medium's identity stands where a loader's answer would. The
            // write reads both tables again before its first block, and refuses
            // one that changed since this plan.
            Chosen::Ecnt(_) => format!(
                "  medium       {}\n  gated        on the medium. The write reads both tables \
                 again before its first\n               block, and refuses one that changed \
                 since this plan.\n",
                String::from_utf8_lossy(chip_version)
            ),
        }
    }
}

/// Render the wrong-loader gate's line of the plan: the SoC the write was
/// planned for, and whether the loader's answer matches it.
///
/// It is the verdict a person reads next to the evidence. It uses the same
/// comparison the write enforces (see [`verbs::plan_refusal`]). It takes the two
/// gate fields rather than a plan, so a plain write's plan and a table write's
/// plan render it the same way.
fn render_gate(soc: &Option<Soc>, chip_version: &[u8]) -> String {
    match soc {
        Some(soc) if soc.matches(chip_version) => {
            format!("{}: the loader's answer matches", soc.name())
        }
        Some(soc) => format!(
            "{}: the loader's answer does not match, so the write will be refused",
            soc.name()
        ),
        None => "none: the write will be refused until a SoC is named (--soc)".to_string(),
    }
}

/// Ask whether to go ahead, unless `yes` already answered.
///
/// This function is the CLI's whole implementation of explicit gating. Core
/// never reads stdin, because it cannot know whether anyone is there. Consent is
/// therefore a value the CLI produces and passes in, and this is where it is
/// produced.
///
/// With no terminal to ask on and no `--yes`, the CLI refuses rather than
/// assumes. A pipe is not agreement to a write.
fn confirmed(yes: bool) -> std::result::Result<bool, CliError> {
    confirmed_that(yes, NO_TERMINAL_FOR_WRITE)
}

/// Show a write's plan, and settle whether it goes ahead.
///
/// Every gated write ends its plan here, in one order: the plan, then a refusal
/// the gate would make, then the dry run's end, then the person. `refused` is the
/// answer of the function the write itself enforces.
///
/// **A dry run is given the gate's answer too.** It is the write's own path ended
/// early, so a write that would be refused is refused: the refusal is printed and
/// the process exits with a failure. A clean plan and a success would tell a
/// script that the write would go ahead. A write that is not refused ends its dry
/// run in success, with nothing written.
fn agreed(
    plan: &str,
    refused: Option<Error>,
    dry_run: bool,
    yes: bool,
    ask: impl FnOnce() -> std::result::Result<bool, CliError>,
) -> std::result::Result<bool, CliError> {
    let asking = !dry_run && !yes && refused.is_none();
    show_plan(plan, asking);
    if dry_run {
        println!(
            "Dry run: nothing was written.{}",
            if refused.is_some() {
                " This write would be refused."
            } else {
                ""
            }
        );
    }
    if let Some(refused) = refused {
        return Err(refused.into());
    }
    if dry_run {
        return Ok(false);
    }
    if !ask()? {
        println!("Nothing was written.");
        return Ok(false);
    }
    Ok(true)
}

/// Print a plan where the person who is about to be asked will read it.
///
/// The plan goes to stdout, where a script or a file takes it. The question goes to
/// stderr. With stdout sent to a file, a person would be asked to agree to a plan
/// they cannot see, so it is shown beside the question as well.
fn show_plan(plan: &str, asking: bool) {
    print!("{plan}");
    let _ = std::io::stdout().flush();
    if asking && !std::io::stdout().is_terminal() && std::io::stderr().is_terminal() {
        eprint!("{plan}");
    }
}

/// What to say when a write needs an answer and there is no terminal to ask on.
const NO_TERMINAL_FOR_WRITE: &str = "this command overwrites flash and needs confirmation, but no terminal is attached. Pass \
     --yes to confirm the write, or --dry-run to print the plan only.";

/// The same message for a boot override, which overwrites nothing and says so.
const NO_TERMINAL_FOR_BOOT: &str = "this command changes the board's boot order for one boot and needs confirmation, but no \
     terminal is attached. It overwrites nothing. Pass --yes to confirm the change, or --dry-run \
     to print the plan only.";

/// The same message for a reboot of a running Linux by SysRq.
const NO_TERMINAL_FOR_SYSRQ: &str = "this command reboots the Linux on the board by SysRq and needs confirmation, but no \
     terminal is attached. Programs on the board are not stopped first. Pass --yes to confirm the \
     reboot, or --dry-run to print what it would send.";

/// Ask, unless `yes` already answered.
///
/// `no_terminal` is what a non-interactive run is told. It differs per caller
/// because what is agreed to differs: a flash overwrites a board, and a boot
/// override changes volatile RAM for one boot. A person who sees a prompt describe
/// the wrong act learns to stop reading prompts.
fn confirmed_that(yes: bool, no_terminal: &str) -> std::result::Result<bool, CliError> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliError::Usage(no_terminal.to_string()));
    }

    eprint!("Proceed? [y/N] ");
    let _ = std::io::stderr().flush();

    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| Error::Io(format!("cannot read the answer: {e}")))?;

    Ok(is_yes(&answer))
}

/// Whether an answer to `[y/N]` is a yes. Only an explicit one is. Everything else,
/// including an empty line and a closed stdin, is a no.
fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Whether what was typed names `expected`, the destination as `--device` spells it.
///
/// It is exact, and not case-folded: a device node is case-sensitive and a bus
/// coordinate has no case to fold. Only the surrounding whitespace a terminal adds
/// is forgiven.
fn names_destination(typed: &str, expected: &str) -> bool {
    typed.trim() == expected
}

/// Ask for the destination to be typed back, unless `yes` already answered.
///
/// It is the heavier of the two confirmations, and `clone` uses it. A `flash` has
/// one device, and a `[y/N]` against a plan naming it is a real act of agreement.
/// A clone has two devices. Its worst mistake is the source and the destination
/// swapped. Careful reading does not catch that, because both boards are real and
/// both halves of the plan are true.
///
/// A keystroke agrees to whichever plan is on the screen. Typing `003:12` agrees
/// to one device, and a person who has the two swapped types the wrong one. The
/// window's clone gate confirms the same way, for the same reason.
///
/// `--yes` still answers it. A person automating a clone has already spelled both
/// devices out on the command line, which is the typed coordinate by another
/// route.
fn confirmed_by_typing(yes: bool, destination: &Chosen) -> std::result::Result<bool, CliError> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliError::Usage(NO_TERMINAL_FOR_CLONE.to_string()));
    }

    let expected = destination.selector_form();
    eprint!("Type the destination ({expected}) to confirm, or anything else to stop: ");
    let _ = std::io::stderr().flush();

    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| Error::Io(format!("cannot read the answer: {e}")))?;

    Ok(names_destination(&answer, &expected))
}

/// What a non-interactive `clone` is told. It differs from what a `flash` is
/// told, because a clone involves two devices and overwrites one of them.
const NO_TERMINAL_FOR_CLONE: &str = "this command overwrites the destination device with the source and needs confirmation, \
     but no terminal is attached. Pass --yes to confirm the clone, or --dry-run to print the \
     plan only.";

/// What `clone` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct CloneArgs {
    from: DeviceSelector,
    to: DeviceSelector,
    yes: bool,
    dry_run: bool,
    /// The SoC the *destination* is, for the wrong-loader gate: the destination
    /// is the board that gets written.
    soc: Option<Soc>,
}

/// Read `clone`'s two devices and its flags.
///
/// Both devices must be named, and neither is inferred. Even with exactly two
/// boards connected, no guess is safe. The difference between the two is which
/// one is overwritten, and a tool that picks for the person picks wrong half the
/// time.
fn parse_clone(args: &mut pico_args::Arguments) -> std::result::Result<CloneArgs, CliError> {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let soc = soc_option(args)?;

    let from: DeviceSelector = args.value_from_str("--from").map_err(|e| {
        CliError::Usage(format!(
            "clone needs --from <bus>:<address>, the board to copy: {e}"
        ))
    })?;
    let to: DeviceSelector = args.value_from_str("--to").map_err(|e| {
        CliError::Usage(format!(
            "clone needs --to <bus>:<address>, the board to overwrite: {e}"
        ))
    })?;

    if from == to {
        return Err(CliError::Usage(format!(
            "--from and --to are both {from}. A board cannot be cloned onto itself"
        )));
    }

    Ok(CloneArgs {
        from,
        to,
        yes,
        dry_run,
        soc,
    })
}

fn cmd_clone(mut args: pico_args::Arguments) -> Run {
    let CloneArgs {
        from,
        to,
        yes,
        dry_run,
        soc,
    } = parse_clone(&mut args)?;
    no_more(args)?;

    let source = choose_target(Some(&from))?;
    let destination = choose_target(Some(&to))?;
    // The destination's, because the destination is what gets written and the
    // gate is about what is running on it. A block source under a board
    // destination is an ordinary gated write.
    destination.reject_soc(soc)?;

    let mut render = ProgressRenderer::new("Cloning", "Cloned");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut src = source.open_to_read().await?;
        let mut dst = destination.open().await?;

        // A clone spans a whole device by raw LBA on both sides, so a board that
        // reaches its flash only by named region (a DFU board) can be neither.
        // Refused before the plan, so neither board is touched.
        if !src.caps().can_address_raw_lba || !dst.caps().can_address_raw_lba {
            return Err(clone_raw_lba_unsupported().into());
        }

        // Both devices are asked, neither is changed. The source is only ever
        // read, so nothing about a clone can hurt the board being copied.
        let plan = verbs::plan_clone(&mut src, &mut dst, soc).await?;
        // The destination's gate, because the destination is what gets written, and
        // whether the source's reads can be trusted across the whole copy. Asked
        // before anybody is asked to confirm, for the reason `flash` asks.
        let refused = verbs::clone_refusal(&dst, &plan);
        let plan_text = render_clone_plan(&source, &destination, &plan);
        if !agreed(&plan_text, refused, dry_run, yes, || {
            confirmed_by_typing(yes, &destination)
        })? {
            return Ok(());
        }

        let fill = verbs::clone(
            &mut src,
            &mut dst,
            plan.confirm(),
            &mut |event| render.render(event),
            &cancel,
        )
        .await?;

        println!("Cloned, and read every window of it back.");
        // The fill is the *source's*, read a window at a time as it was copied.
        // A clone across a silent read failure wrote that fill onto the
        // destination, so surfacing it here is surfacing what the destination now
        // holds -- the same warning a dump gets, on the board just written.
        report_fill(&fill);
        Ok::<(), CliError>(())
    })?;

    Ok(())
}

/// Render a [`ClonePlan`] for a person about to allow one board to overwrite
/// another.
///
/// It spells out both ends. The mistake it exists to catch is the costliest one:
/// the source and the destination swapped, which overwrites the board the person
/// meant to copy.
fn render_clone_plan(source: &Chosen, destination: &Chosen, plan: &ClonePlan) -> String {
    let write = &plan.destination;
    let sector_size = u64::from(write.flash.sector_size);
    let last_lba = (write.lba + write.sectors).saturating_sub(1);

    format!(
        "\n\
         This will overwrite the whole of {}.\n\
         \n  \
         source       {}\n               \
         --from {}\n               \
         {} ({} sectors of {} bytes)\n\
         {}  \
         destination  {}\n               \
         --to {}\n               \
         {} ({} sectors of {sector_size} bytes)\n\
         {}  \
         LBA range    {} through {last_lba} ({} sectors)\n\
         {}\
         {}\
         \n\
         The source is only read. {}\n\
         {}\
         Nothing here can be undone.\n",
        destination.coordinates(),
        source.coordinates(),
        // The spelling each device was named by, on both halves. It is what the
        // confirmation asks to be typed back, and a coordinate a person is asked
        // for and never shown is one they have to go and look up -- which is how
        // a confirmation turns into a copy from the wrong line.
        source.selector_form(),
        human_bytes(plan.source.size_bytes),
        plan.source.size_bytes / u64::from(plan.source.sector_size),
        plan.source.sector_size,
        // Which medium each end is on, in its own loader's words, under the
        // geometry it qualifies. A SPI NOR copied onto an eMMC runs without an
        // error, so this is where a person sees it.
        render_medium("", &plan.source_medium),
        destination.coordinates(),
        destination.selector_form(),
        human_bytes(write.flash.size_bytes),
        write.flash.size_bytes / sector_size,
        render_medium("", &write.medium),
        write.lba,
        write.sectors,
        // The destination's, because the destination is what gets overwritten --
        // and a clone overwrites all of it, so this is every partition the
        // device has. That is a long list on an Android layout, and it is the
        // right list: it is what the clone destroys.
        render_write_touches(write),
        // The destination's gate too, for the same reason.
        destination.render_gate(&write.soc, &write.chip_version),
        // And the destination's read-back, in the backend's own words, because
        // the destination is what is read back.
        write.read_back.describe(),
        route_line(write),
    )
}

/// What `repair-table` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct RepairArgs {
    /// Which board, when more than one is connected.
    device: Option<DeviceSelector>,
    /// Skip the confirmation prompt.
    yes: bool,
    /// Produce the plan and stop.
    dry_run: bool,
    /// The SoC the board is, for the wrong-loader gate. A repair writes flash, so
    /// it is gated exactly as `flash` is.
    soc: Option<Soc>,
}

/// Read the flags `repair-table` and `repair-param` share.
///
/// It takes no target and no file. A repair rewrites a damaged copy of the table
/// from an intact copy on the same device, so the device is all it acts on.
fn parse_repair_table(
    args: &mut pico_args::Arguments,
) -> std::result::Result<RepairArgs, CliError> {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let device = device_option(args)?;
    let soc = soc_option(args)?;

    Ok(RepairArgs {
        device,
        yes,
        dry_run,
        soc,
    })
}

fn cmd_repair_table(mut args: pico_args::Arguments) -> Run {
    let RepairArgs {
        device: selector,
        yes,
        dry_run,
        soc,
    } = parse_repair_table(&mut args)?;
    no_more(args)?;

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    let mut render = ProgressRenderer::new("Repairing", "Repaired");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;
        // The plan first, always. It reads the device -- both GPT copies among the
        // rest -- and sends nothing that changes it. A device with nothing to
        // repair (a healthy primary, or no GPT at all) is refused here, before
        // anybody is asked to confirm anything.
        let plan = verbs::plan_repair_table(&mut agent, soc).await?;
        execute_table_write(
            &mut agent,
            &device,
            plan,
            dry_run,
            yes,
            &mut render,
            &cancel,
        )
        .await
    })?;

    Ok(())
}

fn cmd_repair_param(mut args: pico_args::Arguments) -> Run {
    let RepairArgs {
        device: selector,
        yes,
        dry_run,
        soc,
    } = parse_repair_table(&mut args)?;
    no_more(args)?;

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    let mut render = ProgressRenderer::new("Repairing", "Repaired");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;
        // The parameter's copies are scanned; a damaged one with an intact sibling
        // is repairable, and a lone eMMC copy gone bad is not -- refused here,
        // before anyone confirms.
        let plan = verbs::plan_repair_param(&mut agent, soc).await?;
        execute_table_write(
            &mut agent,
            &device,
            plan,
            dry_run,
            yes,
            &mut render,
            &cancel,
        )
        .await
    })?;

    Ok(())
}

/// Show, gate, confirm and run a planned table write through the one
/// [`SegmentedPlan`] path.
///
/// It serves every table write: a repair or an authoring, of a GPT or a
/// parameter block. Each is the same four steps:
///
/// 1. The plan, already made by the caller and passed in
/// 2. The gate, asked before anyone is prompted
/// 3. The confirmation
/// 4. The write, which reads back every window
///
/// Sharing the steps here keeps a repair and an authoring from drifting apart in
/// how they gate and what they print.
async fn execute_table_write(
    agent: &mut FlashAgent<UsbTransport>,
    device: &Chosen,
    plan: SegmentedPlan,
    dry_run: bool,
    yes: bool,
    render: &mut ProgressRenderer,
    cancel: &Cancel,
) -> std::result::Result<(), CliError> {
    // A table write is a write, gated on the same loader match.
    let refused = verbs::segmented_refusal(agent, &plan);
    let plan_text = render_segmented_plan(device, &plan);
    if !agreed(&plan_text, refused, dry_run, yes, || confirmed(yes))? {
        return Ok(());
    }

    // The closing line, worked out before `confirm` consumes the plan.
    let closing = closing_line(&plan);
    verbs::write_table(
        agent,
        plan.confirm(),
        &mut |event| render.render(event),
        cancel,
    )
    .await?;

    println!("{closing}");
    Ok(())
}

/// The line printed once a table write has finished, naming what it did.
fn closing_line(plan: &SegmentedPlan) -> String {
    let format = plan.format.name();
    let copies = plan.segments.len();
    // A GPT repair's segments are not all copies: one can be a header sector, and
    // one the protective MBR.
    let whats: Vec<&str> = plan.segments.iter().map(|s| s.what.as_str()).collect();
    match &plan.action {
        TableAction::Repair { .. } if copies == 1 => {
            format!(
                "Rewrote {} and read every window of it back.",
                plan.segments[0].what
            )
        }
        TableAction::Repair { .. } if plan.format == TableFormat::Gpt => {
            format!(
                "Rewrote each of these, and read every window back:\n  {}",
                whats.join("\n  ")
            )
        }
        TableAction::Repair { .. } => {
            format!("Rewrote {copies} {format} copies and read every window back.")
        }
        TableAction::Author => {
            let plural = if copies == 1 { "copy" } else { "copies" };
            format!(
                "Authored the {format} table across {copies} {plural} and read every window back."
            )
        }
    }
}

/// Render one labeled, indented column of the plan: a label, then its lines. The
/// first line follows the label, and the rest are indented to align with it.
fn render_column(label: &str, lines: &[String]) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| match index {
            0 => format!("  {label:<11}  {line}\n"),
            _ => format!("               {line}\n"),
        })
        .collect()
}

/// Render the plan's line naming the medium the loader is addressing, under
/// `label`, or nothing where nothing was asked.
///
/// rockusb addresses one medium at a time, and on a board with an eMMC and a SPI
/// NOR the loader chooses which. Every sector number in the plan is on the medium
/// this names. The sentence is core's, [`verbs::MediumAnswer::describe`], so the
/// window says it in the same words.
fn render_medium(label: &str, answer: &MediumAnswer) -> String {
    answer
        .describe()
        .map(|said| render_column(label, &[said]))
        .unwrap_or_default()
}

/// Render a list of partitions for a plan, as names and lengths.
///
/// The list is capped the way [`render_touches`] caps the partitions a write
/// lands in, with the same "and N more".
fn render_partition_lines(partitions: &[Partition]) -> Vec<String> {
    if partitions.is_empty() {
        return vec!["(none: the table names no partitions)".to_string()];
    }

    let mut lines: Vec<String> = partitions
        .iter()
        .take(PARTITIONS_LISTED)
        .map(|partition| {
            let mark = if partition.bootable { ", bootable" } else { "" };
            format!("{:<16} {} sectors{mark}", partition.name, partition.sectors)
        })
        .collect();
    if let Some(dropped) = partitions.len().checked_sub(PARTITIONS_LISTED)
        && dropped > 0
    {
        lines.push(format!("... and {dropped} more"));
    }
    lines
}

/// Render a [`SegmentedPlan`], a repair or an authoring, for a person about to
/// allow it.
///
/// A table write is a write, so this shows what a write's plan shows:
///
/// - Which board, and which loader is running on it
/// - The size and sector count of the flash the table is written to
/// - The read-back note
/// - The wrong-loader verdict
///
/// It also shows what is particular to a table write. That is whether it repairs
/// or authors, the segments it lays down and where, and the partitions the
/// resulting table holds. A person recognizes the table by its partitions. Where
/// the disk carries the JH7110 boot ROM's eMMC fix-up, it says the write keeps it.
/// It warns where the device's partitions were read from a backup GPT, and where a
/// repair leaves sector 0 without a protective MBR.
fn render_segmented_plan(device: &Chosen, plan: &SegmentedPlan) -> String {
    let sector_size = u64::from(plan.flash.sector_size);
    let format = plan.format.name();

    let (verb, seg_label, part_label, head_end, footer_lead) = match &plan.action {
        TableAction::Repair { source, leaves } => (
            "repair",
            "rewriting",
            "restores",
            format!(",\nfrom {source}.\n"),
            format!("{leaves} "),
        ),
        TableAction::Author => (
            "author",
            "writing",
            "partitions",
            ".\n".to_string(),
            String::new(),
        ),
    };

    // Each segment as its "what" line and an "at LBA" line beneath it.
    let seg_lines: Vec<String> = plan
        .segments
        .iter()
        .flat_map(|segment| {
            let sectors = (segment.bytes.len() as u64).div_ceil(sector_size);
            let last = (segment.lba + sectors).saturating_sub(1);
            let mut lines = vec![
                segment.what.clone(),
                format!(
                    "LBA {} through {last} ({sectors} sectors of {sector_size} bytes)",
                    segment.lba
                ),
            ];
            // A table's own sectors are normally in no partition. Where the table the
            // device has now says otherwise, the write destroys part of one.
            if let Touches::Partitions(overlaps) = &segment.touches {
                lines.extend(overlaps.iter().map(|overlap| {
                    format!(
                        "over {} of the {} sectors of partition '{}', as the device is now",
                        overlap.covered, overlap.total, overlap.name
                    )
                }));
            }
            lines
        })
        .collect();

    let keeps = plan
        .describe_boot_fixup()
        .map(|said| render_column("keeps", &[said]))
        .unwrap_or_default();
    // The backup the partitions were read from, and a sector 0 the repair does not
    // fix, are both cautions: the write goes ahead on either.
    let cautions: Vec<String> = [plan.describe_recovery(), plan.describe_sector_zero()]
        .into_iter()
        .flatten()
        .collect();
    let warning = render_column("warning", &cautions);

    format!(
        "\n\
         This will {verb} the {format} table on {}{head_end}\n\
         {}{}{warning}{keeps}  \
         {:<12} {} ({} sectors of {sector_size} bytes)\n\
         {}\
         {}\
         \n\
         {footer_lead}{}\n\
         Nothing here can be undone.\n",
        device.subject_short(),
        render_column(seg_label, &seg_lines),
        render_column(part_label, &render_partition_lines(&plan.partitions)),
        device.medium_word(),
        human_bytes(plan.flash.size_bytes),
        plan.flash.size_bytes / sector_size,
        render_medium("medium", &plan.medium),
        device.render_gate(&plan.soc, &plan.chip_version),
        plan.read_back.describe(),
    )
}

/// Where the partition layout an `author-param` reads comes from.
#[derive(Debug, PartialEq, Eq)]
enum AuthorSource {
    /// A native-format layout file: `name first_lba sectors [type]` lines.
    Layout(String),
    /// A file holding a Rockchip partition list, or the parameter file around one.
    Mtdparts(String),
    /// A file of an existing parameter's whole text, framed verbatim, keys and all.
    Block(String),
}

/// What `author-param` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct AuthorParamArgs {
    device: Option<DeviceSelector>,
    yes: bool,
    dry_run: bool,
    soc: Option<Soc>,
    medium: ParamMedium,
    source: AuthorSource,
}

/// Read `author-param`'s flags: the medium, the layout source, and the write gate.
fn parse_author_param(
    args: &mut pico_args::Arguments,
) -> std::result::Result<AuthorParamArgs, CliError> {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let device = device_option(args)?;
    let soc = soc_option(args)?;

    let medium =
        match args
            .opt_value_from_str::<_, String>("--medium")
            .map_err(|e| CliError::Usage(format!("author-param needs --medium emmc|nand: {e}")))?
        {
            Some(value) => match value.as_str() {
                "emmc" => ParamMedium::Emmc,
                "nand" => ParamMedium::Nand,
                other => {
                    return Err(CliError::Usage(format!(
                        "--medium is emmc or nand, not '{other}'"
                    )));
                }
            },
            None => return Err(CliError::Usage(
                "author-param needs --medium emmc|nand: it decides where the copies go and, for a \
                 layout, what its offsets count from"
                    .to_string(),
            )),
        };

    // Exactly one source, so a person cannot half-say which table to write.
    let layout = args
        .opt_value_from_str::<_, String>("--layout")
        .map_err(|e| CliError::Usage(format!("--layout takes a file: {e}")))?;
    let mtdparts = args
        .opt_value_from_str::<_, String>("--mtdparts")
        .map_err(|e| CliError::Usage(format!("--mtdparts takes a file: {e}")))?;
    let block = args
        .opt_value_from_str::<_, String>("--from-block")
        .map_err(|e| CliError::Usage(format!("--from-block takes a file: {e}")))?;

    let source =
        match (layout, mtdparts, block) {
            (Some(path), None, None) => AuthorSource::Layout(path),
            (None, Some(path), None) => AuthorSource::Mtdparts(path),
            (None, None, Some(path)) => AuthorSource::Block(path),
            (None, None, None) => return Err(CliError::Usage(
                "author-param needs a layout: --layout <file> (native format), --mtdparts <file> \
                 (a board's mtdparts= line), or --from-block <file> (an existing parameter's whole \
                 text)"
                    .to_string(),
            )),
            _ => {
                return Err(CliError::Usage(
                    "author-param takes exactly one of --layout, --mtdparts, or --from-block"
                        .to_string(),
                ));
            }
        };

    Ok(AuthorParamArgs {
        device,
        yes,
        dry_run,
        soc,
        medium,
        source,
    })
}

fn cmd_author_param(mut args: pico_args::Arguments) -> Run {
    let AuthorParamArgs {
        device: selector,
        yes,
        dry_run,
        soc,
        medium,
        source,
    } = parse_author_param(&mut args)?;
    no_more(args)?;

    let read = |path: &str| -> Result<String> {
        std::fs::read_to_string(path).map_err(|e| Error::Io(format!("cannot read {path}: {e}")))
    };

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    let mut render = ProgressRenderer::new("Writing", "Wrote");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;

        // The layout front-ends resolve `-` and validate against the geometry, so
        // the device's own sector count is read first. `plan_author_param` reads it
        // again -- an idempotent read command -- which keeps the plan a pure
        // function of one survey.
        let flash = agent.info().await?;
        let flash_sectors = flash.size_bytes / u64::from(flash.sector_size);

        // A layout is parsed here; text is handed to the verb whole. Building the
        // plan borrows from these, so they outlive the call.
        let layout;
        let text;
        let param_source = match &source {
            AuthorSource::Layout(path) => {
                layout = Layout::parse_native(&read(path)?, flash_sectors)?;
                ParamAuthorSource::Layout(&layout)
            }
            AuthorSource::Mtdparts(path) => {
                layout = Layout::parse_mtdparts(
                    &read(path)?,
                    ListTarget::Parameter {
                        base_lba: medium.base_lba(),
                    },
                    flash_sectors,
                )?;
                ParamAuthorSource::Layout(&layout)
            }
            AuthorSource::Block(path) => {
                text = read(path)?;
                ParamAuthorSource::Text(&text)
            }
        };

        let plan = verbs::plan_author_param(&mut agent, param_source, medium, soc).await?;
        execute_table_write(
            &mut agent,
            &device,
            plan,
            dry_run,
            yes,
            &mut render,
            &cancel,
        )
        .await
    })?;

    Ok(())
}

/// Where the partition layout an `author-gpt` reads comes from.
///
/// The native format or a Rockchip partition list, the two absolute-LBA layout
/// front-ends. A GPT is not framed from parameter text, so it takes no
/// `--from-block`. A GPT has no medium base, so an `mtdparts` list is resolved at
/// base zero, and its offsets are the absolute sectors a GPT addresses. A whole
/// parameter file is read only where it says `TYPE: GPT`, which states that.
#[derive(Debug, PartialEq, Eq)]
enum GptSource {
    /// A native-format layout file, with its optional types and GUID overrides.
    Layout(String),
    /// A file holding a Rockchip partition list, resolved as absolute LBAs.
    Mtdparts(String),
}

/// What `author-gpt` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct AuthorGptArgs {
    device: Option<DeviceSelector>,
    yes: bool,
    dry_run: bool,
    soc: Option<Soc>,
    source: GptSource,
}

/// Read `author-gpt`'s flags: the layout source and the write gate.
///
/// Unlike `author-param`, it takes no `--medium` (a GPT is absolute) and no
/// `--from-block` (a GPT is not built from parameter text).
fn parse_author_gpt(
    args: &mut pico_args::Arguments,
) -> std::result::Result<AuthorGptArgs, CliError> {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let device = device_option(args)?;
    let soc = soc_option(args)?;

    // Exactly one source, so a person cannot half-say which table to write.
    let layout = args
        .opt_value_from_str::<_, String>("--layout")
        .map_err(|e| CliError::Usage(format!("--layout takes a file: {e}")))?;
    let mtdparts = args
        .opt_value_from_str::<_, String>("--mtdparts")
        .map_err(|e| CliError::Usage(format!("--mtdparts takes a file: {e}")))?;

    let source =
        match (layout, mtdparts) {
            (Some(path), None) => GptSource::Layout(path),
            (None, Some(path)) => GptSource::Mtdparts(path),
            (None, None) => return Err(CliError::Usage(
                "author-gpt needs a layout: --layout <file> (native format, with types and GUID \
                 overrides) or --mtdparts <file> (a board's mtdparts= line)"
                    .to_string(),
            )),
            (Some(_), Some(_)) => {
                return Err(CliError::Usage(
                    "author-gpt takes exactly one of --layout or --mtdparts".to_string(),
                ));
            }
        };

    Ok(AuthorGptArgs {
        device,
        yes,
        dry_run,
        soc,
        source,
    })
}

fn cmd_author_gpt(mut args: pico_args::Arguments) -> Run {
    let AuthorGptArgs {
        device: selector,
        yes,
        dry_run,
        soc,
        source,
    } = parse_author_gpt(&mut args)?;
    no_more(args)?;

    let read = |path: &str| -> Result<String> {
        std::fs::read_to_string(path).map_err(|e| Error::Io(format!("cannot read {path}: {e}")))
    };

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    let mut render = ProgressRenderer::new("Writing", "Wrote");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;

        // The layout front-ends resolve `-` and validate against the geometry, so the
        // device's own sector count is read first. `plan_author_gpt` reads it again --
        // an idempotent read command -- keeping the plan a pure function of one survey.
        let flash = agent.info().await?;
        let flash_sectors = flash.size_bytes / u64::from(flash.sector_size);

        // A GPT is absolute, so an mtdparts list is resolved at base zero: its offsets
        // are the sectors a GPT addresses from, with no eMMC reserved-region base a
        // parameter would count from. A parameter file has to say TYPE: GPT for that
        // to hold, and the reader refuses one that does not. A growing partition
        // stops short of the backup.
        let grow_end =
            pyrographer_core::codec::gpt::grow_end(flash_sectors, flash.sector_size as usize)?;
        let layout = match &source {
            GptSource::Layout(path) => {
                Layout::parse_native_growing_to(&read(path)?, flash_sectors, grow_end)?
            }
            GptSource::Mtdparts(path) => {
                Layout::parse_mtdparts(&read(path)?, ListTarget::Gpt { grow_end }, flash_sectors)?
            }
        };

        let plan = verbs::plan_author_gpt(&mut agent, &layout, soc).await?;
        execute_table_write(
            &mut agent,
            &device,
            plan,
            dry_run,
            yes,
            &mut render,
            &cancel,
        )
        .await
    })?;

    Ok(())
}

/// Read a loader container from `path`, or the loader inside a firmware package.
///
/// A firmware package carries the loader it was built with, so `db` and `write-idb`
/// take the package itself and nobody extracts the loader by hand. Core reads only
/// the package's header and its loader, because a package is gigabytes.
fn read_loader(path: &str) -> std::result::Result<rkboot::LoaderImage, CliError> {
    let file = File::open(path).map_err(|e| Error::Io(format!("cannot open {path}: {e}")))?;
    let file_bytes = file
        .metadata()
        .map_err(|e| Error::Io(format!("cannot measure {path}: {e}")))?
        .len();
    let mut image = SyncReader::new(BufReader::new(file));
    let found = pollster::block_on(firmware::read_loader(&mut image, file_bytes))?;
    if found.in_package {
        println!("Using the loader inside the firmware package {path}.");
    }
    Ok(found.loader)
}

/// Say what a loader file claims to be for, before anything is opened.
///
/// A container names the SoC it was built for, and printing it turns "which of
/// these six loaders is the RK3576 one" from a guess into a thing a person can
/// read. It also says whether it is signed, which a secure-boot BootROM cares
/// about. A file that claims nothing, bare stage blobs, says so rather than
/// staying silent, because silence would read as a check that passed.
fn print_loader_claim(loader: &rkboot::LoaderImage) {
    match loader.chip {
        Some(_) => println!(
            "This loader's chip field holds {}.{}",
            loader_claim(loader.chip),
            loader
                .sign_flag
                .map(|flag| format!(" {}", rkboot::describe_sign_flag(flag)))
                .unwrap_or_default()
        ),
        None => println!(
            "These are bare stage files, which carry no container and so name no SoC. \
             Nothing checks which board they are for."
        ),
    }
}

/// A loader container's claim about its SoC, as a plan or a report prints it.
fn loader_claim(chip: Option<[u8; 4]>) -> String {
    match chip {
        Some(chip) => {
            let claim = match pyrographer_core::soc::by_container_chip(&chip) {
                Some(named) => named.name().to_string(),
                None => "no pinned SoC".to_string(),
            };
            format!("{} \"{}\" ({claim})", hex(&chip), ascii(&chip))
        }
        None => "nothing: bare stage files carry no container".to_string(),
    }
}

/// Refuse a file a tool unpacks before it is written, before a device is chosen,
/// and hand back the first bytes it was judged by.
///
/// Core's [`verbs::image_refusal`] judges the file's first bytes, and `flash`
/// makes the same refusal on the image it is given. Asked here first, the person
/// is told what to do with what they picked. A Rockchip container gets the
/// command that writes it. A compressed or archived file gets the refusal alone,
/// which already names what to run on it.
///
/// The bytes go on to [`WritePlan::note_placement`], which reads the bootloader
/// an image begins with.
fn refuse_packed_image(path: &str) -> std::result::Result<Vec<u8>, CliError> {
    let mut head = Vec::with_capacity(verbs::IMAGE_HEAD_LEN);
    File::open(path)
        .and_then(|file| {
            file.take(verbs::IMAGE_HEAD_LEN as u64)
                .read_to_end(&mut head)
        })
        .map_err(|e| Error::Io(format!("cannot read {path}: {e}")))?;
    let Some(refusal) = verbs::image_refusal(&head) else {
        return Ok(head);
    };
    let next = match rkfw::identify(&head) {
        Some(rkfw::Container::Package) => {
            " Run `pyrographer flash-firmware <file>` to write a firmware package."
        }
        Some(rkfw::Container::Archive) => {
            " A bare archive is the inner layer of an update.img. Run `pyrographer \
             flash-firmware` on the package it came from."
        }
        Some(rkfw::Container::Loader) => {
            " Run `pyrographer write-idb --loader <file>` to write its ID block, or \
             `pyrographer db --loader <file>` to upload it to a board in maskrom."
        }
        None => "",
    };
    Err(CliError::Usage(format!("{refusal}.{next}")))
}

/// Read and check the firmware package at `path`: the one forward pass, with its
/// progress on the terminal.
///
/// The whole file is read before a device is chosen, so a damaged or incomplete
/// download is refused with nothing opened.
fn read_firmware(path: &str) -> std::result::Result<Package, CliError> {
    let file = File::open(path).map_err(|e| Error::Io(format!("cannot open {path}: {e}")))?;
    let file_bytes = file
        .metadata()
        .map_err(|e| Error::Io(format!("cannot measure {path}: {e}")))?
        .len();
    let mut image = SyncReader::new(BufReader::new(file));
    let mut render = ProgressRenderer::new("Checking", "Checked");
    let cancel = Cancel::new();
    Ok(pollster::block_on(firmware::read(
        &mut image,
        file_bytes,
        &mut |event| render.render(event),
        &cancel,
    ))?)
}

/// Read and check a firmware package, and report what it holds. No device.
fn cmd_firmware_info(mut args: pico_args::Arguments) -> Run {
    let path: String = args.free_from_str().map_err(|e| {
        CliError::Usage(format!(
            "firmware-info needs a firmware package to read: {e}"
        ))
    })?;
    no_more(args)?;

    let package = read_firmware(&path)?;
    print!("{}", render_package(&path, &package));
    Ok(())
}

/// The size `firmware-info` lays a package's parameter out against.
///
/// It is far larger than any eMMC, so every offset fits, and the partition that
/// grows can be recognized and described as growing rather than given a length.
const NOMINAL_SECTORS: u64 = 1 << 40;

/// Render a checked firmware package for `firmware-info`.
fn render_package(path: &str, package: &Package) -> String {
    let header = &package.header;
    let archive = &package.archive;
    let release = header.release;

    let mut rows: Vec<(&str, Vec<String>)> = vec![
        ("model", vec![archive.model.clone()]),
        ("made by", vec![archive.manufacturer.clone()]),
        (
            "version",
            vec![format!(
                "{}, built {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                rkfw::version_text(header.version),
                release.year,
                release.month,
                release.day,
                release.hour,
                release.minute,
                release.second
            )],
        ),
        (
            "chip field",
            vec![format!("{} (reported, not compared)", hex(&header.chip))],
        ),
        (
            "loader",
            std::iter::once(format!(
                "{} at byte {}, naming {}",
                human_bytes(header.loader.len),
                header.loader.offset,
                loader_claim(package.loader.chip)
            ))
            .chain(package.loader.sign_flag.map(rkboot::describe_sign_flag))
            .collect(),
        ),
        (
            "archive",
            vec![format!(
                "{} at byte {}, and its checksum holds",
                human_bytes(header.archive.len),
                header.archive.offset
            )],
        ),
        (
            "trailer",
            vec![match (package.trailer_text(), &package.trailer) {
                (Some(text), _) => format!("MD5 {text}, reported and not checked"),
                (None, Some(bytes)) => format!("{}, reported and not checked", hex(bytes)),
                (None, None) => "none".to_string(),
            }],
        ),
    ];

    let id_block = &package.id_block;
    let mut idb_lines = vec![format!(
        "{} sectors, laid out by the {} header, every hash checked",
        id_block.sectors(),
        id_block.header_stage
    )];
    idb_lines.extend(id_block.images.iter().map(render_id_block_image));
    rows.push(("ID block", idb_lines));

    let partitions = match package.layout(NOMINAL_SECTORS) {
        Ok(layout) => {
            let (_, last_usable) =
                pyrographer_core::codec::gpt::usable_range(NOMINAL_SECTORS, 512).unwrap_or((0, 0));
            layout
                .partitions
                .iter()
                .map(|part| {
                    let extent = if part.first_lba + part.sectors == last_usable + 1 {
                        format!("from LBA {}, growing to fill the device", part.first_lba)
                    } else {
                        format!("{} sectors at LBA {}", part.sectors, part.first_lba)
                    };
                    let mark = if part.bootable { ", bootable" } else { "" };
                    match &part.unique_guid {
                        Some(guid) => format!("{:<16} {extent}{mark}, GUID {guid}", part.name),
                        None => format!("{:<16} {extent}{mark}", part.name),
                    }
                })
                .collect()
        }
        Err(error) => vec![error.to_string()],
    };
    rows.push(("partitions", partitions));

    rows.push((
        "images",
        package
            .images
            .iter()
            .map(|image| {
                format!(
                    "{:<16} {} from {}",
                    image.name,
                    human_bytes(image.bytes),
                    image.path
                )
            })
            .collect(),
    ));
    if !package.skipped.is_empty() {
        rows.push((
            "not written",
            package
                .skipped
                .iter()
                .map(|skipped| format!("{}: {}", skipped.name, skipped.why))
                .collect(),
        ));
    }

    let body: String = rows
        .iter()
        .map(|(label, lines)| render_column(label, lines))
        .collect();
    format!(
        "\n{path}: a Rockchip firmware package, {}.\n\n{body}\nEvery check passed: the \
         archive's checksum, the two copies of the loader, the ID block's hashes, and the \
         parameter's checksum.\n",
        human_bytes(package.file_bytes)
    )
}

/// One image of an ID block, as a plan or a report lists it.
fn render_id_block_image(image: &pyrographer_core::codec::idb::IdbImage) -> String {
    let load = image
        .load_address
        .map(|address| format!(", loads at {address:#010x}"))
        .unwrap_or_default();
    format!(
        "{} at sector {}, {} sectors{load}",
        image.stage, image.sector, image.sectors
    )
}

/// Write a firmware package: every partition image, the GPT its parameter
/// describes, and the ID block.
fn cmd_flash_firmware(mut args: pico_args::Arguments) -> Run {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let selector = device_option(&mut args)?;
    let soc = soc_option(&mut args)?;
    let path: String = args.free_from_str().map_err(|e| {
        CliError::Usage(format!(
            "flash-firmware needs a firmware package to write: {e}"
        ))
    })?;
    no_more(args)?;

    // The package first, read and checked whole, before a device is chosen.
    let package = read_firmware(&path)?;

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    let mut render = ProgressRenderer::new("Writing", "Wrote");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;
        let plan = verbs::plan_firmware(&mut agent, &package, soc).await?;
        execute_firmware_write(
            &mut agent,
            &device,
            Some(&path),
            plan,
            dry_run,
            yes,
            &mut render,
            &cancel,
        )
        .await
    })?;
    Ok(())
}

/// Write a loader's ID block at sector 64, and nothing else.
fn cmd_write_idb(mut args: pico_args::Arguments) -> Run {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let selector = device_option(&mut args)?;
    let soc = soc_option(&mut args)?;
    let loader_path: String = args.value_from_str("--loader").map_err(|e| {
        CliError::Usage(format!(
            "write-idb needs --loader <file>, a loader container or a firmware package: {e}"
        ))
    })?;
    no_more(args)?;

    // The loader is read, its claim printed and judged, and its ID block built,
    // before a device is chosen: a file that cannot make one has cost no open.
    let loader = read_loader(&loader_path)?;
    print_loader_claim(&loader);
    if let Some(refusal) = verbs::loader_blob_refusal(soc, &loader) {
        return Err(refusal.into());
    }
    pyrographer_core::codec::idb::build(&loader)?;

    let device = choose_target(selector.as_ref())?;
    device.reject_soc(soc)?;
    let mut render = ProgressRenderer::new("Writing", "Wrote");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut agent = device.open().await?;
        let plan = verbs::plan_write_id_block(&mut agent, &loader, soc).await?;
        execute_firmware_write(
            &mut agent,
            &device,
            None,
            plan,
            dry_run,
            yes,
            &mut render,
            &cancel,
        )
        .await
    })?;
    Ok(())
}

/// The steps a firmware plan goes through once it exists: show it, stop for a dry
/// run, ask the gate, ask the person, write.
///
/// `package` is the path of the package a package plan streams from. The file is
/// opened again for the write and read forward from its first byte.
#[allow(clippy::too_many_arguments)]
async fn execute_firmware_write(
    agent: &mut FlashAgent<UsbTransport>,
    device: &Chosen,
    package: Option<&str>,
    plan: FirmwarePlan,
    dry_run: bool,
    yes: bool,
    render: &mut ProgressRenderer,
    cancel: &Cancel,
) -> std::result::Result<(), CliError> {
    // The write makes the same refusal from the same function.
    let refused = verbs::firmware_refusal(agent, &plan);
    let plan_text = render_firmware_plan(device, package, &plan);
    if !agreed(&plan_text, refused, dry_run, yes, || confirmed(yes))? {
        return Ok(());
    }

    let closing = match &plan.what {
        FirmwareWrite::Package { .. } => format!(
            "Wrote {} runs from {} and read every window back.",
            plan.runs.len(),
            package.unwrap_or("the package")
        ),
        FirmwareWrite::IdBlock => {
            "Wrote the ID block at sector 64 and read every window of it back.".to_string()
        }
    };

    match package {
        Some(path) => {
            let file =
                File::open(path).map_err(|e| Error::Io(format!("cannot open {path}: {e}")))?;
            let mut image = SyncReader::new(BufReader::new(file));
            verbs::write_firmware(
                agent,
                plan.confirm(),
                Some(&mut image),
                &mut |event| render.render(event),
                cancel,
            )
            .await?;
        }
        None => {
            verbs::write_firmware(
                agent,
                plan.confirm(),
                None,
                &mut |event| render.render(event),
                cancel,
            )
            .await?;
        }
    }

    println!("{closing}");
    Ok(())
}

/// Render a [`FirmwarePlan`] for a person about to allow it.
///
/// A firmware write is a write, so this shows what a write's plan shows: which
/// device, its geometry, the gate's evidence and verdict, and when the write is
/// read back. It also shows what is particular to it: every run in the order it is
/// written, the images the ID block holds and where, the partitions the table
/// holds afterward, the entries left out and why, what the loader file claims, and
/// what the running loader said it can do.
fn render_firmware_plan(device: &Chosen, package: Option<&str>, plan: &FirmwarePlan) -> String {
    let sector_size = u64::from(plan.flash.sector_size);
    let (head, table_note) = match &plan.what {
        FirmwareWrite::Package {
            model,
            manufacturer,
            version,
        } => (
            format!(
                "This will write the firmware package {} to {}:\n{model} by {manufacturer}, \
                 version {}.\n",
                package.unwrap_or("(unnamed)"),
                device.subject_short(),
                rkfw::version_text(*version)
            ),
            "The package's partition table replaces the device's.",
        ),
        FirmwareWrite::IdBlock => (
            format!(
                "This will write an ID block to {}.\n",
                device.subject_short()
            ),
            "The partition table is left as it is.",
        ),
    };

    let run_lines: Vec<String> = plan
        .runs
        .iter()
        .flat_map(|run| {
            let last = (run.lba + run.sectors).saturating_sub(1);
            let mut lines = vec![
                run.what.clone(),
                format!(
                    "LBA {} through {last} ({} sectors), {}",
                    run.lba,
                    run.sectors,
                    human_bytes(run.bytes)
                ),
            ];
            // What the run destroys: the partitions it lands on as the device is
            // now, which the package's table replaces.
            if let Touches::Partitions(overlaps) = &run.touches {
                lines.extend(overlaps.iter().map(|overlap| {
                    let extent = if overlap.is_whole() {
                        "the whole of".to_string()
                    } else {
                        format!("{} of the {} sectors of", overlap.covered, overlap.total)
                    };
                    let holds = overlap
                        .holds
                        .as_ref()
                        .map(|holds| format!(", which {}", holds.describe()))
                        .unwrap_or_default();
                    format!(
                        "over {extent} partition '{}', as the device is now{holds}",
                        overlap.name
                    )
                }));
            }
            lines
        })
        .collect();
    let mut id_block_lines = vec![format!(
        "laid out by the {} header, every hash checked",
        plan.id_block_header
    )];
    id_block_lines.extend(plan.id_block_images.iter().map(render_id_block_image));

    let mut out = format!("\n{head}\n");
    out += &render_column("writing", &run_lines);
    // The partitions named above can come from a backup GPT older than the disk.
    if let Some(said) = plan.describe_recovery() {
        out += &render_column("warning", &[said]);
    }
    if let Some(said) = plan.describe_boot_stage() {
        out += &render_column("replaces", &[said]);
    }
    if let Some(said) = plan.describe_boot_fixup() {
        out += &render_column("keeps", &[said]);
    }
    out += &render_column("ID block", &id_block_lines);
    out += &render_column("partitions", &render_partition_lines(&plan.partitions));
    if !plan.skipped.is_empty() {
        let skipped: Vec<String> = plan
            .skipped
            .iter()
            .map(|skipped| format!("{}: {}", skipped.name, skipped.why))
            .collect();
        out += &render_column("not written", &skipped);
    }
    out += &render_column("loader file", &[loader_claim(plan.loader_chip)]);
    let capability = match &plan.capability {
        LoaderCapability::NoLoader => None,
        LoaderCapability::Answered(capability) if capability.new_idb() => {
            Some("NEW_IDB set: the loader writes an RKNS ID block".to_string())
        }
        LoaderCapability::Answered(_) => {
            Some("NEW_IDB not set: the write will be refused".to_string())
        }
        LoaderCapability::NotAnswered(why) => {
            Some(format!("no answer ({why}): the write will be refused"))
        }
    };
    if let Some(line) = capability {
        out += &render_column("capability", &[line]);
    }
    out += &format!(
        "  {:<12} {} ({} sectors of {sector_size} bytes)\n",
        device.medium_word(),
        human_bytes(plan.flash.size_bytes),
        plan.flash.size_bytes / sector_size
    );
    out += &render_medium("medium", &plan.medium);
    out += &device.render_gate(&plan.soc, &plan.chip_version);
    out += &format!(
        "\n{table_note} {}\nNothing here can be undone.\n",
        plan.read_back.describe()
    );
    out
}

/// What `verify` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct VerifyArgs {
    target: Target,
    path: String,
}

/// Read `verify`'s target and its file.
///
/// It takes no sector count. The file's length is how much of the flash the
/// comparison covers. A length the caller restates is a length the caller can
/// get wrong.
fn parse_verify(args: &mut pico_args::Arguments) -> std::result::Result<VerifyArgs, CliError> {
    let target = match partition_option(args)? {
        Some(name) => Target::Partition(name),
        None => Target::Lba(
            args.free_from_str()
                .map_err(|e| CliError::Usage(format!("verify needs an LBA to start at: {e}")))?,
        ),
    };

    let path = args
        .free_from_str()
        .map_err(|e| CliError::Usage(format!("verify needs a file to compare against: {e}")))?;

    Ok(VerifyArgs { target, path })
}

fn cmd_verify(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let VerifyArgs { target, path } = parse_verify(&mut args)?;
    no_more(args)?;

    let file = File::open(&path).map_err(|e| Error::Io(format!("cannot open {path}: {e}")))?;
    let image_bytes = file
        .metadata()
        .map_err(|e| Error::Io(format!("cannot measure {path}: {e}")))?
        .len();
    let mut image = SyncReader::new(BufReader::new(file));

    let device = choose_target(selector.as_ref())?;
    let mut render = ProgressRenderer::new("Verifying", "Verified");
    let cancel = Cancel::new();

    let fill = pollster::block_on(async {
        let mut agent = device.open_to_read().await?;

        let lba = match &target {
            Target::Lba(lba) => {
                // As in `dump`: a DFU board serves a named region, not a raw LBA.
                if !agent.caps().can_address_raw_lba {
                    return Err(raw_lba_unsupported("verify"));
                }
                *lba
            }
            Target::Partition(name) => {
                let partition = verbs::find_partition(&mut agent, name).await?;
                // An image bigger than the partition cannot be what is in the
                // partition, so the answer is no, and saying that is better than
                // comparing on into the next partition and reporting a mismatch
                // at whatever byte the two first happen to differ at.
                partition.must_hold(image_bytes, agent.sector_size())?;
                println!(
                    "Partition:    {} (LBA {}, {} sectors)",
                    partition.name, partition.first_lba, partition.sectors,
                );
                partition.first_lba
            }
        };

        let sectors = image_bytes.div_ceil(u64::from(agent.sector_size().max(1)));
        verbs::check_read_range(&mut agent, lba, sectors).await?;

        verbs::verify(
            &mut agent,
            lba,
            &mut image,
            image_bytes,
            &mut |event| render.render(event),
            &cancel,
        )
        .await
    })?;

    println!("Flash matches {path}.");
    report_fill(&fill);
    Ok(())
}

fn cmd_reset(mut args: pico_args::Arguments) -> Run {
    // Parsed before a device is chosen, so a name that is not a mode is caught as
    // a usage problem and nothing is scanned or opened.
    let mode = reset_mode_option(&mut args)?;
    let device = choose_target(device_option(&mut args)?.as_ref())?;
    device.usb("reset")?;
    no_more(args)?;

    // Said before the command goes out, not after. A board asked to power off may
    // be gone before anything else is printed, and a caution a person reads only
    // once the board has already acted is not a caution.
    if mode.untried() {
        println!(
            "{}: this subcode comes from the reference tools, which agree on it, and is untried \
             on a board. It writes no flash. [COMMUNITY]",
            mode.name()
        );
    }

    pollster::block_on(async {
        let mut agent = device.open().await?;
        verbs::reset(&mut agent, mode).await
    })?;
    println!("{}", mode.outcome());
    if let Some(step) = reset_next_step(mode) {
        println!("{step}");
    }
    Ok(())
}

/// The command that carries out a core outcome's or hint's next step.
///
/// Core's words are front-end neutral, because the window shows them too. They
/// describe an action ("upload a loader") rather than name a command. A person at
/// a prompt needs the command, so the CLI prints it after core's sentence.
const RUN_DB: &str = "Run `pyrographer db --loader <file>` to upload a loader.";

/// The command that reads a loader's chip version, named where core's words say
/// to read one.
const RUN_CHIPVER: &str = "Run `pyrographer chipver` to read a loader's chip version.";

/// The route to a medium past a loader's read limit, named where core's words
/// point at U-Boot's mass-storage gadget.
const RUN_UMS: &str = "Upload a U-Boot that RAM-boots with `pyrographer db`, start its \
     mass-storage gadget with `pyrographer uboot --gadget ums`, and aim `--device` at the disk \
     that appears. The maskrom U-Boot guide in the book walks through it.";

/// What to run after `reset`, for the one mode whose outcome is an action to take.
fn reset_next_step(mode: ResetMode) -> Option<&'static str> {
    match mode {
        ResetMode::Maskrom => Some(RUN_DB),
        ResetMode::Reset | ResetMode::MassStorage | ResetMode::PowerOff => None,
    }
}

/// What to run after a core error's hint, where the hint names an action and the
/// CLI has a command for it.
///
/// Keyed on the error, so a front-end-neutral hint ("upload a loader", "read the
/// loader's chip version", "repair or author a table") reaches a CLI user with the
/// command that does it.
fn error_next_step(err: &Error) -> Option<&'static str> {
    match err {
        Error::WrongMode {
            found: "maskrom", ..
        } => Some(RUN_DB),
        Error::LoaderMismatch { .. } => Some(RUN_CHIPVER),
        Error::ReadLimit { .. } | Error::ConstantReadBack { .. } => Some(RUN_UMS),
        Error::CorruptTable { format, .. } if *format == TableFormat::Gpt.name() => Some(
            "Run `pyrographer repair-table` to repair the GPT, or `pyrographer author-gpt` to \
             author a fresh one.",
        ),
        Error::CorruptTable { format, .. } if *format == TableFormat::RockchipParam.name() => Some(
            "Run `pyrographer repair-param` to repair the parameter table, or `pyrographer \
                 author-param` to author a fresh one.",
        ),
        _ => None,
    }
}

/// Where `db` gets its sections: an RKBOOT container, or the raw stages bare.
#[derive(Debug, PartialEq, Eq)]
enum DbSource {
    /// An rkbin `_loader.bin`: the 471 and 472 sections come out of the
    /// container, with the delays it asks for.
    Container(String),
    /// Bare 471/472 payload files with no container around them, as mainline
    /// U-Boot's binman emits (`u-boot-rockchip-usb471.bin`, `-usb472.bin`).
    /// At least one is present, and 471 is always sent first.
    Raw {
        /// The DRAM-init stage, if given.
        code_471: Option<String>,
        /// The loader stage, if given.
        code_472: Option<String>,
    },
}

/// Read `db`'s source: `--loader`, or `--code471`/`--code472` in its place.
///
/// The two forms are exclusive. A container names its own sections, so raw files
/// beside it can only contradict it. One of the two is required, because a `db`
/// with nothing to upload has no meaning.
fn parse_db(args: &mut pico_args::Arguments) -> std::result::Result<DbSource, CliError> {
    let loader: Option<String> = args
        .opt_value_from_str("--loader")
        .map_err(|e| CliError::Usage(format!("--loader names a file: {e}")))?;
    let code_471: Option<String> = args
        .opt_value_from_str("--code471")
        .map_err(|e| CliError::Usage(format!("--code471 names a file: {e}")))?;
    let code_472: Option<String> = args
        .opt_value_from_str("--code472")
        .map_err(|e| CliError::Usage(format!("--code472 names a file: {e}")))?;

    match (loader, code_471, code_472) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => Err(CliError::Usage(
            "db takes --loader, or the raw --code471/--code472 stages in its place, not both"
                .to_string(),
        )),
        (Some(path), None, None) => Ok(DbSource::Container(path)),
        (None, None, None) => Err(CliError::Usage(format!(
            "db needs --loader <file>, or --code471/--code472 <file>\n\n{SEE_HELP}"
        ))),
        (None, code_471, code_472) => Ok(DbSource::Raw { code_471, code_472 }),
    }
}

/// Upload a loader to a maskrom board, bringing it to loader mode.
///
/// The loader file is parsed before a device is chosen. A file that is not a
/// loader is therefore caught as a usage error, and nothing is opened. The board
/// must be in maskrom, because a loader-mode board has already been through this.
/// After the upload, the board re-enumerates, and the CLI waits for it and
/// reports.
fn cmd_db(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let soc = soc_option(&mut args)?;
    let said_maskrom = args.contains("--maskrom");
    let source = parse_db(&mut args)?;
    no_more(args)?;

    // Read and parse before opening anything: a file that is not a loader is a
    // usage problem, and one caught here has cost no device an open. A raw
    // stage has no structure to parse -- whatever the file holds is what the
    // BootROM gets -- so for those the only thing to catch here is a file that
    // cannot be read.
    let loader = match source {
        DbSource::Container(path) => read_loader(&path)?,
        DbSource::Raw { code_471, code_472 } => {
            let read = |path: String| -> Result<(String, Vec<u8>)> {
                let bytes = std::fs::read(&path)
                    .map_err(|e| Error::Io(format!("cannot read {path}: {e}")))?;
                Ok((path, bytes))
            };
            rkboot::LoaderImage::from_raw(
                code_471.map(read).transpose()?,
                code_472.map(read).transpose()?,
            )
        }
    };

    // Say what the file claims, before anything is opened and whether or not a
    // SoC was named.
    print_loader_claim(&loader);
    // Refuse a file built for another SoC before a device is opened. The upload
    // is the one write-shaped act with nothing to read back afterwards, so this
    // is the only place the question can be asked at all.
    if let Some(refusal) = verbs::loader_blob_refusal(soc, &loader) {
        return Err(refusal.into());
    }

    // `db` uploads a loader over the maskrom download-boot protocol, so it names a board or
    // nothing. Shadowed rather than renamed: everything below wants the board.
    let device = choose_target(selector.as_ref())?;
    let device = device.usb("db")?;
    if device.vendor != pyrographer_core::discovery::Vendor::Rockchip {
        return Err(Error::Unsupported(
            "db uploads a Rockchip loader. Bootstrap an Ingenic board to DFU with `usbboot` \
             instead",
        )
        .into());
    }
    // A loader behind an even mode flag is known by its serial string alone, and a
    // BootROM that presented one would be listed the same way. `db` does not probe to
    // settle it: an RK3588 BootROM sent a command block takes no upload until its next
    // power cycle [COMMUNITY]. The person who knows better says so.
    let listed_by_its_string = device.mode == Mode::Loader && device.probe_settles_mode();
    if listed_by_its_string && !said_maskrom {
        return Err(CliError::Finding(
            "This board is listed as a loader, because it presents a serial string. A board that \
             runs a loader needs no upload. If `pyrographer info` says that nothing answers, the \
             board is in maskrom: power it off and on in maskrom mode, and run `db` again with \
             --maskrom."
                .to_string(),
        ));
    }
    if device.mode != Mode::Maskrom && !listed_by_its_string {
        return Err(Error::WrongMode {
            found: device.mode.name(),
            needed: "maskrom",
        }
        .into());
    }

    // Snapshot the bus before the upload, so the loader that reappears can be told
    // from a board that was connected all along -- on a two-board bench, matching by
    // "same bus, different address" alone would find the other board.
    let present_before = verbs::list().unwrap_or_default();
    // And the disks, which a U-Boot that starts USB mass storage by itself comes
    // back as instead of a loader. Listing them needs no privilege.
    let disks_before = blockcli::list().unwrap_or_default();

    let mut render = ProgressRenderer::new("Uploading", "Uploaded");
    let cancel = Cancel::new();

    pollster::block_on(async {
        let mut transport = UsbTransport::open_maskrom(device).await?;
        verbs::download_boot(
            &mut transport,
            &loader,
            soc,
            &mut |event| render.render(event),
            &cancel,
        )
        .await
    })?;

    // The board tears down its maskrom USB device on the 0x0472 jump and comes
    // back as a different device -- on a real RK3576, somewhat over three
    // seconds later. Waiting for it here is best effort: it matches a Rockchip
    // device on the same bus at a new address, not a loader-mode flag, because
    // the RK3576 SPL loader keeps the flag even and would never match one.
    // `device` was refused above unless it is Rockchip, so matching its vendor
    // is matching Rockchip.
    //
    let found = await_loader(device, &present_before);
    // Asked once the wait is over, which is long enough for a gadget to enumerate.
    let appeared = match &found {
        Some(_) => Vec::new(),
        None => new_disks(&disks_before, &blockcli::list().unwrap_or_default()),
    };
    println!("{}", upload_report(found.as_ref(), &appeared));
    Ok(())
}

/// The disks in `after` that were not in `before`, or had no medium there.
///
/// A disk is matched by its node, and one with no medium counts as absent: a card
/// reader's slot is listed whether or not a card is in it.
fn new_disks(before: &[BlockDevice], after: &[BlockDevice]) -> Vec<BlockDevice> {
    after
        .iter()
        .filter(|disk| disk.bytes > 0)
        .filter(|disk| {
            !before
                .iter()
                .any(|old| old.node == disk.node && old.bytes > 0)
        })
        .cloned()
        .collect()
}

/// The default DRAM settle after stage1, in milliseconds.
///
/// It is core's own [`pyrographer_core::bootstrap::ingenic::DEFAULT_SETTLE_MS`],
/// so the CLI and the GUI start from one number rather than two that can drift
/// apart. `--dram-settle-ms` overrides it.
const DEFAULT_SETTLE_MS: u32 = pyrographer_core::bootstrap::ingenic::DEFAULT_SETTLE_MS;

/// What `usbboot` reads off the command line: the two stages, and where each loads.
#[derive(Debug, PartialEq, Eq)]
struct UsbBootArgs {
    /// The DRAM-init SPL, uploaded first and run from SRAM.
    stage1: String,
    /// Where stage1 loads.
    stage1_addr: u32,
    /// Where stage1 starts, where the person named it. Otherwise it is worked out
    /// from the file: past its boot header if it has one, and where it loads if not.
    stage1_entry: Option<u32>,
    /// The DFU U-Boot, uploaded after stage1 and run from DRAM.
    stage2: Option<String>,
    /// Where stage2 loads and runs. When `stage2` is given, this is required.
    stage2_addr: Option<u32>,
    /// Milliseconds to settle after stage1 while DRAM comes up.
    settle_ms: u32,
}

/// Parse a `0x`-prefixed (or bare) 32-bit hex address.
fn parse_u32_hex(s: &str) -> std::result::Result<u32, String> {
    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if !pyrographer_core::codec::is_hex(digits) {
        return Err(format!("'{s}' is not a 32-bit hex address"));
    }
    u32::from_str_radix(digits, 16).map_err(|e| format!("'{s}' is not a 32-bit hex address: {e}"))
}

/// Read `usbboot`'s stages and addresses.
///
/// stage1 is always required, because there is no bootstrap without DRAM init.
fn parse_usbboot(args: &mut pico_args::Arguments) -> std::result::Result<UsbBootArgs, CliError> {
    let stage1: String = args.value_from_str("--stage1").map_err(|e| {
        CliError::Usage(format!(
            "usbboot needs --stage1 <file>, the DRAM-init SPL: {e}"
        ))
    })?;
    usbboot_rest(stage1, args)
}

/// Read the stages and addresses that follow `--stage1`, for `usbboot` and for a
/// `flash` that bootstraps its board first.
///
/// A stage2 and its address go together. A U-Boot with nowhere to load, or a load
/// address with no U-Boot, is refused as a command line with no meaning.
fn usbboot_rest(
    stage1: String,
    args: &mut pico_args::Arguments,
) -> std::result::Result<UsbBootArgs, CliError> {
    let stage1_addr: u32 = args
        .value_from_fn("--stage1-addr", parse_u32_hex)
        .map_err(|e| CliError::Usage(format!("--stage1 needs --stage1-addr <hex>: {e}")))?;
    let stage1_entry: Option<u32> = args
        .opt_value_from_fn("--stage1-entry", parse_u32_hex)
        .map_err(|e| CliError::Usage(format!("--stage1-entry takes a hex address: {e}")))?;
    let stage2: Option<String> = args
        .opt_value_from_str("--stage2")
        .map_err(|e| CliError::Usage(format!("--stage2 names a file: {e}")))?;
    let stage2_addr: Option<u32> = args
        .opt_value_from_fn("--stage2-addr", parse_u32_hex)
        .map_err(|e| CliError::Usage(format!("--stage2-addr takes a hex address: {e}")))?;
    let settle_ms: u32 = args
        .opt_value_from_str("--dram-settle-ms")
        .map_err(|e| CliError::Usage(format!("--dram-settle-ms is a number of milliseconds: {e}")))?
        .unwrap_or(DEFAULT_SETTLE_MS);

    match (&stage2, stage2_addr) {
        (Some(_), None) => Err(CliError::Usage(
            "--stage2 needs --stage2-addr <hex>, where the U-Boot loads and runs".to_string(),
        )),
        (None, Some(_)) => Err(CliError::Usage(
            "--stage2-addr was given with no --stage2 to place".to_string(),
        )),
        _ => Ok(UsbBootArgs {
            stage1,
            stage1_addr,
            stage1_entry,
            stage2,
            stage2_addr,
            settle_ms,
        }),
    }
}

/// Read the stage files and lay out the loader.
///
/// The files are read before a device is opened, so an unreadable file costs no
/// device an open. There is no container to parse, so whatever a file holds is
/// what the boot ROM gets. stage1 starts where `--stage1-entry` says, and
/// otherwise where [`ingenic::stage1_entry`] works out from the file.
fn read_ingenic_loader(args: UsbBootArgs) -> Result<IngenicLoader> {
    let UsbBootArgs {
        stage1,
        stage1_addr,
        stage1_entry,
        stage2,
        stage2_addr,
        settle_ms,
    } = args;

    let stage1_data =
        std::fs::read(&stage1).map_err(|e| Error::Io(format!("cannot read {stage1}: {e}")))?;
    let stage2 = match (stage2, stage2_addr) {
        (Some(path), Some(addr)) => {
            let data =
                std::fs::read(&path).map_err(|e| Error::Io(format!("cannot read {path}: {e}")))?;
            Some(Stage {
                name: path,
                data,
                load_address: addr,
                entry_address: addr,
                settle_ms: 0,
            })
        }
        _ => None,
    };
    let entry_address =
        stage1_entry.unwrap_or_else(|| ingenic::stage1_entry(&stage1_data, stage1_addr));

    Ok(IngenicLoader {
        stage1: Stage {
            name: stage1,
            data: stage1_data,
            load_address: stage1_addr,
            entry_address,
            settle_ms,
        },
        stage2,
    })
}

/// Bootstrap an Ingenic boot-ROM board, printing where each stage goes and what
/// the boot ROM said about the chip.
fn run_ingenic_bootstrap(board: &DeviceInfo, loader: &IngenicLoader) -> Result<BootRomIdentity> {
    if board.vendor != discovery::Vendor::Ingenic {
        return Err(Error::Unsupported(
            "an Ingenic bootstrap is for an Ingenic XBurst board, and this device is not one",
        ));
    }
    if board.mode != Mode::BootRom {
        return Err(Error::WrongMode {
            found: board.mode.name(),
            needed: "boot ROM",
        });
    }

    println!(
        "stage1       {} loads at {:#010x} and starts at {:#010x}",
        loader.stage1.name, loader.stage1.load_address, loader.stage1.entry_address
    );
    if let Some(stage2) = &loader.stage2 {
        println!(
            "stage2       {} loads and starts at {:#010x}",
            stage2.name, stage2.load_address
        );
    }

    let mut render = ProgressRenderer::new("Uploading", "Uploaded");
    let cancel = Cancel::new();
    let identity = pollster::block_on(async {
        let mut transport = UsbTransport::open(board).await?;
        verbs::ingenic_download_boot(
            &mut transport,
            loader,
            &mut |event| render.render(event),
            &cancel,
        )
        .await
    })?;
    print!("{}", render_identity(&identity));
    Ok(identity)
}

/// What an Ingenic boot ROM said about the chip, for a person: the raw bytes, and
/// the community's reading of them.
///
/// The decoded names are labels. The gate compares the raw bytes, and a `soc`
/// entry is pinned from the `gate bytes` line.
fn render_identity(identity: &BootRomIdentity) -> String {
    let mut out = format!(
        "CPU info     {} (\"{}\")\n",
        hex(&identity.cpu.magic),
        identity.cpu.text()
    );
    match identity.soc_id {
        Some(id) => {
            let family = identity
                .family_name()
                .map(|name| format!(", {name}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "SoC ID       {id:08x} (family {:04x}{family})\n",
                identity.family().unwrap_or_default()
            ));
        }
        None => out.push_str("SoC ID       not read: the boot ROM did not answer\n"),
    }
    if identity.efuse.is_some() {
        let grade = identity
            .grade()
            .unwrap_or("not one the community tables name");
        out.push_str(&format!(
            "grade        {grade} (eFuse words {:08x} {:08x})\n",
            identity.subtype1().unwrap_or_default(),
            identity.subtype2().unwrap_or_default()
        ));
        match identity.secure_boot() {
            Some(secure) if secure.usb_boot_disabled() => {
                out.push_str("secure boot  on, with USB boot turned off\n");
            }
            Some(secure) if secure.enabled() => {
                out.push_str("secure boot  on: the boot ROM runs only signed stages\n");
            }
            Some(_) => out.push_str("secure boot  off\n"),
            None => {}
        }
    } else if identity.soc_id.is_some() {
        out.push_str("eFuses       not read: the boot ROM did not answer\n");
    }
    out.push_str(&format!("gate bytes   {}\n", hex(&identity.gate_bytes())));
    out
}

/// What came up on the port a bootstrap was run on.
enum CameUp {
    /// The DFU gadget.
    Found(Box<DeviceInfo>),
    /// A boot ROM again, after the one that was bootstrapped had left.
    BootRom,
    /// Neither, in the time given.
    Nothing,
}

impl CameUp {
    /// Why this is not the gadget, as a sentence, or the gadget.
    fn or_why_not(self, carried: &CarriedIdentity) -> std::result::Result<DeviceInfo, String> {
        let port = carried.port();
        match self {
            CameUp::Found(device) => Ok(*device),
            CameUp::BootRom => Err(format!(
                "The upload finished, and a boot ROM came up on {port} again instead of a DFU \
                 gadget. Either the board reset, or another board is on that port now. Check \
                 which board is connected, power it off and on, and run this again."
            )),
            CameUp::Nothing => Err(format!(
                "The upload finished, and no DFU gadget came up on {port} within 30 seconds. Run \
                 `list` to see what the board did. A board that needs another try needs a power \
                 cycle first, because its boot ROM runs a stage1 once per power-up."
            )),
        }
    }
}

/// Wait for the DFU gadget a bootstrap brings up, on the port the boot ROM was on.
///
/// The gadget is a new device, at a new address. The port is what ties it to the
/// board that was bootstrapped. U-Boot probes its storage before it starts the
/// gadget, and thingino-dfu reports eight to ten seconds before it answers
/// **\[COMMUNITY\]**, so the window is thirty.
///
/// `board` is the boot ROM that was bootstrapped. Once it has left the bus, a boot
/// ROM on its port again ends the wait. The board reset, or somebody plugged another
/// one in, and the identity read before the upload is not known to be that board's.
fn await_dfu_gadget(board: &DeviceInfo, carried: &CarriedIdentity) -> CameUp {
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let mut left = false;
    while Instant::now() < deadline {
        if let Ok(devices) = verbs::list() {
            match watch_for_gadget(&devices, board, carried, &mut left) {
                CameUp::Nothing => {}
                seen => return seen,
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    CameUp::Nothing
}

/// One look at the bus for [`await_dfu_gadget`]. `left` is whether the boot ROM that
/// was bootstrapped has been seen gone.
fn watch_for_gadget(
    devices: &[DeviceInfo],
    board: &DeviceInfo,
    carried: &CarriedIdentity,
    left: &mut bool,
) -> CameUp {
    if let Some(found) = devices.iter().find(|device| carried.fits(device)) {
        return CameUp::Found(Box::new(found.clone()));
    }
    let boot_rom = devices
        .iter()
        .find(|device| carried.on_its_port_again(device));
    match boot_rom {
        // The address tells the boot ROM that was bootstrapped, still winding down,
        // from one that enumerated since.
        Some(device) if *left || device.device_address != board.device_address => CameUp::BootRom,
        Some(_) => CameUp::Nothing,
        None => {
            *left = true;
            CameUp::Nothing
        }
    }
}

/// How long to leave a DFU gadget after it appears, before the first request.
///
/// thingino-dfu's web flasher found that a download started the moment the gadget
/// appeared raced U-Boot's DFU coming fully up, and left the loader's block counter
/// out of step. It waits a second and a half. **\[COMMUNITY\]**
const GADGET_SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Bootstrap an Ingenic XBurst boot-ROM board to DFU mode.
///
/// It is the Ingenic counterpart of [`cmd_db`]. It uploads a two-stage loader
/// over the `VR_*` protocol, where `db` uploads a Rockchip loader over the
/// download-boot. Unlike `db`, the boot ROM speaks over a bulk pair as well as
/// endpoint 0, so the device is opened with the ordinary [`UsbTransport::open`].
///
/// The board reports what its boot ROM says about the chip before anything is
/// uploaded, and the CLI prints it. Then it watches for the DFU gadget on the same
/// port, because only the gadget appearing proves the bootstrap worked.
fn cmd_usbboot(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let stages = parse_usbboot(&mut args)?;
    no_more(args)?;

    let loader = read_ingenic_loader(stages)?;

    // `usbboot` uploads a loader over the Ingenic boot ROM's protocol, so it names a board or
    // nothing. Shadowed rather than renamed: everything below wants the board.
    let device = choose_target(selector.as_ref())?;
    let device = device.usb("usbboot")?;
    let identity = run_ingenic_bootstrap(device, &loader)?;

    let Some(carried) = CarriedIdentity::bind(device, identity) else {
        println!(
            "Bootstrapped. This platform reports no USB port chain, so the DFU gadget cannot be \
             told apart from another board's. Run `list` to find it ({:04x}:{:04x}).",
            discovery::INGENIC_VID,
            discovery::INGENIC_DFU_PID
        );
        return Ok(());
    };
    // The same miss inside `flash --stage1` is an error, and it is one here: the
    // command is for bringing a gadget up, and none came.
    let gadget = await_dfu_gadget(device, &carried)
        .or_why_not(&carried)
        .map_err(CliError::Finding)?;
    println!(
        "Bootstrapped. The DFU gadget came up on {} at bus {} address {}.",
        carried.port(),
        gadget.bus_id,
        gadget.device_address
    );
    Ok(())
}

/// Bootstrap an Ingenic boot-ROM board for a write, and return the DFU gadget it
/// brings up with the identity its boot ROM gave.
///
/// A DFU gadget can be asked nothing about the chip, so the identity the write gate
/// compares has to come from the boot ROM, before the bootstrap. Doing both in one
/// command is what carries it: the identity goes to the gadget that comes up on the
/// same port, within the window, and to nothing else.
fn bootstrap_for_write(
    board: &DeviceInfo,
    stages: UsbBootArgs,
) -> std::result::Result<(Chosen, BootRomIdentity), CliError> {
    let loader = read_ingenic_loader(stages)?;
    let identity = run_ingenic_bootstrap(board, &loader)?;
    let carried = CarriedIdentity::bind(board, identity.clone()).ok_or_else(|| {
        CliError::Usage(
            "this platform reports no USB port chain, so the DFU gadget the bootstrap brings up \
             cannot be told apart from another board's, and the identity its boot ROM gave cannot \
             be carried to the write"
                .to_string(),
        )
    })?;
    let gadget = await_dfu_gadget(board, &carried)
        .or_why_not(&carried)
        .map_err(|why| CliError::Finding(format!("{why} Nothing was written.")))?;
    std::thread::sleep(GADGET_SETTLE);
    println!(
        "The DFU gadget came up on {} at bus {} address {}.",
        carried.port(),
        gadget.bus_id,
        gadget.device_address
    );
    Ok((Chosen::Usb(gadget), identity))
}

/// What `recover` reads off the command line.
///
/// A StarFive recovery names a serial port rather than a bus device. There is
/// nothing to scan, so there is nothing to select with `--device`. It also names
/// the recovery agent to upload, and at least one thing to write.
#[derive(Debug, PartialEq, Eq)]
struct RecoverArgs {
    /// The serial port path: `/dev/ttyUSB0`, `COM3`.
    port: String,
    /// The recovery agent (`jh7110-recovery-*.bin`), uploaded first.
    agent: String,
    /// The SPL, raw or headered. Optional, but at least one of this and `uboot`
    /// is required.
    spl: Option<String>,
    /// A U-Boot FIT payload, sent as-is. Optional, on the same terms as `spl`.
    uboot: Option<String>,
    /// Skip the confirmation prompt.
    yes: bool,
    /// Produce the plan and stop, without opening the port.
    dry_run: bool,
    /// Print the transfer's events as they happen.
    verbose: bool,
    /// Where to write the wire log, if anywhere.
    wire_log: Option<String>,
}

/// Read `recover`'s port and files.
///
/// A missing or unparsable option is a usage error only. No port has been opened
/// and no board has been touched. This function also checks that at least one of
/// `--spl` or `--uboot` is present, because a recovery that writes nothing has no
/// meaning.
fn parse_recover(args: &mut pico_args::Arguments) -> std::result::Result<RecoverArgs, CliError> {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let verbose = args.contains("--verbose");
    let wire_log = wire_log_option(args)?;

    let port: String = args
        .value_from_str("--port")
        .map_err(|e| CliError::Usage(format!("recover needs --port <path>: {e}")))?;

    let agent: String = args.value_from_str("--agent").map_err(|e| {
        CliError::Usage(format!(
            "recover needs --agent <file>, the jh7110-recovery-*.bin: {e}"
        ))
    })?;

    let spl: Option<String> = args
        .opt_value_from_str("--spl")
        .map_err(|e| CliError::Usage(format!("--spl names a u-boot-spl.bin: {e}")))?;
    let uboot: Option<String> = args
        .opt_value_from_str("--uboot")
        .map_err(|e| CliError::Usage(format!("--uboot names a U-Boot payload: {e}")))?;

    if spl.is_none() && uboot.is_none() {
        return Err(CliError::Usage(
            "recover writes at least one of --spl or --uboot, and the command named neither"
                .to_string(),
        ));
    }

    Ok(RecoverArgs {
        port,
        agent,
        spl,
        uboot,
        yes,
        dry_run,
        verbose,
        wire_log,
    })
}

/// Recover a StarFive JH7110 board over a serial line.
///
/// Unlike the USB verbs, this opens no bus device. A serial port is a path the
/// person named, so the plan is built and shown without touching the port. The
/// port is opened only once the write is confirmed.
///
/// This plan alone says that the write will not be read back. The protocol
/// cannot read flash, and a person recovering a bootloader must know that before
/// they agree to it.
fn cmd_recover(mut args: pico_args::Arguments) -> Run {
    let RecoverArgs {
        port,
        agent,
        spl,
        uboot,
        yes,
        dry_run,
        verbose,
        wire_log,
    } = parse_recover(&mut args)?;
    no_more(args)?;

    // Read the files whole. These are bootloaders -- tens of KB to a few MB -- and
    // XMODEM sends a whole file, so unlike an eMMC image there is nothing here
    // that will not fit in memory.
    let agent_bytes =
        std::fs::read(&agent).map_err(|e| Error::Io(format!("cannot read {agent}: {e}")))?;
    let spl_bytes = read_optional(spl.as_deref())?;
    let uboot_bytes = read_optional(uboot.as_deref())?;

    let request = RecoveryRequest {
        agent: &agent_bytes,
        spl: spl_bytes.as_deref(),
        uboot: uboot_bytes.as_deref(),
    };

    // Pure: it opens no port and sends nothing. The dry run is this and no more.
    let plan = recovery::plan_recover(&request)?;
    show_plan(&render_recovery_plan(&port, &plan), !yes);

    if dry_run {
        println!("Dry run: nothing was written.");
        return Ok(());
    }

    if !confirmed(yes)? {
        println!("Nothing was written.");
        return Ok(());
    }

    let mut render = ProgressRenderer::new("Sending", "Sent");
    let cancel = Cancel::new();

    let line = SerialTransport::open(&port)?;
    eprintln!("Waiting for the board. Power it on, strapped into UART recovery.");
    tapped(line, wire_log.as_deref(), |serial| {
        pollster::block_on(recovery::recover(
            serial,
            &request,
            plan.confirm(),
            &mut |event| render.render(event),
            &mut |event| show_event(verbose, event),
            &mut echo_console,
            &cancel,
        ))?;
        Ok(())
    })?;

    println!(
        "\nRecovery complete. The agent reported every write as done. This board's write \
         cannot be read back."
    );
    println!("Power off, return the boot strap to normal, and power on.");
    Ok(())
}

/// What `uartboot` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct UartbootArgs {
    /// The serial port path: `/dev/ttyUSB0`, `COM3`.
    port: String,
    /// Which BootROM is on the far end, and the files it is sent.
    rom: UartbootRom,
    /// The prompt the U-Boot being sent presents.
    prompt: String,
    /// Print the transfers' events as they happen.
    verbose: bool,
    /// Where to write the wire log, if anywhere.
    wire_log: Option<String>,
}

/// The BootROM a RAM boot speaks to, and the files each one takes.
///
/// The two speak unrelated protocols, and a serial line does not say which one is
/// on its far end, so `--rom` names it. Each takes its files under the names its
/// vendor's builds use.
#[derive(Debug, PartialEq, Eq)]
enum UartbootRom {
    /// A StarFive JH7110: an SPL by XMODEM, then U-Boot by YMODEM.
    Jh7110 {
        /// The SPL, raw or headered, built to load U-Boot by YMODEM.
        spl: String,
        /// The U-Boot FIT the SPL loads.
        uboot: String,
    },
    /// A MediaTek chip: BL2 to the BootROM, then the FIP to BL2.
    Mediatek {
        /// The chip the board carries.
        chip: mediatek::Chip,
        /// The raw BL2 of a RAM-boot TF-A build.
        bl2: String,
        /// The FIP that holds BL31 and U-Boot.
        fip: String,
        /// The rates the two transfers run at.
        rates: mediatek::Rates,
    },
}

/// The flags that belong to one BootROM's files, which the other refuses.
const JH7110_FLAGS: [&str; 2] = ["--spl", "--uboot"];
/// The flags that belong to a MediaTek boot, which the JH7110 refuses.
const MEDIATEK_FLAGS: [&str; 4] = ["--bl2", "--fip", "--bl2-baud", "--fip-baud"];

/// Read `uartboot`'s port, BootROM, files and prompt.
fn parse_uartboot(args: &mut pico_args::Arguments) -> std::result::Result<UartbootArgs, CliError> {
    let verbose = args.contains("--verbose");
    let wire_log = wire_log_option(args)?;
    let port: String = args
        .value_from_str("--port")
        .map_err(|e| CliError::Usage(format!("uartboot needs --port <path>: {e}")))?;
    let rom: String = args.value_from_str("--rom").map_err(|e| {
        CliError::Usage(format!(
            "uartboot needs --rom <chip>, jh7110 or {}. The BootROMs speak unrelated \
             protocols, and a serial line does not say which one is on its far end: {e}",
            mediatek::Chip::names()
        ))
    })?;
    let prompt: String = args
        .opt_value_from_str("--prompt")
        .map_err(|e| CliError::Usage(format!("--prompt takes the prompt to match: {e}")))?
        .unwrap_or_else(|| pyrographer_core::uboot::DEFAULT_PROMPT.to_string());

    let rom = if rom.trim().eq_ignore_ascii_case("jh7110") {
        refuse_flags(args, &MEDIATEK_FLAGS, "a JH7110")?;
        let spl: String = args.value_from_str("--spl").map_err(|e| {
            CliError::Usage(format!(
                "uartboot --rom jh7110 needs --spl <file>, an SPL built with \
                 CONFIG_SPL_YMODEM_SUPPORT: {e}"
            ))
        })?;
        let uboot: String = args.value_from_str("--uboot").map_err(|e| {
            CliError::Usage(format!(
                "uartboot --rom jh7110 needs --uboot <file>, a u-boot.itb: {e}"
            ))
        })?;
        UartbootRom::Jh7110 { spl, uboot }
    } else {
        let chip = mediatek::Chip::parse(&rom).map_err(|_| {
            CliError::Usage(format!(
                "uartboot --rom takes jh7110 or {}, not '{rom}'",
                mediatek::Chip::names()
            ))
        })?;
        refuse_flags(args, &JH7110_FLAGS, "a MediaTek chip")?;
        let bl2: String = args.value_from_str("--bl2").map_err(|e| {
            CliError::Usage(format!(
                "uartboot --rom {} needs --bl2 <file>, the bl2.bin of a TF-A built with \
                 BOOT_DEVICE=ram and RAM_BOOT_UART_DL=1: {e}",
                chip.name()
            ))
        })?;
        let fip: String = args.value_from_str("--fip").map_err(|e| {
            CliError::Usage(format!(
                "uartboot --rom {} needs --fip <file>, a FIP holding BL31 and U-Boot: {e}",
                chip.name()
            ))
        })?;
        let defaults = mediatek::Rates::default();
        let rate = |args: &mut pico_args::Arguments, flag: &'static str, default: u32| {
            args.opt_value_from_str::<_, u32>(flag)
                .map_err(|e| CliError::Usage(format!("{flag} takes a rate in baud: {e}")))
                .map(|rate| rate.unwrap_or(default))
        };
        let rates = mediatek::Rates {
            bl2: rate(args, "--bl2-baud", defaults.bl2)?,
            fip: rate(args, "--fip-baud", defaults.fip)?,
        };
        UartbootRom::Mediatek {
            chip,
            bl2,
            fip,
            rates,
        }
    };

    Ok(UartbootArgs {
        port,
        rom,
        prompt,
        verbose,
        wire_log,
    })
}

/// Refuse any of `flags` on the command line, rather than ignore it.
///
/// A flag for another BootROM's files, quietly dropped, would leave a person
/// believing a file was sent that was not.
fn refuse_flags(
    args: &mut pico_args::Arguments,
    flags: &[&'static str],
    rom: &str,
) -> std::result::Result<(), CliError> {
    for flag in flags {
        let given: Option<String> = args
            .opt_value_from_str(*flag)
            .map_err(|e| CliError::Usage(format!("{flag}: {e}")))?;
        if given.is_some() {
            return Err(CliError::Usage(format!(
                "uartboot takes no {flag} for {rom}, whose BootROM is sent other files"
            )));
        }
    }
    Ok(())
}

/// Boot a board into U-Boot over a serial line, writing nothing.
///
/// It is the serial counterpart of `db`: it leaves a full U-Boot running in DRAM,
/// stopped at its prompt, where `uboot` takes over on the same port. A RAM boot
/// writes nothing, so it asks for no confirmation, as `db` asks for none.
fn cmd_uartboot(mut args: pico_args::Arguments) -> Run {
    let UartbootArgs {
        port,
        rom,
        prompt,
        verbose,
        wire_log,
    } = parse_uartboot(&mut args)?;
    no_more(args)?;

    match rom {
        UartbootRom::Jh7110 { spl, uboot } => {
            uartboot_jh7110(&port, &spl, &uboot, &prompt, verbose, wire_log.as_deref())
        }
        UartbootRom::Mediatek {
            chip,
            bl2,
            fip,
            rates,
        } => uartboot_mediatek(
            &port,
            chip,
            (&bl2, &fip),
            rates,
            &prompt,
            verbose,
            wire_log.as_deref(),
        ),
    }
}

/// RAM-boot a StarFive JH7110: the SPL to the BootROM, then U-Boot to the SPL.
fn uartboot_jh7110(
    port: &str,
    spl: &str,
    uboot: &str,
    prompt: &str,
    verbose: bool,
    wire_log: Option<&str>,
) -> Run {
    let spl_bytes = std::fs::read(spl).map_err(|e| Error::Io(format!("cannot read {spl}: {e}")))?;
    let uboot_bytes =
        std::fs::read(uboot).map_err(|e| Error::Io(format!("cannot read {uboot}: {e}")))?;
    let request = UartBootRequest {
        spl: &spl_bytes,
        uboot: &uboot_bytes,
    };

    let plan = starfive::plan_uart_boot(&request)?;
    println!(
        "\nBooting U-Boot in RAM on a StarFive JH7110 board over {port}. Nothing is written to \
         the board.\n\n  \
         SPL          {}, sent to the BootROM, {}\n  \
         U-Boot       {}, sent to the SPL by YMODEM\n",
        human_bytes(plan.spl_bytes),
        origin_words(plan.spl_origin),
        human_bytes(plan.uboot_bytes),
    );

    let mut render = ProgressRenderer::new("Sending", "Sent");
    let cancel = Cancel::new();
    let line = SerialTransport::open(port)?;
    eprintln!("Waiting for the board. Power it on, strapped into UART recovery.");
    tapped(line, wire_log, |serial| {
        pollster::block_on(starfive::uart_boot(
            serial,
            &request,
            prompt,
            &mut |event| render.render(event),
            &mut |event| show_event(verbose, event),
            &mut echo_console,
            &cancel,
        ))?;
        Ok(())
    })?;

    println!(
        "\nU-Boot is running in RAM, stopped at its prompt. Nothing was written to the board."
    );
    println!(
        "Run `pyrographer uboot --port {port}{} --gadget ums` to hand its eMMC to this machine as \
         a disk, or `pyrographer term --port {port}` to type at the prompt yourself.",
        prompt_flag(prompt)
    );
    Ok(())
}

/// RAM-boot a MediaTek chip: BL2 to the BootROM, then the FIP to BL2.
fn uartboot_mediatek(
    port: &str,
    chip: mediatek::Chip,
    (bl2, fip): (&str, &str),
    rates: mediatek::Rates,
    prompt: &str,
    verbose: bool,
    wire_log: Option<&str>,
) -> Run {
    let bl2_bytes = std::fs::read(bl2).map_err(|e| Error::Io(format!("cannot read {bl2}: {e}")))?;
    let fip_bytes = std::fs::read(fip).map_err(|e| Error::Io(format!("cannot read {fip}: {e}")))?;
    let request = mediatek::UartBootRequest {
        chip,
        bl2: &bl2_bytes,
        fip: &fip_bytes,
        rates,
    };

    let plan = mediatek::plan_uart_boot(&request)?;
    print!("{}", render_mediatek_plan(port, &plan));

    let mut render = ProgressRenderer::new("Sending", "Sent");
    let cancel = Cancel::new();
    let line = SerialTransport::open_at(port, chip.console_baud())?;
    eprintln!("Waiting for the BootROM. Power the board on now.");
    let booted = tapped(line, wire_log, |serial| {
        Ok(pollster::block_on(mediatek::uart_boot(
            serial,
            &request,
            prompt,
            &mut |event| render.render(event),
            &mut |event| show_event(verbose, event),
            &mut echo_console,
            &cancel,
        ))?)
    })?;

    println!(
        "\nU-Boot is running in RAM, stopped at its prompt. Nothing was written to the board."
    );
    println!("The BootROM reported {}.", booted.identity);
    println!(
        "U-Boot answers on {port} at {} baud, where `pyrographer uboot --port {port}{}` drives it.",
        chip.console_baud(),
        prompt_flag(prompt)
    );
    println!(
        "Run `pyrographer term --port {port}{}` to type at the prompt yourself.",
        baud_flag(chip.console_baud())
    );
    Ok(())
}

/// Render a MediaTek [`UartBootPlan`](mediatek::UartBootPlan) for a person about to
/// power a board on.
///
/// It names the port, the chip, both files and their rates, and the one thing the
/// person has to do in order: start with the board off.
fn render_mediatek_plan(port: &str, plan: &mediatek::UartBootPlan) -> String {
    let chip = plan.chip;
    format!(
        "\nBooting U-Boot in RAM on an {} board over {port}. Nothing is written to the board.\n\
         \n  \
         BL2          {}, sent to the BootROM at {} baud, run at {:#x}\n  \
         FIP          {}, sent to BL2 at {} baud\n\
         \n\
         The board must be powered off now. Its BootROM listens for a moment after\n\
         power-on, and pyrographer probes for it until it answers.\n\n",
        chip.name().to_ascii_uppercase(),
        human_bytes(plan.bl2_bytes),
        plan.rates.bl2,
        chip.bl2_address(),
        human_bytes(plan.fip_bytes),
        plan.rates.fip,
    )
}

/// How an SPL's header came to be, in the words a plan uses.
fn origin_words(origin: Origin) -> &'static str {
    match origin {
        Origin::Headered => "its header checked",
        Origin::HeaderedHere => "headered here",
    }
}

/// Read a file named by an optional path, keeping the `None` when there is none.
///
/// A recovery's SPL and U-Boot are each optional. This maps over the option and
/// lifts the I/O error out of it.
fn read_optional(path: Option<&str>) -> std::result::Result<Option<Vec<u8>>, CliError> {
    path.map(|p| std::fs::read(p).map_err(|e| Error::Io(format!("cannot read {p}: {e}"))))
        .transpose()
        .map_err(CliError::from)
}

/// Render a [`RecoveryPlan`] for a person about to recover a board.
///
/// It names the port, and what is uploaded and written where. It says where the
/// SPL's backup copy lands. It also states the one fact that sets a StarFive
/// recovery apart from every other write: it is not read back. The protocol
/// cannot read flash, so the plan states that plainly, as a warning.
fn render_recovery_plan(port: &str, plan: &RecoveryPlan) -> String {
    let mut out = format!(
        "\n\
         This will write the boot flash of a StarFive JH7110 board over {port}.\n\
         \n  \
         agent        {}, sent to the BootROM first\n",
        human_bytes(plan.agent_bytes),
    );

    for stage in &plan.stages {
        let origin = match stage.origin {
            Some(origin) => format!(", {}", origin_words(origin)),
            None => String::new(),
        };
        out.push_str(&format!(
            "  {:<12} {} at {:#x}, agent menu entry {}{origin}\n",
            stage.kind.name(),
            human_bytes(stage.image_bytes),
            stage.offset,
            stage.menu_option,
        ));
    }

    if let Some(backup) = plan.describe_backup() {
        out.push_str(&format!("\n{backup}\n"));
    }

    if !plan.verified {
        out.push_str(
            "\n\
             Warning: this write is not read back. The recovery protocol cannot read\n\
             flash. Each block's acknowledgment confirms that the board received it,\n\
             and the agent's verdict that its write finished, not that the flash\n\
             holds it.\n",
        );
    }
    out.push_str("Nothing here can be undone.\n");
    out
}

/// Echo a console transcript to the terminal as it arrives.
///
/// Core never prints, so the CLI passes this to the console verbs as their
/// [`ConsoleSink`]. It writes to **stderr**, because a transcript is what was
/// observed and not what the command answered. `uboot --cmd`'s output and
/// `console`'s verdict go to stdout, where a script reads them.
///
/// `codec::console::text` drops carriage returns and turns the countdown's
/// backspaces into `.`. A transcript piped into a log therefore stays legible,
/// rather than rewriting the line it lands on.
///
/// [`ConsoleSink`]: pyrographer_core::console::ConsoleSink
fn echo_console(bytes: &[u8]) {
    eprint!("{}", console_codec::text(bytes));
    let _ = std::io::stderr().flush();
}

/// Read `--wire-log <file>`, where a serial command writes its wire log.
fn wire_log_option(
    args: &mut pico_args::Arguments,
) -> std::result::Result<Option<String>, CliError> {
    args.opt_value_from_str("--wire-log")
        .map_err(|e| CliError::Usage(format!("--wire-log names a file to write the log to: {e}")))
}

/// The wire log a serial command keeps, when `--wire-log` names a file.
///
/// Each read, write and change of rate is stamped with the time since the log
/// began, which is when the port opened, and rendered by `codec::wire`, the one
/// layout core defines. A log that cannot be written is reported at the end and
/// never stops the session. A recovery stopped for want of its log would cost more
/// than the log saves.
struct WireLog<W: Write> {
    out: Option<W>,
    started: Instant,
    failed: Option<std::io::Error>,
}

impl WireLog<BufWriter<File>> {
    /// Create the log `path` names, or a log that keeps nothing.
    fn create(path: Option<&str>) -> std::result::Result<Self, CliError> {
        let out = match path {
            // A log is the record of one session, so one that exists is refused as
            // any other file the host writes is.
            Some(path) if std::path::Path::new(path).exists() => {
                return Err(CliError::Usage(format!(
                    "{path} already exists, and a wire log never overwrites a file. Name another"
                )));
            }
            Some(path) => Some(BufWriter::new(File::create(path).map_err(|e| {
                Error::Io(format!("cannot create the wire log {path}: {e}"))
            })?)),
            None => None,
        };
        Ok(Self::over(out))
    }
}

impl<W: Write> WireLog<W> {
    /// A log that writes to `out`, or keeps nothing.
    fn over(out: Option<W>) -> Self {
        Self {
            out,
            started: Instant::now(),
            failed: None,
        }
    }

    /// Log one event.
    fn record(&mut self, event: Wire<'_>) {
        if self.failed.is_some() {
            return;
        }
        let Some(out) = &mut self.out else {
            return;
        };
        let lines = wire::render(Some(self.started.elapsed()), &event);
        if let Err(e) = out.write_all(lines.as_bytes()) {
            self.failed = Some(e);
        }
    }

    /// Flush the log and hand back what it wrote to, saying so if any of it was
    /// lost.
    fn finish(mut self) -> Option<W> {
        if self.failed.is_none()
            && let Some(out) = &mut self.out
            && let Err(e) = out.flush()
        {
            self.failed = Some(e);
        }
        if let Some(e) = &self.failed {
            eprintln!("warning: the wire log is incomplete: {e}");
        }
        self.out
    }
}

/// Run `session` over `line`, tapped for the wire log `path` names.
///
/// Every serial command and every Android command goes through here, so each takes
/// `--wire-log` the same way. `line` is a serial port or a USB device. The log is
/// created once the line is open, so a port another program holds leaves no empty
/// log behind.
fn tapped<L, T>(
    line: L,
    path: Option<&str>,
    session: impl FnOnce(&mut Wiretap<'_, L>) -> std::result::Result<T, CliError>,
) -> std::result::Result<T, CliError> {
    let mut log = WireLog::create(path)?;
    let outcome = {
        let mut tap = |event: Wire<'_>| log.record(event);
        let mut serial = Wiretap::new(line, &mut tap);
        session(&mut serial)
    };
    log.finish();
    outcome
}

/// Print one of a transfer's events, for `--verbose`.
///
/// The progress line is rewritten in place, so it is cleared first. The next
/// progress event draws it again under the event.
fn show_event(verbose: bool, event: impl fmt::Display) {
    if !verbose {
        return;
    }
    if std::io::stderr().is_terminal() {
        eprint!("\r{:PROGRESS_WIDTH$}\r", "");
    }
    eprintln!("  {event}");
}

/// Read a repeated pattern option (`--expect`, `--or-fail`) into the bytes it
/// names.
///
/// Matching is byte-oriented. The escapes `codec::console::unescape` defines let
/// a person write a byte the shell would otherwise remove or interpret.
fn pattern_option(
    args: &mut pico_args::Arguments,
    name: &'static str,
) -> std::result::Result<Vec<Vec<u8>>, CliError> {
    let typed: Vec<String> = args
        .values_from_str(name)
        .map_err(|e| CliError::Usage(format!("{name} takes a pattern: {e}")))?;
    typed
        .iter()
        .map(|text| console::pattern(text).map_err(CliError::from))
        .collect()
}

/// A pattern as a person wrote it, for a line a person reads back.
fn show_pattern(pattern: &[u8]) -> String {
    console_codec::text(pattern)
}

/// The serial-line options every console verb shares.
struct LineArgs {
    /// The serial port path: `/dev/ttyUSB0`, `COM3`.
    port: String,
    /// The rate to open it at.
    baud: u32,
    /// How many quiet reads in a row each wait allows.
    reads: u32,
    /// Where to write the wire log, if anywhere.
    wire_log: Option<String>,
}

/// Read `--port`, `--baud`, `--reads`, and `--wire-log`.
fn parse_line(args: &mut pico_args::Arguments) -> std::result::Result<LineArgs, CliError> {
    let port: String = args
        .value_from_str("--port")
        .map_err(|e| CliError::Usage(format!("this needs --port <path>: {e}")))?;
    let baud: u32 = args
        .opt_value_from_str("--baud")
        .map_err(|e| CliError::Usage(format!("--baud takes a rate, like 115200: {e}")))?
        .unwrap_or(DEFAULT_BAUD);
    let reads: u32 = args
        .opt_value_from_str("--reads")
        .map_err(|e| CliError::Usage(format!("--reads takes a count: {e}")))?
        .unwrap_or(console::DEFAULT_READS);

    if reads == 0 {
        return Err(CliError::Usage(
            "--reads must be at least 1. With 0, the command waits for no output".to_string(),
        ));
    }
    let wire_log = wire_log_option(args)?;
    Ok(LineArgs {
        port,
        baud,
        reads,
        wire_log,
    })
}

/// Read `--from-linux`, which names how a running Linux is rebooted into its
/// bootloader. SysRq is the one way there is.
fn from_linux_option(args: &mut pico_args::Arguments) -> std::result::Result<bool, CliError> {
    let method: Option<String> = args
        .opt_value_from_str("--from-linux")
        .map_err(|e| CliError::Usage(format!("--from-linux takes sysrq: {e}")))?;
    match method.as_deref() {
        None => Ok(false),
        Some("sysrq") => Ok(true),
        Some(other) => Err(CliError::Usage(format!(
            "--from-linux takes sysrq, the one way pyrographer reboots a running Linux, not \
             {other:?}"
        ))),
    }
}

/// Read `--interrupt-at`, the moment the first Ctrl-C goes out.
fn interrupt_at_option(
    args: &mut pico_args::Arguments,
) -> std::result::Result<InterruptAt, CliError> {
    let word: Option<String> = args
        .opt_value_from_str("--interrupt-at")
        .map_err(|e| CliError::Usage(format!("--interrupt-at takes start or countdown: {e}")))?;
    match word {
        Some(word) => Ok(InterruptAt::parse(&word)?),
        None => Ok(InterruptAt::default()),
    }
}

/// Read `--interrupt`, the keys that answer the countdown.
fn interrupt_keys_option(
    args: &mut pico_args::Arguments,
) -> std::result::Result<InterruptKeys, CliError> {
    let spec: Option<String> = args.opt_value_from_str("--interrupt").map_err(|e| {
        CliError::Usage(format!(
            "--interrupt takes keys separated by commas, as in ctrl-c,z,h: {e}"
        ))
    })?;
    match spec {
        Some(spec) => Ok(InterruptKeys::parse(&spec)?),
        None => Ok(InterruptKeys::default()),
    }
}

/// What `console` reads off the command line.
struct ConsoleArgs {
    line: LineArgs,
    expect: Vec<Vec<u8>>,
    fail: Vec<Vec<u8>>,
}

/// Read `console`'s port and patterns.
fn parse_console(args: &mut pico_args::Arguments) -> std::result::Result<ConsoleArgs, CliError> {
    let expect = pattern_option(args, "--expect")?;
    let fail = pattern_option(args, "--or-fail")?;
    let line = parse_line(args)?;

    if expect.is_empty() && fail.is_empty() {
        return Err(CliError::Usage(
            "console needs a pattern to watch for: --expect <pattern>, or --or-fail <pattern> \
             for the text that means the board reported a failure"
                .to_string(),
        ));
    }
    Ok(ConsoleArgs { line, expect, fail })
}

/// Watch a serial console for the text that says it worked, or that it did not.
///
/// This is the passive half of the console. It needs no prompt, no echo
/// handling, and no login or credentials. A node that runs its own self-test at
/// boot needs this from a host: the node prints its verdict, and this command
/// reads it.
///
/// **It reports what appeared, and does not assert a result.** An `--or-fail`
/// pattern exits non-zero, as an unattended run needs, but the message says only
/// what was seen. A budget spent with nothing matching is reported as the pattern
/// not appearing, not as a board failure. The cause can be any of these:
///
/// - A failure
/// - A slow boot
/// - A wrong baud rate
/// - A console on another UART
fn cmd_console(mut args: pico_args::Arguments) -> Run {
    let ConsoleArgs { line, expect, fail } = parse_console(&mut args)?;
    no_more(args)?;

    let cancel = Cancel::new();
    let port = SerialTransport::open_at(&line.port, line.baud)?;
    let watched = tapped(port, line.wire_log.as_deref(), |serial| {
        Ok(pollster::block_on(console::watch(
            serial,
            &expect,
            &fail,
            line.reads,
            &mut echo_console,
            &cancel,
        ))?)
    })?;

    let seen = show_pattern(&watched.pattern);
    match watched.seen {
        Seen::Expected => {
            println!("\nSaw \"{seen}\" on {}.", line.port);
            Ok(())
        }
        // A finding, not a fault: the board answered, and what it said was the
        // thing being watched for. Non-zero, because that is what it is for.
        Seen::Failed => Err(CliError::Finding(format!(
            "\nSaw \"{seen}\" on {}, the pattern that means the board reported a failure.",
            line.port
        ))),
    }
}

/// Which of `uboot`'s four forms was asked for.
///
/// Exactly one is taken, as `db` takes `--loader` or the raw
/// `--code471`/`--code472` stages and never both.
enum UbootAction {
    /// Start a gadget on the named block device.
    Gadget(Gadget, GadgetDevice),
    /// Set `boot_targets` for one boot, and boot.
    BootFrom(String),
    /// Type one line at the prompt and print what came back.
    Command(String),
    /// Copy a range of RAM to a file with `md.b`, each chunk checked by `crc32`.
    Capture {
        /// The first address.
        address: u64,
        /// How many bytes.
        len: u64,
        /// The file the bytes land in.
        path: String,
        /// The rate the console runs at for the capture, and goes back from once
        /// it ends, or `None` to stay at the line's own.
        at_baud: Option<u32>,
    },
}

/// What `uboot` reads off the command line.
struct UbootArgs {
    line: LineArgs,
    /// The prompt to match. Boards use different prompts, so this is a parameter.
    prompt: String,
    /// When the first Ctrl-C goes out.
    interrupt_at: InterruptAt,
    /// The keys that answer the countdown.
    interrupt_keys: InterruptKeys,
    /// Reboot a running Linux by SysRq before reaching the prompt.
    from_linux: bool,
    action: UbootAction,
    /// Skip the confirmation a boot override asks for.
    yes: bool,
    /// Produce the boot-override plan and stop.
    dry_run: bool,
}

/// Read `uboot`'s port, prompt, and the one form it was asked for.
fn parse_uboot(args: &mut pico_args::Arguments) -> std::result::Result<UbootArgs, CliError> {
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");

    let gadget: Option<String> = args
        .opt_value_from_str("--gadget")
        .map_err(|e| CliError::Usage(format!("--gadget names a gadget, rockusb or ums: {e}")))?;
    let gadget_dev: Option<String> = args
        .opt_value_from_str("--gadget-dev")
        .map_err(|e| CliError::Usage(format!("--gadget-dev names a device, like mmc:0: {e}")))?;
    let boot_from: Option<String> = args
        .opt_value_from_str("--boot-from")
        .map_err(|e| CliError::Usage(format!("--boot-from names a boot order: {e}")))?;
    let command: Option<String> = args
        .opt_value_from_str("--cmd")
        .map_err(|e| CliError::Usage(format!("--cmd takes one command line: {e}")))?;
    let capture: Option<u64> = args
        .opt_value_from_fn("--capture", tftp::hex_address)
        .map_err(|e| CliError::Usage(format!("--capture takes a RAM address: {e}")))?;
    let length: Option<u64> = args
        .opt_value_from_fn("--length", tftp::hex_address)
        .map_err(|e| CliError::Usage(format!("--length takes a byte count: {e}")))?;
    let out: Option<String> = args
        .opt_value_from_str("--out")
        .map_err(|e| CliError::Usage(format!("--out names the file to write: {e}")))?;
    let at_baud: Option<u32> = args
        .opt_value_from_str("--capture-baud")
        .map_err(|e| CliError::Usage(format!("--capture-baud takes a baud rate: {e}")))?;

    let prompt: String = args
        .opt_value_from_str("--prompt")
        .map_err(|e| CliError::Usage(format!("--prompt takes the prompt to match: {e}")))?
        .unwrap_or_else(|| pyrographer_core::uboot::DEFAULT_PROMPT.to_string());

    let named = [
        gadget.is_some(),
        boot_from.is_some(),
        command.is_some(),
        capture.is_some(),
    ]
    .iter()
    .filter(|named| **named)
    .count();
    if named != 1 {
        return Err(CliError::Usage(
            "uboot does one of four things, and takes exactly one of them: --gadget <gadget>, \
             --boot-from <targets>, --cmd <line>, or --capture <address>"
                .to_string(),
        ));
    }
    if capture.is_none() && (length.is_some() || out.is_some() || at_baud.is_some()) {
        return Err(CliError::Usage(
            "--length, --out and --capture-baud say what --capture reads, where it goes and how \
             fast, so they require --capture"
                .to_string(),
        ));
    }
    if at_baud == Some(0) {
        return Err(CliError::Usage(
            "--capture-baud takes a rate above zero, such as 115200".to_string(),
        ));
    }
    if gadget_dev.is_some() && gadget.is_none() {
        return Err(CliError::Usage(
            "--gadget-dev names the block device a gadget exposes, so it requires --gadget"
                .to_string(),
        ));
    }

    let action = if let Some(gadget) = gadget {
        let gadget = Gadget::parse(&gadget)?;
        let device = match gadget_dev.as_deref() {
            Some(spec) => GadgetDevice::parse(spec)?,
            None => GadgetDevice::default(),
        };
        UbootAction::Gadget(gadget, device)
    } else if let Some(targets) = boot_from {
        UbootAction::BootFrom(targets)
    } else if let Some(address) = capture {
        let (Some(len), Some(path)) = (length, out) else {
            return Err(CliError::Usage(
                "--capture needs --length <hex>, how many bytes to read, and --out <file>, where \
                 they go"
                    .to_string(),
            ));
        };
        if len == 0 {
            return Err(CliError::Usage(
                "--length must be at least 1 byte".to_string(),
            ));
        }
        UbootAction::Capture {
            address,
            len,
            path,
            at_baud,
        }
    } else {
        UbootAction::Command(command.expect("exactly one form was named"))
    };

    let interrupt_at = interrupt_at_option(args)?;
    let interrupt_keys = interrupt_keys_option(args)?;
    let from_linux = from_linux_option(args)?;
    // A plan is made, and a confirmation asked for, by a boot override and by a
    // reboot of the board's Linux. The other forms act at once. A `--dry-run`
    // dropped on one would leave a person believing nothing was sent.
    if (dry_run || yes) && !matches!(action, UbootAction::BootFrom(_)) && !from_linux {
        return Err(CliError::Usage(format!(
            "{} has nothing to stop or to answer here. --gadget, --cmd and --capture act as soon \
             as the prompt is found, with no plan and no question. Only --boot-from and \
             --from-linux have one",
            if dry_run { "--dry-run" } else { "--yes" }
        )));
    }
    let line = parse_line(args)?;
    Ok(UbootArgs {
        line,
        prompt,
        interrupt_at,
        interrupt_keys,
        from_linux,
        action,
        yes,
        dry_run,
    })
}

/// How many reads to spend watching a board get under way after `boot`.
///
/// It is long enough for a person to see the first banners, and short enough that
/// the command ends instead of acting as a terminal.
const BOOT_WATCH_READS: u32 = 6;

/// Copy `len` bytes of the board's RAM from `address` to `path`, continuing its
/// `.partial` when `resume` is set, and say what landed.
///
/// The file lands as `dump`'s does: under `<path>.partial`, renamed over `<path>`
/// only once whole, with its SHA-256 printed.
fn capture_to_file<S: Serial>(
    uboot: &mut UBoot<S>,
    address: u64,
    len: u64,
    path: &str,
    resume: bool,
    cancel: &Cancel,
) -> std::result::Result<(), CliError> {
    let partial = landing::partial_of(path);
    let held = if resume {
        HeldCapture::open(std::path::Path::new(&partial), len).map_err(|error| match error {
            Error::InvalidRequest(why) => CliError::Usage(format!(
                "{why}. Pass --force in place of --resume to start over"
            )),
            other => other.into(),
        })?
    } else {
        None
    };
    let (landing, from) = match held {
        Some(held) => (
            Landing::continuing(path, held.file, held.hasher),
            held.resume,
        ),
        None => (Landing::at(path), Resume::default()),
    };
    let mut out = SyncWriter::new(landing);
    if from.held > 0 {
        eprintln!(
            "Continuing {partial}. The board's crc32 must vouch for the {} it holds \
             before anything more is read.",
            human_bytes(from.held)
        );
    } else if resume {
        eprintln!("There is no capture to continue, so this one starts at the beginning.");
    }
    eprintln!(
        "Reading {} of RAM from {:#x} with md.b. The bytes go to the file, and none \
         are shown.",
        human_bytes(len - from.held),
        address + from.held
    );
    let mut render = ProgressRenderer::new("Reading", "Read");
    let outcome = pollster::block_on(uboot.resume_capture(
        address,
        len,
        from,
        &mut out,
        &mut |event| render.render(event),
        // What md.b prints is the bytes themselves, which can be a
        // board's secrets, so none of it reaches the terminal.
        &mut |_| {},
        cancel,
    ));
    let captured = match outcome {
        Ok(captured) => captured,
        Err(error @ Error::ResumeMismatch { .. }) => {
            eprintln!(
                "Warning: nothing more was read into {partial}. Pass --force in place \
                 of --resume to start over."
            );
            return Err(error.into());
        }
        Err(error) => {
            if out.into_inner().kept().is_some() {
                eprintln!(
                    "Warning: the capture did not finish. What was read is in {partial}, \
                     and {path} was left as it was. Run the same command with --resume \
                     to continue it."
                );
            }
            return Err(error.into());
        }
    };
    let digest = out.into_inner().land()?;

    println!(
        "Wrote {path}: {} of RAM from {address:#x}.",
        human_bytes(len)
    );
    if captured.held > 0 {
        println!(
            "The first {} were held from an earlier run, and the board's own crc32 \
             vouched for them.",
            human_bytes(captured.held)
        );
    }
    if captured.held < captured.bytes {
        println!("Every chunk agreed with {}.", captured.check.describe());
    }
    if captured.retries > 0 {
        println!(
            "{} chunk reads disagreed at first and were read again.",
            captured.retries
        );
    }
    println!("SHA-256:      {}", hex_lower(&digest));
    println!(
        "CRC-32:       {:08x}, the value `crc32 {address:#x} {len:#x}` prints on the \
         board",
        captured.crc32
    );
    Ok(())
}

/// Drive a U-Boot prompt over a serial line.
///
/// Every form starts the same way. It opens the port, interrupts the autoboot,
/// and reaches the prompt. The interrupt is Ctrl-C, which closes a boot menu
/// without running an entry and is idempotent against a board already at a
/// prompt. The one form that was named then runs.
fn cmd_uboot(mut args: pico_args::Arguments) -> Run {
    let force = args.contains("--force");
    let resume = args.contains("--resume");
    let UbootArgs {
        line,
        prompt,
        interrupt_at,
        interrupt_keys,
        from_linux,
        action,
        yes,
        dry_run,
    } = parse_uboot(&mut args)?;
    no_more(args)?;

    // A capture's file is guarded as `dump` guards its own: refused up front if it
    // exists, written under `.partial`, and renamed only once whole. A `.partial`
    // holds checked chunks of a capture that stopped, so it is continued with
    // --resume or replaced with --force, and never replaced unasked.
    if let UbootAction::Capture { path, .. } = &action {
        if !force && std::path::Path::new(path).exists() {
            return Err(CliError::Usage(format!(
                "{path} already exists. Pass --force to overwrite it"
            )));
        }
        landing::check_directory(path)?;
        let partial = landing::partial_of(path);
        if !force && !resume && std::path::Path::new(&partial).exists() {
            return Err(CliError::Usage(format!(
                "{partial} holds a capture that did not finish. Pass --resume to continue it, \
                 or --force to start over"
            )));
        }
    } else if force || resume {
        return Err(CliError::Usage(
            "--force and --resume say what --capture does with its file, so they require \
             --capture"
                .to_string(),
        ));
    }

    // A reboot of a running Linux is agreed to before the port opens, because it
    // stops every program on the board.
    let reboot = if from_linux {
        let plan = LinuxReboot::plan();
        println!(
            "\nThis will reboot the Linux on {}.\n\n{}\n",
            line.port,
            plan.describe()
        );
        if dry_run {
            println!("Dry run: nothing was sent.");
            return Ok(());
        }
        if !confirmed_that(yes, NO_TERMINAL_FOR_SYSRQ)? {
            println!("Nothing was sent.");
            return Ok(());
        }
        Some(plan.confirm())
    } else {
        None
    };

    let cancel = Cancel::new();
    let port = SerialTransport::open_at(&line.port, line.baud)?;
    tapped(port, line.wire_log.as_deref(), |serial| {
        let mut uboot = UBoot::new(serial)
            .with_prompt(&prompt)
            .with_reads(line.reads)
            .with_interrupt_at(interrupt_at)
            .with_interrupt_keys(interrupt_keys);

        if let Some(confirmed) = reboot {
            let rebooted =
                pollster::block_on(uboot.reboot_linux(confirmed, &mut echo_console, &cancel))?;
            eprintln!("\n{}", rebooted.describe());
        }
        pollster::block_on(uboot.interrupt_autoboot(&mut echo_console, &cancel))?;
        eprintln!("\nAt the prompt.");

        match action {
            UbootAction::Gadget(gadget, device) => {
                let sent = pollster::block_on(uboot.start_gadget(
                    gadget,
                    &device,
                    &mut echo_console,
                    &cancel,
                ))?;
                println!("\nRan `{sent}`. The gadget is running, so the prompt does not return.");
                match gadget {
                    Gadget::Rockusb => println!("Run `pyrographer list` to find the board on USB."),
                    Gadget::Ums => println!(
                        "Run `pyrographer list --blocks` to find the board's flash as a disk."
                    ),
                }
                Ok(())
            }

            UbootAction::Command(command) => {
                let output = pollster::block_on(uboot.run(&command, &mut echo_console, &cancel))?;
                // The answer goes to stdout, where a script reads it; the transcript
                // went to stderr on the way past, and so does the next step.
                println!("{}", console_codec::text(&output));
                eprintln!(
                    "The board is at its prompt. `pyrographer term --port {}{}` types at it.",
                    line.port,
                    baud_flag(line.baud)
                );
                Ok(())
            }

            UbootAction::Capture {
                address,
                len,
                path,
                at_baud,
            } => {
                // A faster console for the capture, and the line's own rate after
                // it, whether the capture finished or not.
                let switched = match at_baud {
                    Some(rate) if rate != line.baud => {
                        eprintln!(
                            "Switching the console to {rate} baud for the capture. U-Boot keeps \
                             the rate in RAM, and it goes back to {} baud afterward.",
                            line.baud
                        );
                        pollster::block_on(uboot.switch_baud(rate, &mut echo_console, &cancel))?;
                        eprintln!(
                            "\nThe console is at {rate} baud. Stopped with Ctrl-C, it stays there: \
                             pass --baud {rate} to the next command, --resume included, or \
                             power-cycle the board."
                        );
                        true
                    }
                    _ => false,
                };
                let outcome = capture_to_file(&mut uboot, address, len, &path, resume, &cancel);
                if switched {
                    // A capture that failed still gets the line's rate back. Ctrl-C
                    // ends the process before this, which is what was said above.
                    match pollster::block_on(uboot.restore_baud(line.baud, &mut echo_console)) {
                        Ok(()) => eprintln!("\nThe console is back at {} baud.", line.baud),
                        Err(error) => eprintln!(
                            "\nWarning: the console did not go back to {} baud: {error}. A power \
                             cycle brings it back, because nothing was saved.",
                            line.baud
                        ),
                    }
                }
                outcome
            }

            UbootAction::BootFrom(targets) => {
                let plan = pollster::block_on(uboot.plan_boot_override(
                    &targets,
                    &mut echo_console,
                    &cancel,
                ))?;
                show_plan(&render_boot_plan(&line.port, &plan), !yes && !dry_run);

                if dry_run {
                    println!(
                        "Dry run: the board was asked what it boots from, and nothing was set."
                    );
                    return Ok(());
                }
                if !confirmed_that(yes, NO_TERMINAL_FOR_BOOT)? {
                    println!("Nothing was changed.");
                    return Ok(());
                }

                pollster::block_on(async {
                    uboot
                        .boot_override(plan.confirm(), &mut echo_console, &cancel)
                        .await?;
                    // What the board says as it comes up. Best-effort: the override
                    // has already gone out, so a line that goes quiet here is the
                    // board booting, not a failure of the thing that was asked for.
                    let _ = uboot
                        .drain(BOOT_WATCH_READS, &mut echo_console, &cancel)
                        .await;
                    Ok::<(), Error>(())
                })?;

                println!("\nThe board is booting from {targets}, for this boot only.");
                println!("Nothing was saved, so the next reset restores the order it had.");
                Ok(())
            }
        }
    })
}

/// The `--prompt` a command line needs to find a U-Boot whose prompt is `prompt`:
/// nothing for the default.
fn prompt_flag(prompt: &str) -> String {
    if prompt == pyrographer_core::uboot::DEFAULT_PROMPT {
        String::new()
    } else {
        format!(" --prompt '{prompt}'")
    }
}

/// The `--baud` a command line needs to open a port at `baud`: nothing for the
/// default rate.
fn baud_flag(baud: u32) -> String {
    if baud == DEFAULT_BAUD {
        String::new()
    } else {
        format!(" --baud {baud}")
    }
}

/// Render a [`BootPlan`] for a person about to change what a board boots from.
///
/// It shows what the board boots from now beside what this would set. It also
/// states what sets this override apart from every other write in pyrographer:
/// it is not saved. It is confirmed with a plain yes rather than a typed
/// coordinate, because there is no second board and nothing is overwritten.
fn render_boot_plan(port: &str, plan: &BootPlan) -> String {
    let mut out = format!(
        "\n\
         This will change what the board on {port} boots from, for one boot.\n\
         \n  \
         boots from now   {}\n  \
         would boot from  {}\n",
        match &plan.current {
            Some(current) => current.clone(),
            None => "(this build sets no boot_targets at all)".to_string(),
        },
        plan.targets,
    );

    if plan.is_no_change() {
        out.push_str("\nThat is the order it already boots in, so this changes nothing.\n");
    }
    if !plan.persistent {
        out.push_str(
            "\n\
             Note: the change is not saved. U-Boot keeps its environment in RAM until\n\
             `saveenv` writes it to storage, and the override never sends `saveenv`. The\n\
             board's own boot order is untouched, and the next reset restores it. The\n\
             board boots immediately after the order is set.\n",
        );
    }
    out
}

/// How a person names the device to act on.
///
/// There are three spellings, for three kinds of device. A board is named by the
/// bus and address the operating system gave it, exactly as `list` prints them.
/// Naming one is copying a column, not composing it. It is deliberately not named
/// by product ID, because two identical boards share one, and telling them apart
/// is why the selector exists. A block device is named by its node, such as
/// `/dev/sdb`, the name the rest of the machine already uses for it. A flash
/// behind a bootloader prompt is named by the medium and the serial port the
/// prompt is on, `ecnt@/dev/ttyUSB0`, because a serial line does not say what is
/// on its far end.
///
/// A medium's name begins with a letter and carries an `@`. A bus and address
/// begins with a digit, and a device node with a slash.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceSelector {
    /// A board on the USB bus, by bus and address.
    Usb {
        /// The bus, as `list` prints it: `003`.
        bus_id: String,
        /// The address on that bus.
        device_address: u8,
    },
    /// A block device the host operating system also owns, by its node path.
    Block(String),
    /// The vendor flash behind an EcoNet stock loader's `ECNT> ` prompt, by the
    /// serial port the prompt is on.
    Ecnt(String),
}

impl DeviceSelector {
    /// Whether this names `device`.
    fn names(&self, device: &DeviceInfo) -> bool {
        match self {
            DeviceSelector::Usb {
                bus_id,
                device_address,
            } => device.bus_id == *bus_id && device.device_address == *device_address,
            DeviceSelector::Block(_) | DeviceSelector::Ecnt(_) => false,
        }
    }
}

impl std::str::FromStr for DeviceSelector {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s.starts_with('/') {
            return Ok(DeviceSelector::Block(s.to_string()));
        }
        if let Some((medium, port)) = s.split_once('@') {
            return match medium {
                "ecnt" if !port.is_empty() => Ok(DeviceSelector::Ecnt(port.to_string())),
                "ecnt" => Err(format!("'{s}' names no serial port after the @")),
                _ => Err(format!(
                    "'{medium}' is not a medium pyrographer drives at a bootloader prompt. It \
                     drives ecnt, the vendor flash behind an EcoNet stock loader, as in \
                     ecnt@/dev/ttyUSB0"
                )),
            };
        }
        let (bus_id, address) = s.split_once(':').ok_or_else(|| {
            format!(
                "'{s}' is neither a bus and an address, as in 003:12, nor a block device node, \
                 as in /dev/sdb"
            )
        })?;
        let device_address = address
            .parse()
            .map_err(|_| format!("'{address}' is not a device address"))?;

        Ok(DeviceSelector::Usb {
            bus_id: bus_id.to_string(),
            device_address,
        })
    }
}

impl fmt::Display for DeviceSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeviceSelector::Usb {
                bus_id,
                device_address,
            } => write!(f, "{bus_id}:{device_address}"),
            DeviceSelector::Block(node) => write!(f, "{node}"),
            DeviceSelector::Ecnt(port) => write!(f, "ecnt@{port}"),
        }
    }
}

/// Read a `--device` option, if there is one.
///
/// It must be read before the positional arguments. pico-args takes free
/// arguments from the front of whatever is left, so an option still in the vector
/// would be read as a free argument.
fn device_option(
    args: &mut pico_args::Arguments,
) -> std::result::Result<Option<DeviceSelector>, CliError> {
    args.opt_value_from_str("--device").map_err(|e| {
        CliError::Usage(format!(
            "--device names a board as bus:address, a disk as /dev/sdb, or a flash behind a \
             bootloader prompt as ecnt@<port>: {e}"
        ))
    })
}

/// The device a verb acts on, once it has been chosen.
///
/// The three kinds differ in who else uses them. A board in a bootstrap mode is
/// pyrographer's alone, and nothing else on the host addresses it. A block device
/// is shared with the operating system, which mounts filesystems on it and caches
/// its sectors. It is the only target on which a mistake destroys the machine
/// pyrographer is running on, rather than the board.
///
/// The three share the agent. [`FlashAgent::Block`] carries no transport, and
/// [`FlashAgent::UBoot`] carries the native serial line, so all three open into the
/// same `FlashAgent<UsbTransport>`. Every verb in this file is written once for
/// all of them.
///
/// The third is a flash behind a bootloader prompt, which pyrographer reaches by
/// typing at the prompt. Like a disk, it is never chosen by default.
enum Chosen {
    /// A board on the USB bus.
    Usb(DeviceInfo),
    /// A block device the host operating system also owns.
    Block(BlockDevice),
    /// The vendor flash behind an EcoNet stock loader, by its serial port.
    Ecnt(String),
}

impl Chosen {
    /// The `Device:` heading a command prints before it does anything.
    fn describe(&self) -> String {
        match self {
            Chosen::Usb(device) => format!(
                "Device:       {:04x}:{:04x} ({})\n",
                device.vendor_id,
                device.product_id,
                device.mode.name()
            ),
            Chosen::Block(device) => {
                let model = device
                    .model
                    .as_deref()
                    .map(|m| format!("  {m}"))
                    .unwrap_or_default();
                let mut out = format!(
                    "Device:       {}{model}  {} ({})\n",
                    device.node,
                    human_bytes(device.bytes),
                    device.bus.name(),
                );
                // What the open compares again, so two identical cards can be
                // told apart where the kernel reaches the card itself.
                if let Some(serial) = &device.serial {
                    out.push_str(&format!("Serial:       {serial}\n"));
                }
                // Said before anything runs, because it is the difference
                // between this target and every other one: somebody else is
                // using it. The open is what refuses; this is what explains the
                // refusal before it arrives.
                if !device.mounts.is_empty() {
                    out.push_str(&format!("Mounted:      {}\n", device.mounts.join(", ")));
                }
                out
            }
            Chosen::Ecnt(port) => {
                format!("Device:       the vendor flash behind the stock loader on {port}\n")
            }
        }
    }

    /// Open the device and build the agent every verb takes.
    ///
    /// A disk is opened for the **widest access it allows**. That is read and
    /// write where nothing refuses a write to it, and read only where something
    /// does. It lets `dump` image a card with its lock switch on. Such a card is
    /// the safest thing there is to image, and a common reason to reach for this
    /// tool. `flash` on the same card is still refused by
    /// [`pyrographer_core::verbs::write_refusal`], in the sentence that says why.
    ///
    /// The refusal is made at the plan instead of at the open. A write still meets
    /// every guard `block::write_refusal` names, before anything is confirmed.
    ///
    /// `block::open` also lists the disk again. If the disk is not the one
    /// `choose_block` described, the open refuses it. In the CLI, the gap between
    /// listing and opening is milliseconds. In the window, it lasts as long as a
    /// person looks at the screen. `sdb` can be reassigned in either gap, so the
    /// check lives in one place for both.
    async fn open(&self) -> Result<FlashAgent<UsbTransport>> {
        match self {
            Chosen::Usb(device) => open_loader(device).await,
            // Not async, and not awaited: opening a file is a syscall that
            // returns. The seam is async because a USB device's is.
            Chosen::Block(device) => Ok(FlashAgent::Block(blockcli::open(device)?)),
            Chosen::Ecnt(port) => open_ecnt(port).await,
        }
    }

    /// Open the device for a verb that only reads: `info`, `partitions`, `dump`,
    /// `verify`, and a clone's source.
    ///
    /// A disk is opened for reading alone. A board's loader has no such mode, so
    /// it opens as [`open`](Self::open) does.
    async fn open_to_read(&self) -> Result<FlashAgent<UsbTransport>> {
        match self {
            Chosen::Block(device) => Ok(FlashAgent::Block(blockcli::open_to_read(device)?)),
            _ => self.open().await,
        }
    }

    /// The USB board this names, for the commands that can only mean one.
    ///
    /// These commands speak a vendor protocol to a board:
    ///
    /// - `chipver`
    /// - `storage`
    /// - `reset`
    /// - `db`
    /// - `usbboot`
    ///
    /// A block device runs no such protocol, so it has nothing to ask and nothing
    /// to answer. Naming one for these commands is a usage error. It is refused
    /// here in one place, rather than producing an empty answer in five.
    fn usb(&self, verb: &str) -> std::result::Result<&DeviceInfo, CliError> {
        match self {
            Chosen::Usb(device) => Ok(device),
            Chosen::Block(device) => Err(CliError::Usage(format!(
                "`{verb}` speaks a vendor protocol to a board, and `{}` is a block device the \
                 operating system owns. There is no loader on it to ask.",
                device.node
            ))),
            Chosen::Ecnt(port) => Err(CliError::Usage(format!(
                "`{verb}` speaks a USB protocol to a board, and ecnt@{port} is a bootloader \
                 prompt on a serial line"
            ))),
        }
    }
}

/// Open the vendor flash behind the stock loader on `port`, from a power-on.
///
/// The loader names its flash only in its boot banner, so the board is powered on
/// while this waits. Its boot log is shown as it arrives. Nothing typed after the
/// prompt is shown, because what `md.b` prints is the flash's contents.
async fn open_ecnt(port: &str) -> Result<FlashAgent<UsbTransport>> {
    let serial = SerialTransport::open_at(port, DEFAULT_BAUD)?;
    eprintln!(
        "Power the board on now. pyrographer waits for the stock loader's boot banner on \
         {port} and stops its countdown."
    );
    let agent = UBootAgent::open_vendor_flash(serial, &mut echo_console, &Cancel::new()).await?;
    eprintln!();
    eprintln!("Opened: {}", agent.vendor_flash().identity());
    Ok(FlashAgent::UBoot(Box::new(agent)))
}

/// The block layer, where there is one.
///
/// The Block backend runs on Linux only, and this module is the one place the CLI
/// says so. Every other platform builds the same command surface, and refuses at
/// the open with a sentence. A flag hidden behind a `cfg` would leave a person
/// wondering whether they typed it wrong.
mod blockcli {
    use pyrographer_core::Result;
    use pyrographer_core::block::BlockDevice;

    #[cfg(all(target_os = "linux", not(target_arch = "wasm32")))]
    pub fn list() -> Result<Vec<BlockDevice>> {
        pyrographer_core::block::list()
    }

    #[cfg(all(target_os = "linux", not(target_arch = "wasm32")))]
    pub fn open(device: &BlockDevice) -> Result<pyrographer_core::block::BlockAgent> {
        pyrographer_core::block::open(device)
    }

    /// Open for reading alone. A read verb holds no write permission, so closing
    /// it raises no change event that a desktop answers by probing the card again
    /// and mounting it.
    #[cfg(all(target_os = "linux", not(target_arch = "wasm32")))]
    pub fn open_to_read(device: &BlockDevice) -> Result<pyrographer_core::block::BlockAgent> {
        pyrographer_core::block::open_for(device, pyrographer_core::block::Access::Read)
    }

    /// The refusal both halves give where there is no backend.
    ///
    /// An empty list would say *this machine has no disks*, which is false. It
    /// would send a person looking for the disk they can see, instead of telling
    /// them the backend is not built on this platform.
    #[cfg(not(all(target_os = "linux", not(target_arch = "wasm32"))))]
    fn unbuilt<T>() -> Result<T> {
        Err(pyrographer_core::Error::NotImplemented(
            "the Block backend is built for Linux only. On this platform, it is not measured \
             whether an exclusive open is enforced, or whether a read-back comes from the device \
             or a cache. pyrographer does not offer a write without those guarantees",
        ))
    }

    #[cfg(not(all(target_os = "linux", not(target_arch = "wasm32"))))]
    pub fn list() -> Result<Vec<BlockDevice>> {
        unbuilt()
    }

    #[cfg(not(all(target_os = "linux", not(target_arch = "wasm32"))))]
    pub fn open(_device: &BlockDevice) -> Result<pyrographer_core::block::BlockAgent> {
        unbuilt()
    }

    #[cfg(not(all(target_os = "linux", not(target_arch = "wasm32"))))]
    pub fn open_to_read(_device: &BlockDevice) -> Result<pyrographer_core::block::BlockAgent> {
        unbuilt()
    }
}

/// The device to act on: the one named, or the only board there is.
///
/// With nothing named and one board connected, that board is what was meant.
/// With nothing named and several connected, the CLI cannot know which was
/// intended. That is a usage error for the person at the keyboard to resolve, so
/// the error lists what is connected, in the form `--device` takes.
///
/// **A block device is never chosen by default, whatever the count.** Every
/// machine has disks. On a laptop with one, "the only device there is" is the
/// disk the system is running from. Only a block device a person names is acted
/// on.
fn choose_target(selector: Option<&DeviceSelector>) -> std::result::Result<Chosen, CliError> {
    match selector {
        Some(DeviceSelector::Block(node)) => choose_block(node).map(Chosen::Block),
        // A port is opened, not listed: what answers on it is found out at the open.
        Some(DeviceSelector::Ecnt(port)) => Ok(Chosen::Ecnt(port.clone())),
        _ => choose_device(selector).map(Chosen::Usb),
    }
}

/// The block device with this node, out of the ones the kernel lists.
///
/// The node is matched exactly. A near miss is a usage error that lists the
/// devices there are, in the form `--device` takes. That list matters more on
/// this backend than elsewhere. The failure it prevents is a person typing the
/// name of a disk that is not the one in their hand.
fn choose_block(node: &str) -> std::result::Result<BlockDevice, CliError> {
    let devices = blockcli::list()?;
    if let Some(found) = devices.iter().find(|device| device.node == node) {
        return Ok(found.clone());
    }
    if devices.is_empty() {
        return Err(CliError::Usage(format!(
            "no block devices are listed, so `{node}` is not one of them"
        )));
    }
    Err(CliError::Usage(format!(
        "`{node}` is not a block device on this machine. These are:\n{}",
        block_lines(&devices)
    )))
}

/// The block devices, one to a line, named the way `--device` names them.
fn block_lines(devices: &[BlockDevice]) -> String {
    devices
        .iter()
        .map(|device| {
            // The note says what is refused, not that the device is. A
            // write-protected card takes no write and reads perfectly, and
            // "[refused]" beside it would send somebody looking for a fault in
            // the one thing that is working.
            let refusal = match block::write_refusal(device) {
                Some(_) if device.system_disks_unknown => "  [refused: system disks unknown]",
                Some(_) if device.carries_running_system => "  [refused: running system]",
                Some(_) if device.read_only => "  [read-only: no write]",
                Some(_) => "  [no write]",
                None if device.is_mounted() => "  [mounted]",
                None => "",
            };
            // An eMMC's boot and replay-protected areas are disks of their own to
            // the kernel, and the same chip as the user area beside them.
            let area = device
                .emmc_area()
                .map(|(card, area)| format!("  [{area} of {card}]"))
                .unwrap_or_default();
            // Trimmed, because the bus column is padded for the note that
            // follows it and a device with no note would otherwise carry the
            // padding to the end of the line.
            format!(
                "  {:<14} {:>10}  {:<8}{}{}",
                device.node,
                human_bytes(device.bytes),
                device.bus.name(),
                area,
                refusal
            )
            .trim_end()
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The USB board to act on: the one named, or the only one there is.
fn choose_device(selector: Option<&DeviceSelector>) -> std::result::Result<DeviceInfo, CliError> {
    let mut devices = verbs::list()?;

    // Nothing connected is a device problem, not a usage one, whether or not a
    // device was named -- and it is the one that carries the hint about the udev
    // rule, which is the likeliest reason a board that *is* plugged in does not
    // appear here.
    if devices.is_empty() {
        return Err(Error::DeviceNotFound.into());
    }

    let Some(selector) = selector else {
        return match devices.len() {
            1 => Ok(devices.remove(0)),
            n => Err(CliError::Usage(format!(
                "{n} devices are connected and none was named. Pass --device to say which:\n{}",
                connected(&devices)
            ))),
        };
    };

    devices
        .iter()
        .position(|device| selector.names(device))
        .map(|at| devices.remove(at))
        .ok_or_else(|| {
            CliError::Usage(format!(
                "no connected device is {selector}. These are connected:\n{}",
                connected(&devices)
            ))
        })
}

/// The connected devices, one to a line, named the way `--device` names them.
///
/// It is only called with at least one device. No device at all is
/// [`Error::DeviceNotFound`], which carries a hint this list does not.
fn connected(devices: &[DeviceInfo]) -> String {
    devices
        .iter()
        .map(|device| {
            format!(
                "  {}:{}  {:04x}:{:04x}  {}",
                device.bus_id,
                device.device_address,
                device.vendor_id,
                device.product_id,
                device.mode.name()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Wait for a board to reappear after a `db` upload.
///
/// A maskrom board re-enumerates on the 0x0472 jump as a *different* USB device.
/// It cannot be matched by the address it had, because that address is gone. It
/// cannot be matched by a loader-mode flag either. The RK3576 SPL loader keeps
/// bcdUSB even, so the device that comes back can be flagged maskrom while
/// answering as a loader.
///
/// The strongest signal is a device of the same vendor on the same bus, at an
/// address **not on the bus before the upload**. [`is_returned_board`] decides it.
/// That is a new device, not a second board that was connected all along.
/// `present_before` is the snapshot the caller took before uploading. On a
/// two-board bench (the clone setup), it stops the CLI reporting the *other*
/// board's coordinates, which a person would then type into `--device`.
///
/// This polls for the device and gives up quietly, because a miss is a thing to
/// report, not an error to raise. The window is generous. On a real RK3576, more
/// than three seconds passed between the upload returning and the loader
/// enumerating. A watcher that gives up early reports a working upload as
/// uncertain.
fn await_loader(before: &DeviceInfo, present_before: &[DeviceInfo]) -> Option<DeviceInfo> {
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(devices) = verbs::list()
            && let Some(found) = devices
                .into_iter()
                .find(|d| is_returned_board(d, before, present_before))
        {
            return Some(found);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    None
}

/// What `db` says once the upload is done, given the board the watcher found.
///
/// The watcher sends the new device nothing, so the report claims no more than its
/// descriptors do. A loader that presents a serial string is classified as one,
/// and is named so. A device still classified as maskrom is reported with the
/// reason. Either way, the next command sent to it probes it before trusting it,
/// as [`DeviceInfo::probe_settles_mode`] describes.
fn upload_report(found: Option<&DeviceInfo>, appeared: &[BlockDevice]) -> String {
    match found {
        Some(found) if found.mode == Mode::Loader => format!(
            "Loader uploaded. A Rockchip loader appeared at {}:{}.",
            found.bus_id, found.device_address
        ),
        Some(found) => format!(
            "Loader uploaded. A new Rockchip device appeared at {}:{}. `list` reports it as \
             {}, because it keeps the bcdUSB flag even and presents no serial string. The \
             next command sent to it checks that a loader answers.",
            found.bus_id,
            found.device_address,
            found.mode.name()
        ),
        None if !appeared.is_empty() => {
            let disks: Vec<String> = appeared
                .iter()
                .map(|disk| {
                    format!(
                        "{} ({}, {})",
                        disk.node,
                        human_bytes(disk.bytes),
                        disk.bus.name()
                    )
                })
                .collect();
            format!(
                "Loader uploaded. No loader appeared on the bus within ten seconds, and a disk \
                 did: {}. A U-Boot that starts USB mass storage by itself presents the board's \
                 flash as a disk. `list --blocks` lists it, and the block verbs take it by its \
                 node, as in --device {}.",
                disks.join(", "),
                appeared[0].node
            )
        }
        None => "Loader uploaded. The board did not reappear within ten seconds. Run `list` to \
                 check. A full U-Boot answers on the board's serial port rather than on the \
                 bus, and `console` reads it."
            .to_string(),
    }
}

/// Whether `found` can be the board that left the bus as `before`.
///
/// It must be the same vendor, on the same bus, at an address that was not on the
/// bus in `present_before`. The listing carries every vendor pyrographer scans
/// for. Without the vendor check, an Ingenic board plugged in during the wait would
/// be reported as the Rockchip loader that came back.
fn is_returned_board(
    found: &DeviceInfo,
    before: &DeviceInfo,
    present_before: &[DeviceInfo],
) -> bool {
    found.vendor == before.vendor
        && found.bus_id == before.bus_id
        && found.device_address != before.device_address
        && !present_before
            .iter()
            .any(|p| p.bus_id == found.bus_id && p.device_address == found.device_address)
}

/// Open a device's flash agent, refusing only what cannot serve one.
///
/// A Rockchip device goes to [`open_rockchip_loader`], and an Ingenic device to
/// [`open_ingenic_dfu`]. An Android device has no flash agent, and is refused in
/// the words of [`verbs::flash_agent_refusal`]. For a Rockchip device, the mode in
/// the descriptors is a claim, not a finding. The bcdUSB flag is odd on a loader
/// that sets it. The RK3576 SPL loader and the RK3588 usbplug do not set it, and
/// run rockusb behind the even flag of the maskrom they replaced. Their serial
/// string is what classifies them as loaders, as
/// [`discovery::classify_rockchip`] describes, and two boards are its evidence.
///
/// The open itself does not settle an even flag either. The RK3576 BootROM
/// presents the same vendor interface and bulk pair a loader does, with nothing
/// serving the endpoints. Claiming the interface therefore succeeds on both. One
/// probe command settles it, whichever mode the serial string made of the board:
/// a loader answers `TEST_UNIT_READY`, and a BootROM's dead endpoints fault. See
/// [`DeviceInfo::probe_settles_mode`]. A board that brings no answer back is refused
/// as maskrom,
/// and the hint names the upload that changes that. A board whose answer is refused
/// is a loader, and that refusal is the error reported.
///
/// Mass storage is the one Rockchip mode the descriptors name reliably, because
/// the class is in the interface descriptor. It is refused without an open,
/// because that board's flash belongs to the operating system's block layer.
async fn open_loader(device: &DeviceInfo) -> Result<FlashAgent<UsbTransport>> {
    match device.vendor {
        discovery::Vendor::Rockchip => open_rockchip_loader(device).await,
        discovery::Vendor::Ingenic => open_ingenic_dfu(device).await,
        discovery::Vendor::Android => Err(Error::InvalidRequest(
            verbs::flash_agent_refusal(device.mode)
                .unwrap_or("this Android device has no flash agent")
                .to_string(),
        )),
    }
}

/// Open a Rockchip device and probe it for a loader.
///
/// It is the Rockchip half of [`open_loader`]. The bcdUSB mode flag is a claim,
/// so a maskrom-flagged board is opened and probed with
/// [`RockusbAgent::probe_loader`] before it is trusted. Only mass storage, which
/// the interface class names reliably, is refused without an open.
async fn open_rockchip_loader(device: &DeviceInfo) -> Result<FlashAgent<UsbTransport>> {
    if device.mode == Mode::MassStorage {
        return Err(Error::WrongMode {
            found: device.mode.name(),
            needed: "loader",
        });
    }
    let transport = UsbTransport::open(device).await?;
    let mut agent = RockusbAgent::new(transport);
    if device.probe_settles_mode() && !agent.probe_loader().await? {
        return Err(Error::WrongMode {
            found: "maskrom",
            needed: "loader",
        });
    }
    Ok(FlashAgent::Rockusb(agent))
}

/// Open an Ingenic board's DFU gadget for the flash path.
///
/// It is the Ingenic half of [`open_loader`]. Only a board already in DFU mode
/// has reachable flash. A boot-ROM board is brought to DFU first with `usbboot`,
/// which uploads a DFU-capable U-Boot. A mass-storage gadget belongs to the
/// operating system's block layer. A DFU board is opened with
/// [`UsbTransport::open_dfu`], which reads its alt-settings from its descriptors.
/// The alt-settings are its partitions, and the agent returns them as its table.
async fn open_ingenic_dfu(device: &DeviceInfo) -> Result<FlashAgent<UsbTransport>> {
    match device.mode {
        Mode::Dfu => {
            let opened = UsbTransport::open_dfu(device).await?;
            Ok(FlashAgent::Dfu(DfuAgent::new(
                opened.transport,
                opened.interface,
                opened.functional,
                opened.alts,
            )))
        }
        Mode::BootRom => Err(Error::InvalidRequest(
            "this Ingenic board is in its USB boot ROM, which has no reachable flash. Bring it up \
             to DFU first with `usbboot`, which uploads a DFU-capable U-Boot. Then dump or verify \
             its partitions"
                .to_string(),
        )),
        // MassStorage, or the Rockchip-only maskrom/loader modes an Ingenic board
        // never classifies as: none of them is a DFU gadget.
        other => Err(Error::WrongMode {
            found: other.name(),
            needed: "DFU",
        }),
    }
}

/// The refusal a raw-LBA `dump` or `verify` gets on a board that reaches its
/// flash only by named region.
///
/// A DFU board is one: it is addressed by alt-setting rather than by a
/// device-wide LBA. The refusal points at the form that works.
fn raw_lba_unsupported(verb: &str) -> Error {
    Error::InvalidRequest(format!(
        "this board cannot serve a {verb} by raw LBA. It addresses named regions (its DFU \
         alt-settings), not a device-wide LBA. Aim the {verb} with --partition <name> instead"
    ))
}

/// The refusal a `clone` gets when either board reaches its flash only by named
/// region.
///
/// A clone copies a whole device by raw LBA. A board without raw LBA addressing
/// has no whole-device image to copy or to receive.
fn clone_raw_lba_unsupported() -> Error {
    Error::InvalidRequest(
        "clone copies a whole device by raw LBA. One of these boards addresses its flash by named \
         region (a DFU alt-setting) instead, so it has no whole-device image to copy. Use a \
         partition-scoped dump and flash instead"
            .to_string(),
    )
}

/// The width the in-place progress line is padded to, past the longest line it
/// prints (`  99.9%  116.48 GiB of 116.48 GiB  26.00 MiB/s  999h 59m left` is 66
/// columns), and short of an 80-column terminal, where a wrapped line would break
/// the rewind.
///
/// A shorter frame, rewound with `\r`, then overwrites the tail of the previous
/// one with spaces.
const PROGRESS_WIDTH: usize = 76;

/// Renders [`Progress`] events to the terminal.
///
/// The clock lives in the CLI, not in core. Core reports bytes moved, and only
/// the caller knows what a second looks like or whether anyone is watching. Core
/// does not know which verb is running either, so the words come from the
/// caller. `doing` is for the line that opens, and `did` for the one that closes.
struct ProgressRenderer {
    doing: &'static str,
    did: &'static str,
    started: Instant,
    interactive: bool,
}

impl ProgressRenderer {
    fn new(doing: &'static str, did: &'static str) -> Self {
        Self {
            doing,
            did,
            started: Instant::now(),
            interactive: std::io::stderr().is_terminal(),
        }
    }

    fn render(&mut self, event: Progress) {
        match event {
            Progress::Started { total_bytes } => {
                self.started = Instant::now();
                eprintln!("{} {}...", self.doing, human_bytes(total_bytes));
            }
            Progress::Advanced {
                done_bytes,
                total_bytes,
            } => {
                if !self.interactive {
                    return;
                }
                let elapsed = self.started.elapsed().as_secs_f64();
                let rate = if elapsed > 0.0 {
                    done_bytes as f64 / elapsed
                } else {
                    0.0
                };
                let percent = if total_bytes > 0 {
                    done_bytes as f64 / total_bytes as f64 * 100.0
                } else {
                    100.0
                };
                // Padded to a stable width and rewound with `\r`. A bare `\r`
                // returns the cursor without clearing the line, so a frame
                // shorter than the one before it leaves the old frame's tail
                // showing (a fast rate settling from "12.3 MiB/s" to "2.27
                // MiB/s" would strand "iB/s"). Padding past the longest line
                // this prints overwrites that residue with spaces.
                let mut line = format!(
                    "  {percent:5.1}%  {} of {}  {}/s",
                    human_bytes(done_bytes),
                    human_bytes(total_bytes),
                    human_bytes(rate as u64),
                );
                if let Some(left) = seconds_left(done_bytes, total_bytes, elapsed) {
                    line.push_str(&format!("  {} left", describe_seconds(left)));
                }
                eprint!("\r{line:<PROGRESS_WIDTH$}");
                let _ = std::io::stderr().flush();
            }
            Progress::Finished { done_bytes } => {
                let elapsed = self.started.elapsed();
                if self.interactive {
                    eprintln!();
                }
                // Tenths of a second say something about a short job. A long one
                // reads in minutes and hours.
                let took = elapsed.as_secs_f64();
                let took = if took < 60.0 {
                    format!("{took:.1}s")
                } else {
                    describe_seconds(took)
                };
                eprintln!("{} {} in {took}.", self.did, human_bytes(done_bytes));
            }
        }
    }
}

/// Format a byte count the way a person reads one.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

/// Report a read that came back as constant fill.
///
/// Constant fill reported as a successful read is what a silent read failure
/// looks like. The device answered with a buffer it never filled, so the image
/// *looks* complete. A run of any byte but `0x00` or `0xff` gets a warning. A
/// blank run gets a note only, because erased or unallocated flash ordinarily
/// reads that way. See [`pyrographer_core::fill`].
///
/// The lines go to stderr, and the "Wrote" or "matches" line goes to stdout. A
/// redirected image is unaffected, and a person still sees the lines.
fn report_fill(fill: &FillReport) {
    for line in fill_messages(fill) {
        eprintln!("{line}");
    }
}

/// The lines [`report_fill`] prints, built as data so a test can pin the exact
/// words. The words are the part that protects a person.
fn fill_messages(fill: &FillReport) -> Vec<String> {
    let mut lines = Vec::new();

    for run in fill.suspicious() {
        lines.push(format!(
            "Warning: {} from sector {} ({} in) read back as constant {:#04x}.",
            human_bytes(run.bytes()),
            run.first_lba(),
            human_bytes(run.first_byte()),
            run.byte(),
        ));
        lines.push(
            "         Constant fill reported as a successful read can be a silent read \
             failure rather than data. If this region holds data, read it again another \
             way, such as through mass storage or the board's console, before you trust \
             the image."
                .to_string(),
        );
    }

    let blank: Vec<_> = fill.blank().collect();
    if !blank.is_empty() {
        let total: u64 = blank.iter().map(|run| run.bytes()).sum();
        lines.push(format!(
            "Note: {} read back as constant 0x00 or 0xff, across {} region{}, consistent \
             with erased or unallocated flash.",
            human_bytes(total),
            blank.len(),
            if blank.len() == 1 { "" } else { "s" },
        ));
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyrographer_core::agent::ReadBack;
    use pyrographer_core::agent::{AgentId, FlashInfo};
    use pyrographer_core::codec::contents::{Checksum, Contents, Format};
    use pyrographer_core::codec::splhdr::Origin;
    use pyrographer_core::partition::{Overlap, Partition, TableFormat, TableRecovery};
    use pyrographer_core::recovery::{PlannedStage, StageKind};
    use pyrographer_core::verbs::{Held, Segment};
    use std::ffi::OsString;

    /// A command line, as pico-args sees one after the subcommand is taken.
    fn arguments(free: &[&str]) -> pico_args::Arguments {
        pico_args::Arguments::from_vec(free.iter().map(OsString::from).collect())
    }

    #[test]
    fn byte_counts_read_the_way_a_person_reads_them() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.00 KiB");
        assert_eq!(human_bytes(122_142_720 * 512), "58.24 GiB");
    }

    /// The words a fill finding is rendered into are the part that protects a
    /// person, so this test pins them. A poison run warns, and names its byte and
    /// where it starts. A blank run is only noted. The report is built through the
    /// real scanner, not by hand.
    #[test]
    fn a_fill_report_warns_on_poison_and_only_notes_blank() {
        use pyrographer_core::fill::FillScanner;

        // Real 512-byte sectors: a 1 MiB window is 2048 sectors, exactly the
        // report threshold, and sector 65536 is 32 MiB into the flash.
        let mut scanner = FillScanner::new(512);
        let poison = vec![0xcc; 1 << 20];
        scanner.observe(65536, &poison); // suspicious, at sector 65536 (32 MiB in)
        let blank = vec![0x00; 1 << 20];
        scanner.observe(70000, &blank); // blank, and non-contiguous so its own run
        let messages = fill_messages(&scanner.finish());
        let text = messages.join("\n");

        assert!(text.contains("Warning:"), "{text}");
        assert!(
            text.contains("sector 65536"),
            "the poison run is placed: {text}"
        );
        assert!(text.contains("(32.00 MiB in)"), "and where that is: {text}");
        assert!(text.contains("0xcc"), "and named: {text}");
        assert!(
            text.contains("silent read failure"),
            "the caution is spoken: {text}"
        );
        assert!(
            text.contains("Note:") && text.contains("0x00 or 0xff"),
            "the blank run is noted, not warned about: {text}"
        );
        assert!(
            !text.contains("Warning: 1.00 MiB from sector 70000"),
            "the blank run does not get a warning: {text}"
        );
    }

    /// The chip-version reply is rendered and not decoded, so the rendering is
    /// all a person has to go on. It must be faithful: every byte shown, in
    /// order, with nothing collapsed and nothing dropped.
    #[test]
    fn a_chip_version_is_shown_byte_for_byte_in_both_columns() {
        let reply = [0x38, 0x38, 0x35, 0x33, 0x00, 0xff];
        assert_eq!(hex(&reply), "38 38 35 33 00 ff");
        assert_eq!(ascii(&reply), "8853..");
    }

    /// A byte that is not printable is a dot, not a gap. The two columns stay in
    /// step, so a reply that is all zeros still shows its length rather than
    /// looking like an empty answer.
    #[test]
    fn an_unprintable_byte_is_a_dot_and_not_a_gap() {
        assert_eq!(ascii(&[0x00, 0x7f, 0x80, 0x0a]), "....");
        assert_eq!(ascii(&[]), "");
        assert_eq!(hex(&[]), "");
        // A space is printable, and a chip identifier padded with them would be
        // lost if it were not.
        assert_eq!(ascii(b"RK3588 "), "RK3588 ");
    }

    #[test]
    fn dump_reads_its_three_positional_arguments() {
        let args = parse_dump(&mut arguments(&["0", "2048", "boot.img"])).expect("a valid dump");
        assert_eq!(
            args,
            DumpArgs {
                target: DumpTarget::Range {
                    lba: 0,
                    sectors: 2048
                },
                path: "boot.img".to_string(),
            }
        );
    }

    /// Naming a partition takes the place of the LBA and the sector count. The
    /// device's table records both, and a count a person restates is a count they
    /// can get wrong. The only positional argument left is the file.
    #[test]
    fn a_dump_of_a_named_partition_asks_for_neither_an_lba_nor_a_count() {
        let args = parse_dump(&mut arguments(&["--partition", "boot", "boot.img"]))
            .expect("a valid dump of a partition");
        assert_eq!(
            args,
            DumpArgs {
                target: DumpTarget::Partition("boot".to_string()),
                path: "boot.img".to_string(),
            }
        );
    }

    /// A sector count that is not a number is a command-line error. The CLI
    /// reports it as its own, rather than as a core error. As a core error, it
    /// would be printed as an I/O failure, with whatever hint core attaches to
    /// one. That would be advice about cables, for a typo.
    #[test]
    fn a_dump_argument_that_does_not_parse_is_a_usage_problem_not_a_device_one() {
        let error = parse_dump(&mut arguments(&["0", "lots", "boot.img"]))
            .expect_err("'lots' is not a sector count");

        let CliError::Usage(message) = error else {
            panic!("a bad argument is a usage problem: {error:?}");
        };
        assert!(message.contains("sector count"), "{message}");
    }

    #[test]
    fn a_dump_missing_its_file_is_a_usage_problem() {
        let error =
            parse_dump(&mut arguments(&["0", "2048"])).expect_err("there is nowhere to write");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    #[test]
    fn db_takes_a_container() {
        let source = parse_db(&mut arguments(&["--loader", "loader.bin"])).expect("a container");
        assert_eq!(source, DbSource::Container("loader.bin".to_string()));
    }

    /// The raw form takes either stage alone, or both. The protocol sends the two
    /// files binman emits as separate sections, and needs at least one.
    #[test]
    fn db_takes_raw_stages_together_or_alone() {
        let both = parse_db(&mut arguments(&[
            "--code471",
            "usb471.bin",
            "--code472",
            "usb472.bin",
        ]))
        .expect("both stages");
        assert_eq!(
            both,
            DbSource::Raw {
                code_471: Some("usb471.bin".to_string()),
                code_472: Some("usb472.bin".to_string()),
            }
        );

        let one = parse_db(&mut arguments(&["--code472", "usb472.bin"])).expect("one stage");
        assert_eq!(
            one,
            DbSource::Raw {
                code_471: None,
                code_472: Some("usb472.bin".to_string()),
            }
        );
    }

    /// A container names its own sections, so raw files beside it can only
    /// contradict it. The combination is refused rather than resolved.
    #[test]
    fn db_refuses_a_container_and_raw_stages_together() {
        let error = parse_db(&mut arguments(&[
            "--loader",
            "loader.bin",
            "--code471",
            "usb471.bin",
        ]))
        .expect_err("the forms are exclusive");
        let CliError::Usage(message) = error else {
            panic!("exclusivity is a usage problem: {error:?}");
        };
        assert!(message.contains("not both"), "{message}");
    }

    /// `--gadget` names either gadget by the command that starts it, and the
    /// block device defaults to the eMMC.
    #[test]
    fn uboot_starts_either_gadget() {
        for (name, expected) in [("rockusb", Gadget::Rockusb), ("ums", Gadget::Ums)] {
            let parsed = parse_uboot(&mut arguments(&[
                "--port",
                "/dev/ttyUSB0",
                "--gadget",
                name,
            ]))
            .expect("a gadget");
            let UbootAction::Gadget(gadget, device) = parsed.action else {
                panic!("--gadget {name} is the gadget form");
            };
            assert_eq!(gadget, expected);
            assert_eq!(device, GadgetDevice::default());
        }
    }

    #[test]
    fn uboot_refuses_a_gadget_it_does_not_start() {
        let result = parse_uboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--gadget",
            "dfu",
        ]));
        assert!(result.is_err(), "dfu is not a gadget uboot starts");
    }

    /// `--from-linux` takes sysrq and nothing else, and is off unless named.
    #[test]
    fn uboot_reads_from_linux_sysrq_and_refuses_other_ways() {
        let parsed = parse_uboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--cmd",
            "version",
            "--from-linux",
            "sysrq",
        ]))
        .expect("sysrq is a way");
        assert!(parsed.from_linux);

        let plain = parse_uboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--cmd",
            "version",
        ]))
        .expect("no reboot");
        assert!(!plain.from_linux);

        let error = parse_uboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--cmd",
            "version",
            "--from-linux",
            "reboot",
        ]))
        .err()
        .expect("only sysrq");
        let CliError::Usage(message) = error else {
            panic!("an unknown way is a usage problem: {error:?}");
        };
        assert!(message.contains("sysrq"), "{message}");
    }

    /// `--interrupt` names the keys that answer the countdown, Ctrl-C alone when it
    /// is absent. A digit is refused before the port is opened.
    #[test]
    fn uboot_reads_the_interrupt_keys() {
        let parsed = parse_uboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--interrupt",
            "ctrl-c,z,h",
            "--cmd",
            "version",
        ]))
        .expect("keys and a command");
        assert_eq!(parsed.interrupt_keys.bytes(), &[0x03, b'z', b'h']);

        let plain =
            parse_uboot(&mut arguments(&["--port", "p", "--cmd", "version"])).expect("a command");
        assert!(plain.interrupt_keys.is_ctrl_c());

        let digit = parse_uboot(&mut arguments(&[
            "--port",
            "p",
            "--interrupt",
            "ctrl-c,1",
            "--cmd",
            "version",
        ]));
        assert!(digit.is_err(), "a digit runs a boot-menu entry");
    }

    /// A capture names its address, its length and its file, all three, and in
    /// hex as U-Boot reads them. Its two companions are refused without it.
    #[test]
    fn uboot_reads_a_capture_and_its_companions() {
        let parsed = parse_uboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--prompt",
            "ECNT> ",
            "--interrupt-at",
            "countdown",
            "--capture",
            "0x81800000",
            "--length",
            "200000",
            "--out",
            "dsd.bin",
        ]))
        .expect("a capture");
        let UbootAction::Capture {
            address,
            len,
            path,
            at_baud,
        } = parsed.action
        else {
            panic!("--capture is the capture form");
        };
        assert_eq!(
            (address, len, path.as_str(), at_baud),
            (0x8180_0000, 0x20_0000, "dsd.bin", None)
        );
        assert_eq!(parsed.interrupt_at, InterruptAt::Countdown);

        let parsed = parse_uboot(&mut arguments(&[
            "--port",
            "p",
            "--baud",
            "38400",
            "--capture",
            "0xb4000000",
            "--length",
            "0xe0000",
            "--out",
            "loader.bin",
            "--capture-baud",
            "115200",
        ]))
        .expect("a capture at another rate");
        let UbootAction::Capture { at_baud, .. } = parsed.action else {
            panic!("--capture is the capture form");
        };
        assert_eq!(at_baud, Some(115_200));
        assert_eq!(parsed.line.baud, 38_400, "the line keeps its own rate");

        for words in [
            &["--port", "p", "--capture", "0x1000", "--out", "f"][..],
            &["--port", "p", "--capture", "0x1000", "--length", "0x10"],
            &[
                "--port",
                "p",
                "--capture",
                "0x1000",
                "--length",
                "0",
                "--out",
                "f",
            ],
            &["--port", "p", "--cmd", "version", "--out", "f"],
            &["--port", "p", "--cmd", "version", "--capture", "0x1000"],
            &[
                "--port",
                "p",
                "--cmd",
                "version",
                "--capture-baud",
                "115200",
            ],
            &[
                "--port",
                "p",
                "--capture",
                "0x1000",
                "--length",
                "0x10",
                "--out",
                "f",
                "--capture-baud",
                "0",
            ],
        ] {
            let result = parse_uboot(&mut arguments(words));
            assert!(
                matches!(result, Err(CliError::Usage(_))),
                "{words:?} was taken"
            );
        }
    }

    #[test]
    fn db_with_nothing_to_upload_is_a_usage_problem() {
        let error = parse_db(&mut arguments(&[])).expect_err("nothing to upload");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    #[test]
    fn usbboot_reads_two_stages_and_their_addresses() {
        let args = parse_usbboot(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x80000000",
            "--stage2",
            "uboot.bin",
            "--stage2-addr",
            "0x80100000",
        ]))
        .expect("a full two-stage bootstrap");
        assert_eq!(
            args,
            UsbBootArgs {
                stage1: "spl.bin".to_string(),
                stage1_addr: 0x8000_0000,
                stage1_entry: None,
                stage2: Some("uboot.bin".to_string()),
                stage2_addr: Some(0x8010_0000),
                settle_ms: DEFAULT_SETTLE_MS,
            }
        );
    }

    /// `--stage1-entry` names where stage1 starts, apart from where it loads.
    #[test]
    fn usbboot_takes_a_stage1_entry_apart_from_its_load_address() {
        let args = parse_usbboot(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x80001000",
            "--stage1-entry",
            "0x80001800",
        ]))
        .expect("a stage1 with its entry");
        assert_eq!(args.stage1_addr, 0x8000_1000);
        assert_eq!(args.stage1_entry, Some(0x8000_1800));
    }

    /// With no `--stage1-entry`, a stage1 with a flash boot header starts past it,
    /// and any other stage1 starts where it loads.
    #[test]
    fn a_stage1_starts_past_its_boot_header_unless_told_otherwise() {
        let dir = std::env::temp_dir().join(format!("pyrographer-usbboot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let headed = dir.join("headed.bin");
        let mut bytes = vec![0u8; 0x1000];
        bytes[..9].copy_from_slice(&pyrographer_core::codec::ingenic_boot::BOOT_HEADER_SIGNATURE);
        std::fs::write(&headed, &bytes).unwrap();
        let bare = dir.join("bare.bin");
        std::fs::write(&bare, vec![0x11u8; 0x1000]).unwrap();

        let loader = |path: &std::path::Path| {
            read_ingenic_loader(UsbBootArgs {
                stage1: path.display().to_string(),
                stage1_addr: 0x8000_1000,
                stage1_entry: None,
                stage2: None,
                stage2_addr: None,
                settle_ms: 0,
            })
            .expect("the file reads")
        };
        assert_eq!(loader(&headed).stage1.entry_address, 0x8000_1800);
        assert_eq!(loader(&bare).stage1.entry_address, 0x8000_1000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A stage1-only bootstrap is valid. It initializes DRAM and stops, and takes
    /// the default DRAM settle.
    #[test]
    fn usbboot_takes_a_stage1_alone() {
        let args = parse_usbboot(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x80000000",
        ]))
        .expect("stage1 alone");
        assert_eq!(args.stage2, None);
        assert_eq!(args.stage2_addr, None);
        assert_eq!(args.settle_ms, DEFAULT_SETTLE_MS);
    }

    /// A stage2 with no address, or an address with no stage2, is refused as a
    /// command line with no meaning.
    #[test]
    fn usbboot_pairs_stage2_with_its_address() {
        let no_addr = parse_usbboot(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x80000000",
            "--stage2",
            "uboot.bin",
        ]))
        .expect_err("a stage2 with nowhere to load");
        assert!(matches!(no_addr, CliError::Usage(_)), "{no_addr:?}");

        let no_stage = parse_usbboot(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x80000000",
            "--stage2-addr",
            "0x80100000",
        ]))
        .expect_err("an address with no stage2");
        assert!(matches!(no_stage, CliError::Usage(_)), "{no_stage:?}");
    }

    #[test]
    fn usbboot_needs_a_stage1() {
        let error = parse_usbboot(&mut arguments(&[])).expect_err("no stage1");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    /// The DRAM settle can be overridden, for a board whose memory comes up at a
    /// pace other than the community default.
    #[test]
    fn usbboot_settle_can_be_overridden() {
        let args = parse_usbboot(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x0",
            "--dram-settle-ms",
            "500",
        ]))
        .expect("a valid override");
        assert_eq!(args.settle_ms, 500);
    }

    /// Addresses parse with or without the `0x` prefix. A value too big for 32
    /// bits is refused rather than truncated, because a wrong load address can
    /// brick a bootstrap.
    #[test]
    fn a_hex_address_parses_prefixed_or_bare_and_refuses_overflow() {
        assert_eq!(parse_u32_hex("0x80000000"), Ok(0x8000_0000));
        assert_eq!(parse_u32_hex("80000000"), Ok(0x8000_0000));
        assert_eq!(parse_u32_hex("0X1F"), Ok(0x1f));
        assert!(parse_u32_hex("100000000").is_err(), "past 32 bits");
        assert!(parse_u32_hex("nope").is_err());
    }

    /// `verify` takes no sector count. The file is the image, so its length is
    /// how far the comparison runs, and there is nothing for the caller to get
    /// wrong.
    #[test]
    fn verify_reads_an_lba_and_a_file_and_asks_for_no_length() {
        let args = parse_verify(&mut arguments(&["64", "boot.img"])).expect("a valid verify");
        assert_eq!(
            args,
            VerifyArgs {
                target: Target::Lba(64),
                path: "boot.img".to_string(),
            }
        );

        let args = parse_verify(&mut arguments(&["--partition", "boot", "boot.img"]))
            .expect("a valid verify of a partition");
        assert_eq!(args.target, Target::Partition("boot".to_string()));
    }

    #[test]
    fn a_verify_missing_its_file_is_a_usage_problem() {
        let error =
            parse_verify(&mut arguments(&["64"])).expect_err("there is nothing to compare against");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    #[test]
    fn flash_reads_an_lba_and_a_file_and_defaults_to_asking() {
        let args = parse_flash(&mut arguments(&["64", "boot.img"])).expect("a valid flash");
        assert_eq!(
            args,
            FlashArgs {
                target: Target::Lba(64),
                path: "boot.img".to_string(),
                device: None,
                yes: false,
                dry_run: false,
                soc: None,
                bootstrap: None,
                via: None,
                backup: None,
            }
        );
    }

    /// `--backup` names the file a write copies what it overwrites to, and is off
    /// unless named.
    #[test]
    fn flash_reads_where_a_backup_goes() {
        let args = parse_flash(&mut arguments(&[
            "--backup",
            "before.img",
            "64",
            "boot.img",
        ]))
        .expect("a flash with a backup");
        assert_eq!(args.backup.as_deref(), Some("before.img"));
        assert_eq!(
            args.target,
            Target::Lba(64),
            "the LBA is not taken for the file"
        );
        assert_eq!(args.path, "boot.img");
    }

    /// `--via` names the route a write to a bootloader prompt takes, and
    /// `--board-ip` belongs to the network route alone.
    #[test]
    fn flash_reads_the_route_to_a_bootloader_prompt() {
        let via = |words: &[&str]| parse_flash(&mut arguments(words)).map(|args| args.via);
        assert_eq!(via(&["24", "c.itb"]).unwrap(), None);
        assert_eq!(
            via(&["--via", "console", "24", "c.itb"]).unwrap(),
            Some(Via::Console)
        );
        assert_eq!(
            via(&["--via", "pull", "24", "c.itb"]).unwrap(),
            Some(Via::Pull { board: None })
        );
        assert_eq!(
            via(&["--board-ip", "192.168.0.1", "24", "c.itb"]).unwrap(),
            Some(Via::Pull {
                board: Some("192.168.0.1".parse().unwrap())
            })
        );
        assert!(
            via(&[
                "--via",
                "console",
                "--board-ip",
                "192.168.0.1",
                "24",
                "c.itb"
            ])
            .is_err()
        );
        assert!(via(&["--via", "push", "24", "c.itb"]).is_err());
    }

    /// `--stage1` and the addresses after it name a bootstrap to run before the
    /// write, read as `usbboot` reads them.
    #[test]
    fn flash_reads_a_bootstrap_to_run_first() {
        let args = parse_flash(&mut arguments(&[
            "--stage1",
            "spl.bin",
            "--stage1-addr",
            "0x80001000",
            "--stage2",
            "u-boot.bin",
            "--stage2-addr",
            "0x80100000",
            "--partition",
            "flash",
            "image.bin",
        ]))
        .expect("a flash that bootstraps first");
        let stages = args.bootstrap.expect("the stages");
        assert_eq!(stages.stage1, "spl.bin");
        assert_eq!(stages.stage1_addr, 0x8000_1000);
        assert_eq!(stages.stage2.as_deref(), Some("u-boot.bin"));
        assert_eq!(args.target, Target::Partition("flash".to_string()));
        assert_eq!(args.path, "image.bin");
    }

    /// `--soc` arms the wrong-loader gate. A name nobody has pinned is refused at
    /// the parse, before a device is opened, and the refusal lists the pinned
    /// names.
    #[test]
    fn flash_reads_the_soc_and_refuses_an_unpinned_one_up_front() {
        let args = parse_flash(&mut arguments(&["--soc", "rk3576", "64", "boot.img"]))
            .expect("a pinned SoC parses");
        assert_eq!(args.soc.map(|soc| soc.name()), Some("rk3576"));

        let error = parse_flash(&mut arguments(&["--soc", "rk3399", "64", "boot.img"]))
            .expect_err("no board has pinned rk3399");
        let message = format!("{error}");
        assert!(message.contains("rk3576"), "{message}");
        assert!(
            message.contains("pyrographer chipver"),
            "it names the command that reads a reply to pin: {message}"
        );
    }

    /// A write can be aimed by name, and then the command line carries no LBA.
    /// An LBA is a number a person worked out, and a name is one the device gave.
    #[test]
    fn a_flash_of_a_named_partition_takes_no_lba() {
        let args = parse_flash(&mut arguments(&["--partition", "uboot", "u-boot.img"]))
            .expect("a valid flash into a partition");

        assert_eq!(args.target, Target::Partition("uboot".to_string()));
        assert_eq!(args.path, "u-boot.img");
        assert!(!args.yes, "and it still asks");
    }

    /// An MBR partition is named by its number, and the number is a name like any
    /// other, so it is not read as an LBA.
    #[test]
    fn an_mbr_partition_is_aimed_at_by_its_number() {
        let args = parse_flash(&mut arguments(&["--partition", "1", "boot.vfat"]))
            .expect("a valid flash into a partition");
        assert_eq!(args.target, Target::Partition("1".to_string()));
    }

    /// When a partition is named, the flags still come off before the
    /// positionals, so `--yes` cannot be mistaken for the file.
    #[test]
    fn a_flag_beside_a_named_partition_is_not_mistaken_for_the_file() {
        let args = parse_flash(&mut arguments(&[
            "--yes",
            "--partition",
            "boot",
            "boot.img",
        ]))
        .expect("the flag is a flag");

        assert_eq!(args.target, Target::Partition("boot".to_string()));
        assert_eq!(args.path, "boot.img");
        assert!(args.yes);
    }

    /// A device is named the way `list` prints it, and nothing else parses. A
    /// selector that silently accepted something it did not understand would
    /// point a destructive command at whatever it happened to match.
    #[test]
    fn a_device_is_named_by_its_bus_and_address() {
        let selector: DeviceSelector = "003:12".parse().expect("a bus and an address");
        assert_eq!(
            selector,
            DeviceSelector::Usb {
                bus_id: "003".to_string(),
                device_address: 12
            }
        );
        assert_eq!(selector.to_string(), "003:12");

        assert!("003".parse::<DeviceSelector>().is_err(), "no address");
        assert!("003:xii".parse::<DeviceSelector>().is_err(), "not a number");
        assert!("003:999".parse::<DeviceSelector>().is_err(), "not a u8");
    }

    /// A selector names one device and not another, and the bus and the address
    /// together decide which. Two boards on one bus differ only in the address,
    /// and that is the case the selector exists for.
    #[test]
    fn a_selector_names_exactly_one_of_two_boards_on_the_same_bus() {
        let selector: DeviceSelector = "003:14".parse().unwrap();

        let mut other = a_device(); // 003:12
        assert!(!selector.names(&other));

        other.device_address = 14;
        assert!(selector.names(&other));

        other.bus_id = "004".to_string();
        assert!(!selector.names(&other), "same address, different bus");
    }

    /// Both boards must be named. With exactly two connected, a guess is
    /// possible, but the two guesses differ in which board is overwritten.
    /// `clone` therefore does not guess.
    #[test]
    fn clone_names_both_boards_and_refuses_to_infer_either() {
        let args = parse_clone(&mut arguments(&["--from", "003:12", "--to", "003:14"]))
            .expect("a valid clone");
        assert_eq!(
            args,
            CloneArgs {
                from: "003:12".parse().unwrap(),
                to: "003:14".parse().unwrap(),
                yes: false,
                dry_run: false,
                soc: None,
            }
        );

        let error = parse_clone(&mut arguments(&["--from", "003:12"]))
            .expect_err("there is no destination");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");

        let error =
            parse_clone(&mut arguments(&["--to", "003:14"])).expect_err("there is no source");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    /// A board cloned onto itself would read a window, write it back over itself,
    /// and report success. That operation looks like it worked and means nothing.
    /// It is a mistake, so it is refused.
    #[test]
    fn a_board_cannot_be_cloned_onto_itself() {
        let error = parse_clone(&mut arguments(&["--from", "003:12", "--to", "003:12"]))
            .expect_err("the source and the destination are the same board");

        let CliError::Usage(message) = error else {
            panic!("naming one board twice is a usage problem: {error:?}");
        };
        assert!(
            message.contains("cannot be cloned onto itself"),
            "{message}"
        );
    }

    /// A digest prints as `sha256sum` prints one.
    #[test]
    fn a_digest_prints_as_sha256sum_prints_it() {
        assert_eq!(
            hex_lower(&pyrographer_core::codec::sha256::sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "FIPS 180-2's one-block vector, 'abc'"
        );
    }

    /// Only an explicit yes is a yes, and only the destination's own spelling names
    /// it.
    #[test]
    fn consent_is_explicit() {
        for yes in ["y", "Y", "yes", " YES \n"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "yep", "y y", "sure", "ye"] {
            assert!(!is_yes(no), "{no:?}");
        }
        assert!(names_destination(" /dev/sdb\n", "/dev/sdb"));
        assert!(!names_destination("/dev/SDB", "/dev/sdb"));
        assert!(!names_destination("/dev/sd", "/dev/sdb"));
        assert!(!names_destination("", "/dev/sdb"));
        assert!(!names_destination("y", "003:12"));
    }

    /// A dry run carries the gate's answer: a write that would be refused fails its
    /// dry run, and one that would go ahead ends in success with nobody asked.
    #[test]
    fn a_dry_run_gives_the_gates_answer() {
        let never = || -> std::result::Result<bool, CliError> { panic!("a dry run asks nobody") };
        let refusal = || Some(Error::InvalidRequest("the gate refuses this".to_string()));
        assert!(matches!(agreed("", None, true, false, never), Ok(false)));
        assert!(matches!(
            agreed("", refusal(), true, false, never),
            Err(CliError::Core(Error::InvalidRequest(_)))
        ));
        // Without the dry run, the refusal still comes before the question.
        assert!(agreed("", refusal(), false, false, never).is_err());
        assert!(matches!(
            agreed("", None, false, true, || Ok(true)),
            Ok(true)
        ));
        assert!(matches!(
            agreed("", None, false, false, || Ok(false)),
            Ok(false)
        ));
    }

    /// `uboot` refuses the two flags that only a planned form reads, rather than
    /// act with them unread.
    #[test]
    fn uboot_refuses_a_dry_run_it_would_not_make() {
        for flag in ["--dry-run", "--yes"] {
            for form in [
                vec!["--cmd", "mmc erase 0 0x1000"],
                vec!["--gadget", "ums"],
                vec![
                    "--capture",
                    "0x40400000",
                    "--length",
                    "0x10",
                    "--out",
                    "x.bin",
                ],
            ] {
                let mut line = vec!["--port", "/dev/ttyUSB0", flag];
                line.extend(form);
                let Err(CliError::Usage(message)) = parse_uboot(&mut arguments(&line)) else {
                    panic!("{line:?} must be refused");
                };
                assert!(message.contains(flag), "{message}");
            }
        }
        let boot = ["--port", "/dev/ttyUSB0", "--boot-from", "usb0", "--dry-run"];
        assert!(parse_uboot(&mut arguments(&boot)).is_ok());
    }

    /// The wait for a DFU gadget gives up on a boot ROM that came up after the one it
    /// bootstrapped had left. That is the board resetting or another board on the
    /// port, and the identity read before the upload is not known to be its own.
    #[test]
    fn a_boot_rom_on_the_port_again_ends_the_wait_for_the_gadget() {
        use pyrographer_core::codec::ingenic_boot::CpuInfo;
        let device = |mode, address| DeviceInfo {
            vendor: discovery::Vendor::Ingenic,
            vendor_id: discovery::INGENIC_VID,
            product_id: 0xc309,
            bcd_usb: 0x0200,
            mode,
            bus_id: "001".to_string(),
            device_address: address,
            port_chain: vec![1, 4],
            serial: None,
        };
        let board = device(Mode::BootRom, 7);
        let magic = CpuInfo::parse(b"T31V\0\0\0\0").expect("a magic");
        let carried = CarriedIdentity::bind(&board, BootRomIdentity::from_cpu(magic))
            .expect("the port is known");
        let look = |devices: &[DeviceInfo], left: &mut bool| {
            watch_for_gadget(devices, &board, &carried, left)
        };

        let mut left = false;
        assert!(
            matches!(
                look(std::slice::from_ref(&board), &mut left),
                CameUp::Nothing
            ),
            "the board it bootstrapped, still there"
        );
        assert!(matches!(look(&[], &mut left), CameUp::Nothing));
        assert!(left, "it has gone");
        assert!(matches!(
            look(&[device(Mode::Dfu, 8)], &mut left),
            CameUp::Found(_)
        ));
        assert!(
            matches!(
                look(std::slice::from_ref(&board), &mut left),
                CameUp::BootRom
            ),
            "back at any address, it is a boot ROM that enumerated since"
        );
        assert!(matches!(
            look(&[device(Mode::BootRom, 9)], &mut false),
            CameUp::BootRom
        ));
    }

    /// A FIT the write covers is described under the partitions, in core's words,
    /// as continuation lines of the same row.
    #[test]
    fn a_fit_the_write_covers_follows_the_partitions() {
        use pyrographer_core::codec::fit::{Extent, Fit, Image};
        use pyrographer_core::verbs::FitInRange;
        let mut plan = WritePlan {
            lba: 64,
            image_bytes: (43648 - 64) * 512,
            padding_bytes: 0,
            pad_byte: 0,
            route: None,
            sectors: 43648 - 64,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: Vec::new(),
            soc: None,
            touches: Touches::Partitions(vec![Overlap {
                name: "firmware".to_string(),
                first_lba: 64,
                covered: 43648 - 64,
                total: 131008,
                holds: None,
            }]),
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: Some(FitInRange {
                lba: 16384,
                fit: Fit {
                    total_size: 1024,
                    images: vec![Image {
                        name: "nvdata".to_string(),
                        data: Some(Extent {
                            offset: (43648 - 16384) * 512,
                            size: Some(192 * 1024),
                        }),
                    }],
                    complete: true,
                },
            }),
            misplaced: None,
        };

        let rendered = render_write_touches(&plan);
        let partition = rendered.find("firmware").expect("the partition");
        let fit = rendered
            .find("Sector 16384 holds a FIT image")
            .expect("the FIT");
        assert!(partition < fit, "{rendered}");
        assert!(rendered.contains("The settings stay."), "{rendered}");
        assert!(
            rendered
                .lines()
                .skip(1)
                .all(|line| line.starts_with("               ")),
            "{rendered}"
        );

        // Partitions read from the backup GPT are named with that caution under
        // them, because the copy that survived can be the older one.
        assert!(!rendered.contains("Warning"), "{rendered}");
        plan.recovery = Some(TableRecovery {
            primary_detail: "the header's CRC is 0x1, and the header says 0x2".to_string(),
            recovered_from: "the backup GPT in the device's last sector".to_string(),
        });
        let rendered = render_write_touches(&plan);
        assert!(
            rendered.contains("Warning: The primary GPT is damaged"),
            "{rendered}"
        );
        assert!(rendered.contains("can be older"), "{rendered}");
    }

    /// The clone plan names both boards and says which one is about to be
    /// overwritten. A swapped source and destination is the costliest mistake, so
    /// the rendering must make clear which is which.
    #[test]
    fn the_clone_plan_says_which_board_gets_overwritten() {
        let source = a_device(); // 2207:350e on 003:12

        let mut destination = a_device();
        destination.product_id = 0x350b;
        destination.device_address = 14;

        let plan = ClonePlan {
            source_agent: AgentId::unattached(),
            source: FlashInfo {
                size_bytes: 8 * 512,
                sector_size: 512,
                chip_id: None,
            },
            source_medium: MediumAnswer::Answered(StorageMedium::SpiNor),
            source_chip_version: Vec::new(),
            destination: WritePlan {
                lba: 0,
                image_bytes: 8 * 512,
                padding_bytes: 0,
                pad_byte: 0,
                route: None,
                sectors: 8,
                flash: FlashInfo {
                    size_bytes: 122_142_720 * 512,
                    sector_size: 512,
                    chip_id: None,
                },
                medium: MediumAnswer::Answered(StorageMedium::Emmc),
                chip_version: vec![0x38, 0x38, 0x35, 0x33],
                soc: None,
                touches: Touches::Partitions(vec![Overlap {
                    name: "rootfs".to_string(),
                    first_lba: 0,
                    covered: 8,
                    total: 8,
                    holds: None,
                }]),
                read_back: ReadBack::PerWindow,
                unpartitioned: Vec::new(),
                recovery: None,
                agent: AgentId::unattached(),
                fit: None,
                misplaced: None,
            },
        };

        let rendered = render_clone_plan(&Chosen::Usb(source), &Chosen::Usb(destination), &plan);

        assert!(
            rendered.contains("This will overwrite the whole of 2207:350b on bus 003 address 14"),
            "which board dies: {rendered}"
        );
        assert!(
            rendered.contains("source       2207:350e on bus 003 address 12"),
            "which board is copied: {rendered}"
        );
        assert!(
            rendered.contains("destination  2207:350b on bus 003 address 14"),
            "and which is written: {rendered}"
        );
        // Each end's medium sits under its own geometry, in its own loader's words.
        assert!(
            rendered.contains(
                "8 sectors of 512 bytes)\n               SPI NOR, the medium the loader is \
                 addressing\n  destination"
            ),
            "the medium the source is read from: {rendered}"
        );
        assert!(
            rendered.contains("eMMC, the medium the loader is addressing\n  LBA range"),
            "and the medium the destination is written on: {rendered}"
        );
        assert!(
            rendered.contains("The source is only read"),
            "what is safe: {rendered}"
        );
        assert!(
            rendered.contains(ReadBack::PerWindow.describe()),
            "when the destination is checked, in the backend's words: {rendered}"
        );
        assert!(
            rendered.contains("Nothing here can be undone"),
            "and what is not: {rendered}"
        );
    }

    /// The board that comes back after a `db` upload is matched by vendor as well
    /// as by place.
    ///
    /// The listing carries every vendor pyrographer scans for. An Ingenic board
    /// plugged in on the same bus during the wait is a new device at a new address.
    /// It is not the Rockchip loader that came back, and reporting its coordinates
    /// would send the next command to the wrong board.
    #[test]
    fn the_board_that_comes_back_is_the_same_vendor_at_a_new_address() {
        let before = DeviceInfo {
            mode: Mode::Maskrom,
            bcd_usb: 0x0200,
            ..a_device()
        };
        let other_board = DeviceInfo {
            device_address: 13,
            ..a_device()
        };
        let present_before = [before.clone(), other_board.clone()];

        let loader = DeviceInfo {
            device_address: 15,
            ..a_device()
        };
        assert!(
            is_returned_board(&loader, &before, &present_before),
            "a new Rockchip device on the same bus"
        );

        let ingenic = DeviceInfo {
            vendor: pyrographer_core::discovery::Vendor::Ingenic,
            vendor_id: 0xa108,
            product_id: 0x4d44,
            device_address: 16,
            ..a_device()
        };
        assert!(
            !is_returned_board(&ingenic, &before, &present_before),
            "a new device of another vendor is not the board that left"
        );
        assert!(
            !is_returned_board(&other_board, &before, &present_before),
            "nor is a board that was on the bus all along"
        );
        assert!(
            !is_returned_board(
                &DeviceInfo {
                    bus_id: "004".to_string(),
                    ..loader.clone()
                },
                &before,
                &present_before
            ),
            "nor a new board on another bus"
        );
    }

    /// `db` names a returned board a loader when its descriptors say so, and gives
    /// the reason when they still say maskrom.
    #[test]
    fn the_upload_report_names_what_came_back() {
        // The RK3576 SPL loader: an even flag, and a serial string.
        let loader = DeviceInfo {
            bcd_usb: 0x0200,
            device_address: 15,
            ..a_device()
        };
        assert_eq!(
            upload_report(Some(&loader), &[]),
            "Loader uploaded. A Rockchip loader appeared at 003:15."
        );

        let unnamed = DeviceInfo {
            mode: Mode::Maskrom,
            ..loader
        };
        let said = upload_report(Some(&unnamed), &[]);
        assert!(said.contains("at 003:15"), "{said}");
        assert!(said.contains("reports it as maskrom"), "{said}");
        assert!(said.contains("no serial string"), "{said}");
        assert!(said.contains("checks that a loader answers"), "{said}");

        assert!(upload_report(None, &[]).contains("did not reappear"));
    }

    /// A U-Boot that starts mass storage by itself comes back as a disk, not a
    /// loader. The disk that appeared is named, with the node the block verbs take.
    #[test]
    fn the_upload_report_names_a_disk_that_appeared_instead() {
        let mut empty_slot = a_card();
        empty_slot.node = "/dev/sdc".to_string();
        empty_slot.bytes = 0;
        let before = [empty_slot.clone()];

        let mut gadget = a_card();
        gadget.node = "/dev/sdd".to_string();
        let mut card = empty_slot.clone();
        card.bytes = a_card().bytes;
        let after = [card, gadget.clone()];

        let appeared = new_disks(&before, &after);
        let nodes: Vec<&str> = appeared.iter().map(|disk| disk.node.as_str()).collect();
        assert_eq!(
            nodes,
            ["/dev/sdc", "/dev/sdd"],
            "a slot that gained a medium and a disk that was not there"
        );
        assert!(
            new_disks(&after, &after).is_empty(),
            "nothing new is nothing new"
        );

        let said = upload_report(None, &[gadget]);
        assert!(
            said.contains("a disk did: /dev/sdd (29.72 GiB, usb)"),
            "{said}"
        );
        assert!(said.contains("--device /dev/sdd"), "{said}");
        assert!(!said.contains("did not reappear"), "{said}");
    }

    /// The flags are taken out of the command line before the positional
    /// arguments are read. A `--yes` still in the vector would be read as the
    /// LBA, and `flash --yes 64 boot.img` would be refused as an unparsable sector.
    /// This test pins the order the arguments are read in.
    #[test]
    fn a_flag_before_the_positionals_is_not_mistaken_for_the_lba() {
        let args = parse_flash(&mut arguments(&["--yes", "64", "boot.img"]))
            .expect("the flag is a flag, not the LBA");
        assert_eq!(args.target, Target::Lba(64));
        assert_eq!(args.path, "boot.img");
        assert!(args.yes);
        assert!(!args.dry_run);

        let args = parse_flash(&mut arguments(&["--dry-run", "0", "u-boot.img"]))
            .expect("the same, wherever the flag sits");
        assert_eq!(args.target, Target::Lba(0));
        assert!(args.dry_run);
        assert!(!args.yes);
    }

    /// A block device is named by its node, and a board by its bus and address.
    /// The leading slash alone tells them apart.
    #[test]
    fn a_block_device_is_named_by_its_node() {
        let selector: DeviceSelector = "/dev/sdb".parse().expect("a device node");
        assert_eq!(selector, DeviceSelector::Block("/dev/sdb".to_string()));
        assert_eq!(selector.to_string(), "/dev/sdb");

        // It names no board, whatever the board is: the two namespaces do not
        // overlap, and a selector that matched one of each would make `clone`
        // able to confuse them.
        assert!(!selector.names(&a_device()));

        // A bare kernel name is neither spelling, and the error says both.
        let error = "sdb".parse::<DeviceSelector>().expect_err("neither form");
        assert!(error.contains("/dev/sdb"), "{error}");
        assert!(error.contains("003:12"), "{error}");
    }

    /// The heading a command prints for a block device names what decides whether
    /// it is the right one. That is its name, its size, the bus it is on, and the
    /// serial number the open compares again.
    #[test]
    fn the_heading_for_a_block_device_names_it_and_its_size() {
        let described = Chosen::Block(a_card()).describe();
        assert!(described.contains("/dev/sdb"), "{described}");
        assert!(described.contains("29.72 GiB"), "{described}");
        assert!(described.contains("usb"), "{described}");
        assert!(
            described.contains("Serial:       000000001532"),
            "{described}"
        );
        let mut loop_device = a_card();
        loop_device.serial = None;
        assert!(
            !Chosen::Block(loop_device).describe().contains("Serial"),
            "a device with no serial prints no line for one"
        );
        assert!(
            !described.contains("Mounted"),
            "nothing is mounted on it: {described}"
        );

        let mut mounted = a_card();
        mounted.mounts = vec!["/media/x/BOOT".to_string()];
        let described = Chosen::Block(mounted).describe();
        assert!(
            described.contains("Mounted:      /media/x/BOOT"),
            "somebody else is using it, said before anything runs: {described}"
        );
    }

    /// The commands that speak a vendor protocol refuse a block device, and name
    /// themselves while doing it.
    #[test]
    fn a_vendor_command_refuses_a_block_device() {
        let block = Chosen::Block(a_card());
        let error = block.usb("chipver").expect_err("a disk runs no loader");
        let CliError::Usage(message) = error else {
            panic!("a person named the wrong kind of device, which is a usage problem");
        };
        assert!(message.contains("chipver"), "{message}");
        assert!(message.contains("/dev/sdb"), "{message}");

        assert!(
            a_chosen_board().usb("chipver").is_ok(),
            "a board is what they are for"
        );
    }

    /// `--soc` arms the wrong-loader gate, and a block device has no loader to
    /// gate on. The flag is refused rather than ignored. The plan prints no SoC
    /// line for a block device. A dropped flag would leave a person believing in
    /// a gate that is not there.
    #[test]
    fn a_soc_named_for_a_block_write_is_refused_rather_than_ignored() {
        let block = Chosen::Block(a_card());
        let soc = Soc::parse("rk3576").expect("pinned");

        assert!(
            block.reject_soc(None).is_ok(),
            "naming none is the normal case"
        );
        let error = block
            .reject_soc(Some(soc))
            .expect_err("there is no loader on a disk");
        let CliError::Usage(message) = error else {
            panic!("naming a SoC for a disk is a usage problem");
        };
        assert!(message.contains("no loader"), "{message}");
        assert!(
            message.contains("Drop --soc"),
            "it says what to do: {message}"
        );

        assert!(
            a_chosen_board().reject_soc(Some(soc)).is_ok(),
            "a board is exactly what --soc is for"
        );
    }

    /// The write plan for a block device says what guards it, and omits what does
    /// not apply.
    ///
    /// The USB plan's last two lines are the loader's answer and the verdict on
    /// it. Rendered here, they would print "the write will be refused until a SoC
    /// is named", which is false on this backend. A plan line that is reliably
    /// wrong teaches a person to skip the plan.
    #[test]
    fn a_block_write_plan_names_the_disk_and_omits_the_loader_gate() {
        let plan = WritePlan {
            lba: 2048,
            image_bytes: 4096,
            padding_bytes: 0,
            pad_byte: 0,
            route: None,
            sectors: 8,
            flash: FlashInfo {
                size_bytes: 31_914_983_424,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            // What a block device answers: nothing, and no SoC was named.
            chip_version: Vec::new(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };

        let rendered = render_plan(&Chosen::Block(a_card()), "boot.img", &plan, None);
        assert!(
            rendered.contains("This will overwrite 4.00 KiB of /dev/sdb."),
            "the disk is named in the sentence that says what dies: {rendered}"
        );
        assert!(
            !rendered.contains("loader says") && !rendered.contains("named SoC"),
            "there is no loader here to say anything: {rendered}"
        );
        assert!(
            rendered.contains("held") && rendered.contains("exclusively"),
            "what guards it instead: {rendered}"
        );
        assert!(
            rendered.contains("running system"),
            "and the refusal that has no override: {rendered}"
        );
        assert!(
            rendered.contains("device      "),
            "a disk's sectors are not flash: {rendered}"
        );
    }

    /// A flash behind a bootloader prompt is named by its medium and its port, and
    /// a medium pyrographer does not drive is refused by name.
    #[test]
    fn a_flash_behind_a_prompt_is_named_by_its_medium_and_port() {
        let selector: DeviceSelector = "ecnt@/dev/ttyUSB0".parse().expect("a medium and a port");
        assert_eq!(selector, DeviceSelector::Ecnt("/dev/ttyUSB0".to_string()));
        assert_eq!(selector.to_string(), "ecnt@/dev/ttyUSB0");
        assert_eq!(
            "ecnt@COM3".parse::<DeviceSelector>(),
            Ok(DeviceSelector::Ecnt("COM3".to_string()))
        );

        assert!("ecnt@".parse::<DeviceSelector>().is_err(), "no port");
        let error = "emmc0@/dev/ttyUSB0".parse::<DeviceSelector>().unwrap_err();
        assert!(error.contains("ecnt"), "{error}");
        // The other two spellings are untouched.
        assert!(matches!(
            "/dev/sdb".parse::<DeviceSelector>(),
            Ok(DeviceSelector::Block(_))
        ));
        assert!(matches!(
            "003:12".parse::<DeviceSelector>(),
            Ok(DeviceSelector::Usb { .. })
        ));
    }

    /// A write to the vendor flash says what the medium is, what pads it, and how
    /// it is read back, and refuses a SoC it has no loader answer for.
    #[test]
    fn a_vendor_flash_plan_names_its_medium_and_its_padding() {
        let identity = "_SPI_NAND_DEVICE_ID_W25N04L, 512 MiB in 256 KiB blocks; pool of 163 \
                        blocks; factory bad-block table in block 1885 lists 1: 1024; remap table \
                        in block 2047 maps 0";
        let plan = WritePlan {
            lba: 24,
            image_bytes: 306_812,
            padding_bytes: 217_476,
            pad_byte: 0xff,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 0x1d70_0000,
                sector_size: 0x4_0000,
                chip_id: Some(b"_SPI_NAND_DEVICE_ID_W25N04L".to_vec()),
            },
            medium: MediumAnswer::NotAsked,
            chip_version: identity.as_bytes().to_vec(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindowOnBoard,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };
        let device = Chosen::Ecnt("/dev/ttyUSB0".to_string());

        let rendered = render_plan(&device, "chainloader.itb", &plan, None);
        assert!(
            rendered.contains("the vendor flash behind /dev/ttyUSB0"),
            "{rendered}"
        );
        assert!(rendered.contains("of 0xff"), "{rendered}");
        assert!(rendered.contains(identity), "{rendered}");
        assert!(rendered.contains("board's own CRC-32"), "{rendered}");
        assert!(!rendered.contains("named SoC"), "{rendered}");
        assert_eq!(device.selector_form(), "ecnt@/dev/ttyUSB0");

        let soc = Soc::parse("rk3576").expect("pinned");
        let CliError::Usage(message) = device.reject_soc(Some(soc)).unwrap_err() else {
            panic!("naming a SoC for the vendor flash is a usage problem");
        };
        assert!(message.contains("Drop --soc"), "{message}");
        assert!(device.usb("chipver").is_err());
    }

    /// A clone onto a block device names both ends in full, so a person can catch
    /// a swapped source and destination.
    #[test]
    fn a_clone_onto_a_disk_names_both_ends() {
        let plan = ClonePlan {
            source_agent: AgentId::unattached(),
            source: FlashInfo {
                size_bytes: 8 * 512,
                sector_size: 512,
                chip_id: None,
            },
            source_medium: MediumAnswer::NotAsked,
            source_chip_version: Vec::new(),
            destination: WritePlan {
                lba: 0,
                image_bytes: 8 * 512,
                padding_bytes: 0,
                pad_byte: 0,
                route: None,
                sectors: 8,
                flash: FlashInfo {
                    size_bytes: 31_914_983_424,
                    sector_size: 512,
                    chip_id: None,
                },
                medium: MediumAnswer::NotAsked,
                chip_version: Vec::new(),
                soc: None,
                touches: Touches::NoTable,
                read_back: ReadBack::PerWindow,
                unpartitioned: Vec::new(),
                recovery: None,
                agent: AgentId::unattached(),
                fit: None,
                misplaced: None,
            },
        };

        let rendered = render_clone_plan(&a_chosen_board(), &Chosen::Block(a_card()), &plan);
        assert!(
            rendered.contains(
                "This will overwrite the whole of /dev/sdb (Generic Storage Device, serial \
                 000000001532)"
            ),
            "which device dies, with what tells it from another card like it: {rendered}"
        );
        assert!(
            rendered.contains("source       2207:350e on bus 003 address 12"),
            "and which is only read: {rendered}"
        );
    }

    /// The listing marks the disks that cannot be written. The line a person
    /// copies from it is the line they are about to act on.
    #[test]
    fn the_block_listing_marks_what_cannot_be_written() {
        let card = a_card();
        let mut system = a_card();
        system.name = "nvme0n1".to_string();
        system.node = "/dev/nvme0n1".to_string();
        system.carries_running_system = true;

        let lines = block_lines(&[card, system]);
        let mut rows = lines.lines();
        let first = rows.next().expect("the card");
        assert!(first.contains("/dev/sdb"), "{first}");
        assert!(
            !first.contains("refused"),
            "nothing is wrong with it: {first}"
        );
        // No trailing padding: the bus column is padded for a note that is not
        // there.
        assert_eq!(first, first.trim_end());

        let second = rows.next().expect("the system disk");
        assert!(
            second.contains("[refused: running system]"),
            "the one that would destroy the machine: {second}"
        );
    }

    /// An eMMC boot partition is named as the area of the card it is, beside why
    /// it takes no write.
    #[test]
    fn the_block_listing_names_an_emmc_area_by_its_card() {
        let mut boot = a_card();
        boot.name = "mmcblk0boot0".to_string();
        boot.node = "/dev/mmcblk0boot0".to_string();
        boot.read_only = true;
        let line = block_lines(&[boot]);
        assert!(line.contains("[boot0 of mmcblk0]"), "{line}");
        assert!(line.contains("[read-only: no write]"), "{line}");
    }

    /// The board `a_device` returns, as the thing a verb acts on.
    fn a_chosen_board() -> Chosen {
        Chosen::Usb(a_device())
    }

    /// A block device that is nobody's system disk: an SD card in a reader.
    ///
    /// It is built by hand rather than read from this machine. A test that
    /// depends on what is plugged into the machine running it can pass for the
    /// wrong reason.
    fn a_card() -> BlockDevice {
        BlockDevice {
            name: "sdb".to_string(),
            node: "/dev/sdb".to_string(),
            bytes: 31_914_983_424,
            logical_block: 512,
            physical_block: 512,
            removable: true,
            read_only: false,
            bus: pyrographer_core::block::Bus::Usb,
            model: Some("Generic Storage Device".to_string()),
            serial: Some("000000001532".to_string()),
            mounts: Vec::new(),
            carries_running_system: false,
            system_disks_unknown: false,
        }
    }

    fn a_device() -> DeviceInfo {
        DeviceInfo {
            vendor: pyrographer_core::discovery::Vendor::Rockchip,
            vendor_id: 0x2207,
            product_id: 0x350e,
            bcd_usb: 0x0201,
            mode: Mode::Loader,
            bus_id: "003".to_string(),
            device_address: 12,
            port_chain: Vec::new(),
            serial: None,
        }
    }

    /// The plan is the last thing a person reads before flash is overwritten.
    /// Every fact they need to catch a mistake must be in it:
    ///
    /// - Which board
    /// - Which loader is answering on it
    /// - Where the bytes land, in sectors and in bytes
    /// - How much of the image is padding
    /// - How big the part is
    #[test]
    fn the_plan_shows_everything_a_person_needs_to_refuse_it() {
        let plan = WritePlan {
            lba: 64,
            image_bytes: 1000,
            padding_bytes: 24,
            pad_byte: 0,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: vec![0x38, 0x38, 0x35, 0x33],
            soc: None,
            touches: Touches::Partitions(vec![Overlap {
                name: "uboot".to_string(),
                first_lba: 64,
                covered: 2,
                total: 8192,
                holds: None,
            }]),
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };

        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan, None);

        assert!(rendered.contains("2207:350e"), "the board: {rendered}");
        assert!(rendered.contains("boot.img"), "the image: {rendered}");
        assert!(
            rendered.contains("LBA range    64 through 65 (2 sectors)"),
            "where it lands: {rendered}"
        );
        assert!(
            rendered.contains("byte range   32768 through 33791"),
            "and in bytes: {rendered}"
        );
        assert!(
            rendered.contains("padded with 24 B"),
            "what is not the image: {rendered}"
        );
        assert!(
            rendered.contains("58.24 GiB"),
            "how big the part is: {rendered}"
        );
        assert!(
            rendered.contains("38 38 35 33") && rendered.contains("8853"),
            "which loader is answering: {rendered}"
        );
        assert!(
            rendered.contains("named SoC    none: the write will be refused"),
            "and the gate's verdict on it: {rendered}"
        );
        assert!(
            rendered.contains("Nothing here can be undone"),
            "what it costs to be wrong: {rendered}"
        );
        assert!(
            rendered.contains("read back and compared before the next one is written"),
            "and what it does to catch it: {rendered}"
        );
    }

    /// With `--backup`, the plan says where the copy goes and how much it holds,
    /// before the line that says nothing can be undone. Without it, it says
    /// nothing about a copy.
    #[test]
    fn a_plan_with_a_backup_says_where_the_copy_goes() {
        let plan = WritePlan {
            lba: 64,
            image_bytes: 1000,
            padding_bytes: 24,
            pad_byte: 0,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: Vec::new(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };
        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan, Some("before.img"));
        assert!(
            rendered.contains(
                "The 2 sectors it overwrites are copied to before.img before the write starts.\n\
                 Nothing here can be undone."
            ),
            "{rendered}"
        );
        let plain = render_plan(&a_chosen_board(), "boot.img", &plan, None);
        assert!(!plain.contains("copied"), "{plain}");
        assert!(!plain.contains("Warning:"), "{plain}");

        // A bootloader image aimed at a sector its BootROM does not read is the
        // plan's last word before the line that says nothing can be undone.
        let mut misplaced = plan.clone();
        misplaced.misplaced = Some(verbs::Misplaced {
            holds: pyrographer_core::codec::contents::Format::RockchipIdBlock,
            lba: 0,
            sector_size: 512,
        });
        let rendered = render_plan(&a_chosen_board(), "idbloader.img", &misplaced, None);
        assert!(
            rendered.contains(
                "Warning: The image begins with a Rockchip ID block (RKNS). A Rockchip BootROM \
                 reads an ID block from sector 64 of an eMMC or an SD card. This write starts \
                 at sector 0.\nNothing here can be undone."
            ),
            "{rendered}"
        );
    }

    /// A plan for a named SoC says whether an image write to it has run on a
    /// board, from the record the book's hardware-support page keeps.
    #[test]
    fn the_plan_says_whether_a_write_to_the_soc_has_run_on_a_board() {
        let plan = |soc: Option<&str>| WritePlan {
            lba: 64,
            image_bytes: 1024,
            padding_bytes: 0,
            pad_byte: 0,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: Vec::new(),
            soc: soc.map(|name| Soc::parse(name).expect("pinned")),
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };
        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan(Some("rk3588")), None);
        assert!(
            rendered.contains("Image writes to an RK3588S have run on a board"),
            "{rendered}"
        );
        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan(Some("rk3576")), None);
        assert!(
            rendered.contains("No image write to an RK3576 has run through pyrographer"),
            "{rendered}"
        );
        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan(None), None);
        assert!(!rendered.contains("on a board"), "{rendered}");
    }

    /// The plan says when the write is checked, in the backend's own words. A
    /// board that can be checked only after committing says so here, while a
    /// person is deciding whether to agree, and not afterwards.
    #[test]
    fn the_plan_says_when_a_write_would_be_checked() {
        let mut plan = WritePlan {
            lba: 64,
            image_bytes: 1000,
            padding_bytes: 24,
            pad_byte: 0,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: Vec::new(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };
        let per_window = render_plan(&a_chosen_board(), "boot.img", &plan, None);
        assert!(
            per_window.contains("stops the write at that window"),
            "{per_window}"
        );

        plan.read_back = ReadBack::AfterCommit;
        let after = render_plan(&a_chosen_board(), "boot.img", &plan, None);
        assert!(
            after.contains("can be read back only after the write is committed"),
            "{after}"
        );
        assert!(
            after.contains("already written"),
            "and what that costs: {after}"
        );
    }

    /// The plan names the medium the loader is addressing on a line of its own,
    /// beside the geometry it qualifies, and says nothing where nothing was asked.
    #[test]
    fn the_plan_names_the_medium_the_loader_is_addressing() {
        let mut plan = WritePlan {
            lba: 0,
            image_bytes: 1024,
            padding_bytes: 0,
            pad_byte: 0,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::Answered(StorageMedium::SpiNor),
            chip_version: Vec::new(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };
        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan, None);
        assert!(
            rendered.contains("  medium       SPI NOR, the medium the loader is addressing\n"),
            "{rendered}"
        );

        plan.medium = MediumAnswer::NotAsked;
        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan, None);
        assert!(!rendered.contains("  medium "), "{rendered}");
    }

    /// An image that fills its last sector has no padding, and the plan says
    /// nothing about padding. A "padded with 0 B" would be noise on the screen
    /// where noise costs the most.
    #[test]
    fn a_plan_with_no_padding_does_not_mention_padding() {
        let plan = WritePlan {
            lba: 0,
            image_bytes: 1024,
            padding_bytes: 0,
            pad_byte: 0,
            route: None,
            sectors: 2,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: Vec::new(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        };

        let rendered = render_plan(&a_chosen_board(), "boot.img", &plan, None);
        assert!(!rendered.contains("padded"), "{rendered}");
        assert!(rendered.contains("1.00 KiB"), "{rendered}");
    }

    /// `repair-table` reads its flags and defaults to asking, like every other
    /// write. An unpinned SoC is refused up front, because the parse runs the
    /// same `--soc` reader `flash` does.
    #[test]
    fn repair_table_reads_its_flags_and_refuses_an_unpinned_soc() {
        let args =
            parse_repair_table(&mut arguments(&["--soc", "rk3576"])).expect("a valid repair");
        assert_eq!(args.soc.map(|soc| soc.name()), Some("rk3576"));
        assert!(!args.yes, "it asks by default");
        assert!(!args.dry_run);
        assert_eq!(args.device, None);

        let error = parse_repair_table(&mut arguments(&["--soc", "rk3399"]))
            .expect_err("no board has pinned rk3399");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    /// `author-param` needs a medium and exactly one layout source, and reads the
    /// same `--soc` gate every write does.
    #[test]
    fn author_param_reads_a_medium_and_one_layout_source() {
        let args = parse_author_param(&mut arguments(&[
            "--soc",
            "rk3576",
            "--medium",
            "nand",
            "--layout",
            "board.txt",
        ]))
        .expect("a valid author");
        assert_eq!(args.medium, ParamMedium::Nand);
        assert_eq!(args.source, AuthorSource::Layout("board.txt".to_string()));
        assert_eq!(args.soc.map(|soc| soc.name()), Some("rk3576"));

        // No medium is a usage error: it decides where the copies go.
        assert!(matches!(
            parse_author_param(&mut arguments(&["--layout", "board.txt"])),
            Err(CliError::Usage(_))
        ));

        // Two sources at once is refused rather than half-obeyed.
        assert!(matches!(
            parse_author_param(&mut arguments(&[
                "--medium",
                "emmc",
                "--layout",
                "board.txt",
                "--from-block",
                "param.txt",
            ])),
            Err(CliError::Usage(_))
        ));
    }

    /// `author-gpt` takes exactly one layout source, and the same `--soc` gate
    /// every write does. Unlike `author-param`, it needs no medium.
    #[test]
    fn author_gpt_reads_one_layout_source() {
        let args = parse_author_gpt(&mut arguments(&[
            "--soc",
            "rk3576",
            "--layout",
            "board.txt",
        ]))
        .expect("a valid author");
        assert_eq!(args.source, GptSource::Layout("board.txt".to_string()));
        assert_eq!(args.soc.map(|soc| soc.name()), Some("rk3576"));
        assert!(!args.yes, "it asks by default");

        // mtdparts is the other source.
        let args = parse_author_gpt(&mut arguments(&["--mtdparts", "cmdline.txt"]))
            .expect("a valid author");
        assert_eq!(args.source, GptSource::Mtdparts("cmdline.txt".to_string()));

        // No source at all is a usage error.
        assert!(matches!(
            parse_author_gpt(&mut arguments(&["--soc", "rk3576"])),
            Err(CliError::Usage(_))
        ));

        // Two sources at once is refused rather than half-obeyed.
        assert!(matches!(
            parse_author_gpt(&mut arguments(&[
                "--layout",
                "board.txt",
                "--mtdparts",
                "cmdline.txt",
            ])),
            Err(CliError::Usage(_))
        ));
    }

    /// The repair plan is the last thing a person reads before a GPT is
    /// overwritten. It names everything they need to see that this is not the
    /// board they meant:
    ///
    /// - The copy it rewrites
    /// - The copy it rebuilds from
    /// - The partitions it restores
    /// - The loader answering
    /// - The wrong-loader verdict
    #[test]
    fn the_repair_plan_shows_the_copy_it_rewrites_and_what_it_restores() {
        let plan = SegmentedPlan {
            agent: AgentId::unattached(),
            format: TableFormat::Gpt,
            action: TableAction::Repair {
                source: "the backup GPT in the device's last sector".to_string(),
                leaves: "The intact copy is not touched.",
            },
            partitions: vec![
                Partition {
                    name: "uboot".to_string(),
                    first_lba: 16384,
                    sectors: 8192,
                    bootable: false,
                },
                Partition {
                    name: "trust".to_string(),
                    first_lba: 24576,
                    sectors: 8192,
                    bootable: false,
                },
            ],
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            // The pinned RK3576 reply, so the gate's verdict reads as a match.
            chip_version: vec![0x36, 0x37, 0x35, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            soc: Some(Soc::parse("rk3576").expect("pinned")),
            read_back: pyrographer_core::agent::ReadBack::PerWindow,
            segments: vec![Segment {
                what: "the primary GPT (sector 1 onward)".to_string(),
                lba: 1,
                bytes: vec![0u8; 1024],
                touches: Touches::Partitions(Vec::new()),
            }],
            boot_fixup: None,
            recovery: None,
            sector_zero_left: None,
        };

        let rendered = render_segmented_plan(&a_chosen_board(), &plan);

        assert!(rendered.contains("2207:350e"), "the board: {rendered}");
        assert!(
            rendered.contains("repair the GPT table"),
            "the act: {rendered}"
        );
        assert!(
            rendered.contains("primary GPT"),
            "the copy rewritten: {rendered}"
        );
        assert!(
            rendered.contains("backup GPT in the device's last sector"),
            "the copy rebuilt from: {rendered}"
        );
        assert!(
            rendered.contains("uboot") && rendered.contains("trust"),
            "what it restores: {rendered}"
        );
        assert!(
            rendered.contains("LBA 1 through 2"),
            "where it lands: {rendered}"
        );
        assert!(
            rendered.contains("36 37 35 33") && rendered.contains("6753"),
            "which loader is answering: {rendered}"
        );
        assert!(
            rendered.contains("rk3576: the loader's answer matches"),
            "the gate's verdict: {rendered}"
        );
        assert!(
            rendered.contains("intact copy is not touched"),
            "the safety net: {rendered}"
        );
        // The backend's own account of when the write is proved to have landed,
        // not a sentence this renderer wrote: a table write is a write, and
        // `ReadBack` is where that fact is worded once.
        assert!(
            rendered.contains("read back and compared before the next one is written"),
            "when it is checked: {rendered}"
        );
        assert!(
            rendered.contains("Nothing here can be undone"),
            "what it costs to be wrong: {rendered}"
        );
        assert!(
            !rendered.contains("keeps"),
            "a disk with no fix-up has nothing kept to state: {rendered}"
        );

        // The same repair over a disk carrying the JH7110 boot ROM's fix-up says
        // it keeps it, in core's words, and where the ROM will look.
        let plan = SegmentedPlan {
            agent: AgentId::unattached(),
            boot_fixup: Some(pyrographer_core::codec::splhdr::DiskFixup {
                backup_offset: 0x20_0000,
            }),
            ..plan
        };
        let rendered = render_segmented_plan(&a_chosen_board(), &plan);
        assert!(
            rendered.contains("keeps") && rendered.contains("eMMC fix-up"),
            "the fix-up kept: {rendered}"
        );
        assert!(
            rendered.contains("byte 0x200000, outside every partition"),
            "where the ROM loads its SPL: {rendered}"
        );
    }

    /// A repair that rebuilds the primary and restores sector 0 lists both segments,
    /// warns that the partitions came from the backup, and closes by naming what it
    /// rewrote. One that leaves sector 0 says why. A plan with neither warns of
    /// nothing.
    #[test]
    fn the_repair_plan_warns_of_an_old_backup_and_of_a_sector_zero_it_leaves() {
        let segment = |what: &str, lba| Segment {
            what: what.to_string(),
            lba,
            bytes: vec![0u8; 512],
            touches: Touches::Partitions(Vec::new()),
        };
        let mut plan = SegmentedPlan {
            agent: AgentId::unattached(),
            format: TableFormat::Gpt,
            action: TableAction::Repair {
                source: "the backup GPT in the device's last sector".to_string(),
                leaves: "The intact copy is not touched.",
            },
            partitions: Vec::new(),
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: Vec::new(),
            soc: None,
            read_back: pyrographer_core::agent::ReadBack::PerWindow,
            segments: vec![
                segment("the primary GPT (sector 1 onward)", 1),
                segment("the protective MBR in sector 0", 0),
            ],
            boot_fixup: None,
            recovery: Some(pyrographer_core::partition::TableRecovery {
                primary_detail: "its signature at sector 1 is gone".to_string(),
                recovered_from: "the backup GPT in the device's last sector".to_string(),
            }),
            sector_zero_left: None,
        };
        let rendered = render_segmented_plan(&a_chosen_board(), &plan);
        for wanted in [
            "the primary GPT (sector 1 onward)",
            "the protective MBR in sector 0",
            "warning",
            "signature at sector 1 is gone",
            "older than what was on the disk",
        ] {
            assert!(
                rendered.contains(wanted),
                "missing {wanted:?} in:\n{rendered}"
            );
        }
        assert_eq!(
            closing_line(&plan),
            "Rewrote each of these, and read every window back:\n  \
             the primary GPT (sector 1 onward)\n  \
             the protective MBR in sector 0"
        );

        plan.recovery = None;
        plan.sector_zero_left = Some("it holds an MBR partition table".to_string());
        let rendered = render_segmented_plan(&a_chosen_board(), &plan);
        assert!(
            rendered.contains("warning") && rendered.contains("it holds an MBR partition table"),
            "{rendered}"
        );

        plan.sector_zero_left = None;
        let rendered = render_segmented_plan(&a_chosen_board(), &plan);
        assert!(!rendered.contains("warning"), "{rendered}");
    }

    /// The plan reads the partition table to print the `touches` line. A person
    /// cannot check "LBA 16384, 8192 sectors" against anything they know. They
    /// can check "the whole of uboot". If they meant to write `boot`, that line
    /// is where they stop.
    #[test]
    fn the_plan_names_the_partitions_the_write_would_land_in() {
        let touches = Touches::Partitions(vec![
            Overlap {
                name: "uboot".to_string(),
                first_lba: 16384,
                covered: 8192,
                total: 8192,
                holds: Some(Contents::Format(Format::Fit { images: 3 })),
            },
            Overlap {
                name: "trust".to_string(),
                first_lba: 24576,
                covered: 100,
                total: 8192,
                holds: None,
            },
        ]);

        let rendered = render_touches(&touches, &[]);
        assert!(
            rendered.contains("now holds a FIT image holding 3 images"),
            "what the write destroys, under the partition it is in: {rendered}"
        );
        assert_eq!(
            rendered.matches("now ").count(),
            1,
            "a partition nothing read gets no second line: {rendered}"
        );

        assert!(
            rendered.contains("uboot") && rendered.contains("the whole of it (8192 sectors)"),
            "the partition it fills: {rendered}"
        );
        assert!(
            rendered.contains("trust") && rendered.contains("100 of its 8192 sectors"),
            "and the one it runs into: {rendered}"
        );
    }

    /// A write outside every partition overlaps nothing, and "nothing" must not
    /// render as a blank. On a Rockchip board, the sectors outside every
    /// partition hold the bootloader. Such a write is either exactly what was
    /// meant or a write into a gap, and the plan says it cannot tell which.
    #[test]
    fn a_write_that_lands_in_no_partition_says_so_rather_than_saying_nothing() {
        let rendered = render_touches(&Touches::Partitions(Vec::new()), &[]);
        assert!(rendered.contains("no partition"), "{rendered}");
        assert!(rendered.contains("outside"), "{rendered}");
    }

    /// A write that begins outside every partition, on a bootloader the plan
    /// recognized, leads with core's sentence for it. With no partition after it,
    /// that sentence replaces the plain "no partition" line, which it already says.
    #[test]
    fn a_write_outside_every_partition_names_the_bootloader_it_replaces() {
        let boot0 = Unpartitioned {
            first_lba: 16,
            sectors: 1008,
            holds: Some(Held {
                lba: 16,
                format: Format::AllwinnerBoot0(Checksum::Intact),
            }),
        };
        let rendered = render_touches(
            &Touches::Partitions(Vec::new()),
            std::slice::from_ref(&boot0),
        );
        assert!(
            rendered.contains(
                "touches      sectors 16-1023 lie outside every partition, and hold an Allwinner \
                 boot0 (eGON.BT0, checksum intact)"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("no partition:"), "{rendered}");

        // A write that runs on into a partition names the stretch first, then the
        // partition, in the order they sit on the flash.
        let touches = Touches::Partitions(vec![Overlap {
            name: "1".to_string(),
            first_lba: 2048,
            covered: 100,
            total: 100_000,
            holds: Some(Contents::Format(Format::Fat(32))),
        }]);
        let rendered = render_touches(&touches, std::slice::from_ref(&boot0));
        let stretch = rendered.find("sectors 16-1023").expect("the stretch");
        let partition = rendered
            .find("100 of its 100000 sectors")
            .expect("the partition");
        assert!(stretch < partition, "{rendered}");
    }

    /// pyrographer can fail to know in two different ways. A board with no table
    /// is a normal board. A board whose table fails its checksum is damaged.
    /// Rendering that as an empty list would tell a person about to overwrite it
    /// that nothing was there.
    #[test]
    fn a_plan_that_cannot_read_the_table_says_which_kind_of_cannot() {
        let rendered = render_touches(&Touches::NoTable, &[]);
        assert!(rendered.contains("no partition table"), "{rendered}");

        let rendered = render_touches(
            &Touches::UnreadableTable {
                format: "GPT",
                detail: "the header's CRC is 0x1 and the header says 0x2".to_string(),
            },
            &[],
        );
        assert!(rendered.contains("GPT"), "{rendered}");
        assert!(rendered.contains("is damaged"), "{rendered}");
        assert!(rendered.contains("CRC"), "the detail: {rendered}");
    }

    /// A clone overwrites every partition on the board, and an Android layout can
    /// run to thirty. The list is capped so the screen stays readable. The line
    /// that replaces the rest says how many, because a list that stopped silently
    /// would read as a shorter list.
    #[test]
    fn a_long_list_of_partitions_is_capped_and_says_how_many_it_dropped() {
        let touches = Touches::Partitions(
            (0..PARTITIONS_LISTED + 5)
                .map(|i| Overlap {
                    name: format!("part{i}"),
                    first_lba: i as u64 * 1024,
                    covered: 1024,
                    total: 1024,
                    holds: None,
                })
                .collect(),
        );

        let rendered = render_touches(&touches, &[]);
        assert!(rendered.contains("part0"), "{rendered}");
        assert!(
            rendered.contains(&format!("part{}", PARTITIONS_LISTED - 1)),
            "the last one shown: {rendered}"
        );
        assert!(
            !rendered.contains(&format!("part{PARTITIONS_LISTED}")),
            "the first one dropped: {rendered}"
        );
        assert!(rendered.contains("... and 5 more"), "{rendered}");
    }

    /// A table is rendered as what a person acts on: a name, a place, and a
    /// length. A GPT also records type and instance GUIDs, and neither changes
    /// what a person does next.
    #[test]
    fn a_partition_table_is_rendered_as_names_places_and_lengths() {
        let table = PartitionTable {
            format: TableFormat::Gpt,
            partitions: vec![Partition {
                name: "boot".to_string(),
                first_lba: 32768,
                sectors: 229_376,
                bootable: false,
            }],
            recovery: None,
        };

        let rendered = render_partitions(&table, 512);
        assert!(rendered.contains("GPT"), "the format: {rendered}");
        assert!(rendered.contains("boot"), "the name: {rendered}");
        assert!(rendered.contains("32768"), "where it starts: {rendered}");
        assert!(rendered.contains("229376"), "how far it runs: {rendered}");
        assert!(rendered.contains("112.00 MiB"), "and in bytes: {rendered}");
        // A healthy table leads with the list, not a warning.
        assert!(
            !rendered.contains("Warning"),
            "no caution on a healthy table: {rendered}"
        );
    }

    /// `firmware-info` names the loader's SoC claim and, beneath it, what the
    /// container's signature flag says.
    #[test]
    fn firmware_info_says_whether_the_loader_is_signed() {
        let file = pyrographer_core::testing::firmware_package_for_a_board();
        let mut image = SyncReader::new(file.as_slice());
        let package = pollster::block_on(firmware::read(
            &mut image,
            file.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the fixture is intact");

        let rendered = render_package("update.img", &package);
        let loader_row = rendered
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("loader "))
            .take(2)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(loader_row.contains("\"6753\" (rk3576)"), "{loader_row}");
        assert!(
            loader_row.ends_with("Its signature flag is 00: the container says it is unsigned."),
            "{loader_row}"
        );
    }

    /// A table that marks a partition bootable gains a column saying which, and
    /// the plan's partition lines carry the same word.
    #[test]
    fn a_bootable_partition_is_marked_where_it_is_listed() {
        let partition = |name: &str, first_lba, bootable| Partition {
            name: name.to_string(),
            first_lba,
            sectors: 2048,
            bootable,
        };
        let table = PartitionTable {
            format: TableFormat::Gpt,
            partitions: vec![
                partition("uboot", 2048, false),
                partition("rootfs", 4096, true),
            ],
            recovery: None,
        };

        let rendered = render_partitions(&table, 512);
        assert!(rendered.contains("  BOOTABLE\n"), "the column: {rendered}");
        assert!(
            rendered.contains("1.00 MiB    yes\n"),
            "the mark: {rendered}"
        );
        assert!(
            rendered.contains("1.00 MiB\n"),
            "no mark, no padding: {rendered}"
        );

        let lines = render_partition_lines(&table.partitions);
        assert_eq!(
            lines,
            [
                "uboot            2048 sectors",
                "rootfs           2048 sectors, bootable"
            ]
        );
    }

    /// A table recovered from the backup leads with the reason: the partitions
    /// are the backup's, and the device's primary copy is damaged. A person
    /// reading a table from a board they are about to write to must see that
    /// before the list.
    #[test]
    fn a_recovered_partition_table_warns_that_the_primary_is_damaged() {
        let table = PartitionTable {
            format: TableFormat::Gpt,
            partitions: vec![Partition {
                name: "boot".to_string(),
                first_lba: 32768,
                sectors: 229_376,
                bootable: false,
            }],
            recovery: Some(TableRecovery {
                primary_detail: "the header's CRC is 0x00000000, and the header says 0xdeadbeef"
                    .to_string(),
                recovered_from: "the backup GPT in the device's last sector".to_string(),
            }),
        };

        let rendered = render_partitions(&table, 512);
        assert!(rendered.contains("Warning"), "it warns: {rendered}");
        assert!(
            rendered.contains("primary GPT is damaged"),
            "it names what is wrong: {rendered}"
        );
        assert!(
            rendered.contains("backup GPT in the device's last sector"),
            "it says where the good copy was: {rendered}"
        );
        assert!(
            rendered.contains("CRC"),
            "it carries the detail: {rendered}"
        );
        // And the partitions are still shown -- the recovery is a caution beside a
        // real table, not a refusal.
        assert!(
            rendered.contains("boot"),
            "the partitions still list: {rendered}"
        );
    }

    /// pico-args returns what it is asked for and leaves the rest, so an argument
    /// nobody read would be silently ignored. `flash --partition boot 64 boot.img`
    /// would take `64` as the file to write, and never mention `boot.img`. On a
    /// command that overwrites a board, a stray argument is refused.
    #[test]
    fn an_argument_nothing_reads_is_a_usage_problem_and_not_a_shrug() {
        let mut args = arguments(&["--partition", "boot", "64", "boot.img"]);
        let parsed = parse_flash(&mut args).expect("the partition and a file parse");

        // `64` was read as the file, and `boot.img` is sitting there unread.
        assert_eq!(parsed.path, "64");

        let error = no_more(args).expect_err("boot.img was never read");
        let CliError::Usage(message) = error else {
            panic!("a stray argument is a usage problem: {error:?}");
        };
        assert!(message.contains("boot.img"), "{message}");

        // And a command line where everything was read is fine.
        let mut args = arguments(&["--partition", "boot", "boot.img"]);
        parse_flash(&mut args).expect("a valid flash");
        no_more(args).expect("nothing is left over");
    }

    /// A recovery names a port, an agent, and at least one thing to write. It
    /// selects no bus device, because there is nothing to scan. A serial port is a
    /// path, not a device on a bus.
    #[test]
    fn recover_reads_its_port_agent_and_files() {
        let args = parse_recover(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--agent",
            "recovery.bin",
            "--spl",
            "spl.bin",
            "--uboot",
            "u-boot.itb",
        ]))
        .expect("a valid recovery");

        assert_eq!(
            args,
            RecoverArgs {
                port: "/dev/ttyUSB0".to_string(),
                agent: "recovery.bin".to_string(),
                spl: Some("spl.bin".to_string()),
                uboot: Some("u-boot.itb".to_string()),
                yes: false,
                dry_run: false,
                verbose: false,
                wire_log: None,
            }
        );

        // One stage alone parses. Whether it is a valid recovery is the plan's
        // call, which looks at the files.
        let args = parse_recover(&mut arguments(&[
            "--port", "COM3", "--agent", "a.bin", "--uboot", "u.itb",
        ]))
        .expect("a U-Boot-only recovery");
        assert_eq!(args.spl, None);
        assert_eq!(args.uboot.as_deref(), Some("u.itb"));
    }

    /// A recovery that writes neither an SPL nor a U-Boot has no meaning. It is
    /// refused as a usage error before any port is opened.
    #[test]
    fn a_recover_with_neither_spl_nor_uboot_is_a_usage_problem() {
        let error = parse_recover(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--agent",
            "recovery.bin",
        ]))
        .expect_err("there is nothing to write");

        let CliError::Usage(message) = error else {
            panic!("nothing to write is a usage problem: {error:?}");
        };
        assert!(message.contains("--spl or --uboot"), "{message}");
    }

    /// `recover` writes the boot flash and takes no medium. A `--target` left over
    /// from habit is not read, and is refused as an argument nothing used rather
    /// than ignored.
    #[test]
    fn a_recover_target_is_not_an_option() {
        let mut args = arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--target",
            "emmc",
            "--agent",
            "recovery.bin",
            "--uboot",
            "u-boot.itb",
        ]);
        parse_recover(&mut args).expect("the options recover does take");
        assert!(no_more(args).is_err(), "--target is left over, and refused");
    }

    /// Every other write is read back, and a StarFive recovery cannot be. The
    /// plan a person confirms must say so plainly. It also names the port, and
    /// where each stage goes and under which menu entry.
    #[test]
    fn the_recovery_plan_says_where_each_stage_goes_and_that_it_is_not_read_back() {
        let plan = RecoveryPlan {
            agent_bytes: 160 * 1024,
            agent_crc32: 0,
            stages: vec![
                PlannedStage {
                    kind: StageKind::Spl,
                    menu_option: 0,
                    image_bytes: 128 * 1024,
                    offset: 0,
                    backup_offset: Some(0x20_0000),
                    origin: Some(Origin::HeaderedHere),
                    crc32: 0,
                },
                PlannedStage {
                    kind: StageKind::UBoot,
                    menu_option: 2,
                    image_bytes: 3 * 1024 * 1024,
                    offset: 0x10_0000,
                    backup_offset: None,
                    origin: None,
                    crc32: 0,
                },
            ],
            verified: false,
        };

        let rendered = render_recovery_plan("/dev/ttyUSB0", &plan);

        assert!(rendered.contains("/dev/ttyUSB0"), "the port: {rendered}");
        assert!(rendered.contains("boot flash"), "the medium: {rendered}");
        assert!(
            rendered.contains("at 0x0, agent menu entry 0, headered here"),
            "the SPL stage: {rendered}"
        );
        assert!(
            rendered.contains("at 0x100000, agent menu entry 2"),
            "the U-Boot stage: {rendered}"
        );
        assert!(
            rendered.contains("backup copy of the SPL at 0x200000"),
            "where the backup copy lands: {rendered}"
        );
        assert!(
            rendered.contains("Warning: this write is not read back"),
            "the one line it exists for: {rendered}"
        );
        assert!(
            rendered.contains("Nothing here can be undone"),
            "and what it costs: {rendered}"
        );
    }

    /// A JH7110 RAM boot names a port, the ROM and both files, and the prompt
    /// defaults to mainline's.
    #[test]
    fn uartboot_reads_its_port_files_and_prompt() {
        let args = parse_uartboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--rom",
            "jh7110",
            "--spl",
            "u-boot-spl.bin.normal.out",
            "--uboot",
            "u-boot.itb",
        ]))
        .expect("a valid RAM boot");
        assert_eq!(
            args,
            UartbootArgs {
                port: "/dev/ttyUSB0".to_string(),
                rom: UartbootRom::Jh7110 {
                    spl: "u-boot-spl.bin.normal.out".to_string(),
                    uboot: "u-boot.itb".to_string(),
                },
                prompt: "=> ".to_string(),
                verbose: false,
                wire_log: None,
            }
        );

        let error = parse_uartboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--rom",
            "jh7110",
            "--spl",
            "s",
        ]))
        .expect_err("no U-Boot");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    /// A MediaTek RAM boot names its chip, BL2 and FIP, and runs at the default
    /// rates unless it is given others.
    #[test]
    fn uartboot_reads_a_mediatek_chip_its_files_and_rates() {
        let args = parse_uartboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--rom",
            "MT7986A",
            "--bl2",
            "bl2.bin",
            "--fip",
            "emmc-bl31-uboot.fip",
            "--prompt",
            "MT7986> ",
        ]))
        .expect("a valid MediaTek RAM boot");
        assert_eq!(
            args.rom,
            UartbootRom::Mediatek {
                chip: mediatek::Chip::parse("mt7986").unwrap(),
                bl2: "bl2.bin".to_string(),
                fip: "emmc-bl31-uboot.fip".to_string(),
                rates: mediatek::Rates::default(),
            }
        );
        assert_eq!(args.prompt, "MT7986> ");

        let args = parse_uartboot(&mut arguments(&[
            "--port",
            "COM3",
            "--rom",
            "mt7986",
            "--bl2",
            "b",
            "--fip",
            "f",
            "--bl2-baud",
            "115200",
            "--fip-baud",
            "460800",
        ]))
        .expect("rates given");
        let UartbootRom::Mediatek { rates, .. } = args.rom else {
            panic!("a MediaTek boot");
        };
        assert_eq!(
            rates,
            mediatek::Rates {
                bl2: 115_200,
                fip: 460_800
            }
        );
    }

    /// `--rom` is required and has no default, a ROM nobody knows is refused, and
    /// a flag for the other ROM's files is refused rather than ignored.
    #[test]
    fn uartboot_is_told_its_rom_and_refuses_the_other_roms_files() {
        let usage = |argv: &[&str]| match parse_uartboot(&mut arguments(argv)) {
            Err(CliError::Usage(message)) => message,
            other => panic!("expected a usage error: {other:?}"),
        };

        let message = usage(&["--port", "p", "--spl", "s", "--uboot", "u"]);
        assert!(message.contains("--rom"), "{message}");
        assert!(message.contains("jh7110 or mt7986"), "{message}");

        let message = usage(&["--port", "p", "--rom", "rk3576", "--bl2", "b", "--fip", "f"]);
        assert!(message.contains("not 'rk3576'"), "{message}");

        let message = usage(&[
            "--port", "p", "--rom", "jh7110", "--spl", "s", "--uboot", "u", "--fip", "f",
        ]);
        assert!(message.contains("no --fip"), "{message}");

        let message = usage(&[
            "--port", "p", "--rom", "mt7986", "--bl2", "b", "--fip", "f", "--spl", "s",
        ]);
        assert!(message.contains("no --spl"), "{message}");

        let message = usage(&["--port", "p", "--rom", "mt7986", "--bl2", "b"]);
        assert!(message.contains("--fip"), "{message}");
    }

    /// A MediaTek plan names the chip, both files with their rates, and that the
    /// board starts powered off.
    #[test]
    fn a_mediatek_plan_says_what_goes_where_and_to_start_with_the_board_off() {
        let plan = mediatek::UartBootPlan {
            chip: mediatek::Chip::parse("mt7986").unwrap(),
            bl2_bytes: 189_696,
            bl2_checksum: 0xaf88,
            fip_bytes: 275_377,
            rates: mediatek::Rates::default(),
        };
        let rendered = render_mediatek_plan("/dev/ttyUSB0", &plan);
        assert!(
            rendered.contains("an MT7986 board over /dev/ttyUSB0"),
            "{rendered}"
        );
        assert!(rendered.contains("Nothing is written"), "{rendered}");
        assert!(
            rendered.contains("185.25 KiB, sent to the BootROM at 460800 baud, run at 0x201000"),
            "{rendered}"
        );
        assert!(
            rendered.contains("sent to BL2 at 921600 baud"),
            "{rendered}"
        );
        assert!(rendered.contains("must be powered off now"), "{rendered}");
    }

    /// Every serial command takes `--wire-log`, and the two that run a transfer
    /// take `--verbose` too.
    #[test]
    fn the_serial_commands_read_the_wire_log_and_verbose() {
        let args = parse_uartboot(&mut arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--rom",
            "jh7110",
            "--spl",
            "s",
            "--uboot",
            "u",
            "--verbose",
            "--wire-log",
            "boot.log",
        ]))
        .expect("a RAM boot with a log");
        assert!(args.verbose);
        assert_eq!(args.wire_log.as_deref(), Some("boot.log"));

        let line = parse_line(&mut arguments(&["--port", "COM3", "--wire-log", "c.log"]))
            .expect("a line with a log");
        assert_eq!(line.wire_log.as_deref(), Some("c.log"));
    }

    /// The bytes a wire log shows going one way, read back out of its hex column.
    fn logged(log: &str, mark: char) -> Vec<u8> {
        log.lines()
            .filter(|line| line.chars().nth(13) == Some(mark))
            .flat_map(|line| {
                let hex = &line[15..line.find("  |").expect("the ASCII column")];
                hex.split_whitespace()
                    .map(|byte| u8::from_str_radix(byte, 16).expect("hex"))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// **The wire log holds exactly what crossed the line.** A StarFive RAM boot
    /// runs against a scripted board, through the log `--wire-log` writes. Read
    /// back out of the log's hex, every byte that went out is a byte the script
    /// expected, in order, and every byte that came in is one the script supplied.
    #[test]
    fn a_wire_log_holds_exactly_what_crossed_the_line() {
        use pyrographer_core::codec::splhdr;
        use pyrographer_core::codec::xmodem::{self, BlockSize};
        use pyrographer_core::transport::testing::{ScriptedSerial, SerialStep};
        use pyrographer_core::uboot::INTERRUPT;

        let spl: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        let mut uboot = vec![0xd0, 0x0d, 0xfe, 0xed];
        uboot.extend((0..1500u32).map(|i| (i * 13) as u8));

        let mut steps = vec![SerialStep::Rx(b"(C)StarFive\r\nCCCCCCCCCCCC".to_vec())];
        for (i, chunk) in splhdr::build(&spl).chunks(128).enumerate() {
            let seq = (i + 1) as u8;
            steps.push(SerialStep::ExpectTx(xmodem::block(
                BlockSize::Small,
                seq,
                chunk,
            )));
            steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        }
        steps.push(SerialStep::ExpectTx(vec![xmodem::EOT]));
        steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        steps.push(SerialStep::Rx(b"Trying to boot from UART\r\nC".to_vec()));
        steps.push(SerialStep::ExpectTx(xmodem::ymodem_header(
            "u-boot.itb",
            uboot.len() as u64,
        )));
        steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        steps.push(SerialStep::Timeout);
        steps.push(SerialStep::Rx(vec![xmodem::CRC_REQUEST]));
        for (i, chunk) in uboot.chunks(1024).enumerate() {
            let seq = (i + 1) as u8;
            steps.push(SerialStep::ExpectTx(xmodem::block(
                BlockSize::Large,
                seq,
                chunk,
            )));
            steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        }
        steps.push(SerialStep::ExpectTx(vec![xmodem::EOT]));
        steps.push(SerialStep::Rx(vec![
            xmodem::ACK,
            xmodem::ACK,
            xmodem::CRC_REQUEST,
        ]));
        steps.push(SerialStep::ExpectTx(xmodem::ymodem_end()));
        steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        steps.push(SerialStep::Rx(
            b"\r\nU-Boot 2026.10\r\nHit any key to stop autoboot:  2 ".to_vec(),
        ));
        steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
        steps.push(SerialStep::Rx(b"\x08\x08\x08 0 \r\n=> ".to_vec()));

        let mut log = WireLog::over(Some(Vec::new()));
        {
            let mut tap = |event: Wire<'_>| log.record(event);
            let mut serial = Wiretap::new(ScriptedSerial::new(steps.clone()), &mut tap);
            pollster::block_on(starfive::uart_boot(
                &mut serial,
                &UartBootRequest {
                    spl: &spl,
                    uboot: &uboot,
                },
                "=> ",
                &mut |_| {},
                &mut |_| {},
                &mut |_| {},
                &Cancel::new(),
            ))
            .expect("the RAM boot follows the script");
            serial.into_inner().assert_drained();
        }
        let log = String::from_utf8(log.finish().expect("a log")).expect("text");

        let carried = |pick: fn(&SerialStep) -> Option<&Vec<u8>>| -> Vec<u8> {
            steps.iter().filter_map(pick).flatten().copied().collect()
        };
        let sent = carried(|step| match step {
            SerialStep::ExpectTx(bytes) => Some(bytes),
            _ => None,
        });
        let received = carried(|step| match step {
            SerialStep::Rx(bytes) => Some(bytes),
            _ => None,
        });
        assert_eq!(logged(&log, '>'), sent, "every byte written, in order");
        assert_eq!(logged(&log, '<'), received, "every byte read, in order");
    }

    /// Core's hints name an action, because the window shows them too. Keyed on
    /// the error, the CLI names the command for that action on the next line. A
    /// person at a prompt still learns what to type.
    #[test]
    fn a_neutral_hint_is_followed_by_the_command_that_carries_it_out() {
        let maskrom = Error::WrongMode {
            found: "maskrom",
            needed: "loader",
        };
        assert!(maskrom.hint().is_some(), "core offers the action");
        assert_eq!(error_next_step(&maskrom), Some(RUN_DB));
        assert!(RUN_DB.contains("pyrographer db --loader"), "{RUN_DB}");

        let mismatch = Error::LoaderMismatch {
            named: "rk3576",
            expected: vec![0x36, 0x37, 0x35, 0x33],
            length: 16,
            answered: vec![0x38, 0x38, 0x35, 0x33],
        };
        assert_eq!(error_next_step(&mismatch), Some(RUN_CHIPVER));
        assert!(RUN_CHIPVER.contains("pyrographer chipver"), "{RUN_CHIPVER}");

        let gpt = Error::CorruptTable {
            format: TableFormat::Gpt.name(),
            detail: "the header's CRC is 0x1 and the header says 0x2".to_string(),
        };
        let step = error_next_step(&gpt).expect("a damaged GPT has commands");
        assert!(
            step.contains("pyrographer repair-table") && step.contains("pyrographer author-gpt"),
            "{step}"
        );

        let param = Error::CorruptTable {
            format: TableFormat::RockchipParam.name(),
            detail: "no copy checks".to_string(),
        };
        let step = error_next_step(&param).expect("a damaged parameter has commands");
        assert!(
            step.contains("pyrographer repair-param") && step.contains("pyrographer author-param"),
            "{step}"
        );

        // Past a loader's read limit, the route is U-Boot's mass-storage gadget.
        let limit = Error::ReadLimit {
            what: "this write".to_string(),
            soc: "rk3576",
            limit: 65536,
            last: 70000,
            read: false,
        };
        assert!(limit.hint().is_some(), "core offers the action");
        assert_eq!(error_next_step(&limit), Some(RUN_UMS));
        assert!(
            RUN_UMS.contains("pyrographer uboot --gadget ums"),
            "{RUN_UMS}"
        );

        // A loader-mode refusal of a mass-storage board names no upload: the
        // board needs no loader, and the line would send somebody the wrong way.
        let mass_storage = Error::WrongMode {
            found: "mass storage",
            needed: "loader",
        };
        assert_eq!(error_next_step(&mass_storage), None);
        assert_eq!(error_next_step(&Error::DeviceNotFound), None);
    }

    /// A reset into maskrom leaves the board needing a loader, and core's outcome
    /// says so in words. The CLI follows it with the command. No other mode leaves
    /// a step to take.
    #[test]
    fn a_reset_into_maskrom_names_the_upload_command() {
        assert!(
            ResetMode::Maskrom.outcome().contains("Upload a loader"),
            "core names the action: {}",
            ResetMode::Maskrom.outcome()
        );
        assert_eq!(reset_next_step(ResetMode::Maskrom), Some(RUN_DB));
        for mode in [
            ResetMode::Reset,
            ResetMode::MassStorage,
            ResetMode::PowerOff,
        ] {
            assert_eq!(reset_next_step(mode), None, "{}", mode.name());
        }
    }

    /// A firmware plan as one of the scripted RK3576 plans would carry it: a
    /// partition image, both GPT copies, and the ID block, with the loader's
    /// capability reply set as the test needs.
    fn a_firmware_plan(what: FirmwareWrite, capability: LoaderCapability) -> FirmwarePlan {
        use pyrographer_core::codec::idb::IdbImage;
        use pyrographer_core::verbs::{Run, RunSource};

        let run = |what: &str, lba: u64, sectors: u64, source: RunSource| Run {
            what: what.to_string(),
            lba,
            bytes: sectors * 512,
            sectors,
            source,
            touches: Touches::Partitions(Vec::new()),
        };
        FirmwarePlan {
            agent: AgentId::unattached(),
            what,
            runs: vec![
                run(
                    "partition 'boot' from Image/boot.img",
                    0xa000,
                    2048,
                    RunSource::Package {
                        offset: 4096,
                        fingerprint: Default::default(),
                    },
                ),
                run("the primary GPT", 0, 34, RunSource::Held(vec![0; 34 * 512])),
                run(
                    "the ID block, 3 images laid out by its RKNS header",
                    64,
                    704,
                    RunSource::Held(vec![0; 704 * 512]),
                ),
            ],
            partitions: vec![Partition {
                name: "boot".to_string(),
                first_lba: 0xa000,
                sectors: 0x20000,
                bootable: false,
            }],
            skipped: vec![pyrographer_core::firmware::Skipped {
                name: "package-file".to_string(),
                path: "package-file".to_string(),
                why: "the entry is the packing tool's own list of files",
            }],
            boot_stage: None,
            boot_fixup: None,
            recovery: None,
            id_block_header: "FlashHead".to_string(),
            id_block_images: vec![IdbImage {
                stage: "FlashBoost".to_string(),
                sector: 8,
                sectors: 8,
                load_address: Some(0x3ffc_0000),
            }],
            loader_chip: Some(*b"6753"),
            capability,
            flash: FlashInfo {
                size_bytes: 122_142_720 * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: vec![0x36, 0x37, 0x35, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            soc: Some(Soc::parse("rk3576").expect("pinned")),
            read_back: ReadBack::PerWindow,
        }
    }

    /// A package plan shows everything a person checks before the board's boot
    /// chain, table and partitions are replaced: the package, every run and where
    /// it lands, the ID block's images, the resulting table, what is left out,
    /// what the loader file claims, what the loader said it can do, and the gate.
    #[test]
    fn the_firmware_plan_shows_every_run_and_what_gates_it() {
        let new_idb = pyrographer_core::codec::rockusb::parse_capability(&[0, 1, 0, 0, 0, 0, 0, 0])
            .expect("eight bytes");
        let plan = a_firmware_plan(
            FirmwareWrite::Package {
                model: "RK3576".to_string(),
                manufacturer: "rockchip".to_string(),
                version: 0x0102_0003,
            },
            LoaderCapability::Answered(new_idb),
        );
        let rendered = render_firmware_plan(&a_chosen_board(), Some("update.img"), &plan);

        for wanted in [
            "firmware package update.img to 2207:350e",
            "RK3576 by rockchip, version 1.2.3",
            "partition 'boot' from Image/boot.img",
            "LBA 40960 through 43007 (2048 sectors)",
            "LBA 64 through 767 (704 sectors)",
            "FlashBoost at sector 8, 8 sectors, loads at 0x3ffc0000",
            "laid out by the FlashHead header, every hash checked",
            "package-file: the entry is the packing tool's own list of files",
            "36 37 35 33 \"6753\" (rk3576)",
            "NEW_IDB set",
            "rk3576: the loader's answer matches",
            "The package's partition table replaces the device's",
            "Nothing here can be undone",
        ] {
            assert!(
                rendered.contains(wanted),
                "missing {wanted:?} in:\n{rendered}"
            );
        }
    }

    /// A package plan says what each run destroys on the device as it is now, the
    /// bootloader its primary GPT replaces, and the JH7110 fix-up it keeps.
    #[test]
    fn the_firmware_plan_names_what_it_replaces_and_keeps() {
        use pyrographer_core::codec::contents::{Contents, Format};
        use pyrographer_core::verbs::BootStage;

        let mut plan = a_firmware_plan(
            FirmwareWrite::Package {
                model: "RK3576".to_string(),
                manufacturer: "rockchip".to_string(),
                version: 0x0102_0003,
            },
            LoaderCapability::NoLoader,
        );
        plan.runs[0].touches = Touches::Partitions(vec![Overlap {
            name: "1".to_string(),
            first_lba: 0x9000,
            covered: 2048,
            total: 0x10000,
            holds: Some(Contents::Format(Format::Ext(4))),
        }]);
        plan.boot_stage = Some(BootStage {
            sector: 1,
            holds: Format::AmlogicBoot,
        });
        plan.boot_fixup = Some(pyrographer_core::codec::splhdr::DiskFixup {
            backup_offset: 0x200000,
        });
        let rendered = render_firmware_plan(&a_chosen_board(), Some("update.img"), &plan);
        for wanted in [
            "over 2048 of the 65536 sectors of partition '1', as the device is now, which holds",
            "replaces     Sector 1 holds",
            "keeps        This write keeps the JH7110 boot ROM's eMMC fix-up",
        ] {
            assert!(
                rendered.contains(wanted),
                "missing {wanted:?} in:\n{rendered}"
            );
        }
    }

    /// An ID block plan says the table is left alone, and a loader that did not
    /// answer the capability query is shown as the refusal it becomes.
    #[test]
    fn an_id_block_plan_shows_the_table_is_left_and_the_capability_refusal() {
        let plan = a_firmware_plan(
            FirmwareWrite::IdBlock,
            LoaderCapability::NotAnswered("the command failed".to_string()),
        );
        let rendered = render_firmware_plan(&a_chosen_board(), None, &plan);
        assert!(
            rendered.contains("write an ID block to 2207:350e"),
            "{rendered}"
        );
        assert!(rendered.contains("left as it is"), "{rendered}");
        assert!(
            rendered.contains("no answer (the command failed): the write will be refused"),
            "{rendered}"
        );
    }

    /// `flash` refuses a container by its first bytes, before a device is chosen,
    /// and names the command that writes what was picked. An ordinary image, and
    /// one too short to begin a container, pass.
    #[test]
    fn flash_refuses_a_container_before_choosing_a_device() {
        let dir = std::env::temp_dir();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.join(format!("pyrographer-cli-{name}-{}", std::process::id()));
            std::fs::write(&path, bytes).expect("a scratch file");
            path.display().to_string()
        };

        let package = write("package", b"RKFW and the rest");
        let error = refuse_packed_image(&package).expect_err("a package");
        assert!(error.to_string().contains("flash-firmware"), "{error}");

        let loader = write("loader", b"LDR and the rest");
        let error = refuse_packed_image(&loader).expect_err("a loader container");
        assert!(error.to_string().contains("write-idb"), "{error}");

        let xz = write("xz", &[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04]);
        let error = refuse_packed_image(&xz).expect_err("a compressed image");
        assert!(error.to_string().contains("`xz -dk`"), "{error}");
        assert!(
            !error.to_string().contains("pyrographer"),
            "no pyrographer command writes a compressed image: {error}"
        );

        let image = write("image", b"ANDROID! boot image");
        refuse_packed_image(&image).expect("an ordinary image");
        let tiny = write("tiny", b"RK");
        refuse_packed_image(&tiny).expect("two bytes begin nothing");

        for path in [package, loader, xz, image, tiny] {
            let _ = std::fs::remove_file(path);
        }
    }
}
