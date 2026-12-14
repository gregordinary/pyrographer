# Design overview

pyrographer keeps vendor-specific code small, so its operations generalize across boards. Each
section on this page names one part of the library and what it owns.

## Transport

`Transport` moves bytes between the host and a device over USB. It is async, so the code that
consumes it runs unchanged over the native implementation (nusb) and the browser's (WebUSB).

`Serial` is the seam for a serial line. A line has no endpoints and no control transfers, so it is
a seam of its own. serial2 implements it natively, and Web Serial in a browser.

`Datagram` is the network seam, for TFTP. It binds sockets as well as using them, because a TFTP
server answers each request from a socket of its own. Natively it is std's `UdpSocket`, and a
scripted network stands in for a board in the tests. A browser has no UDP, so the web build has
no implementation.

## Image seam

The image seam is the other end of a long verb: the source of a write's bytes, and the
destination of a dump's. It is async for the same reason `Transport` is. A file picked in a
browser is a `Blob`, which yields its bytes through a promise and offers no blocking read.

A verb therefore consumes two async seams and implements neither. Bytes come off a device and
go out to a file, a buffer or a `Blob`, one window at a time. The image is never held in memory.

## Bootstrap

Bootstrap brings a newly detected device from its on-chip boot code to a state where its flash
is reachable. It is the one per-vendor part, and it is small.

## FlashAgent

`FlashAgent` is the uniform block interface every backend provides: read, write, erase and
info. The verbs consume `FlashAgent` rather than `Transport`, because two backends have none:

- A **raw block device the host operating system owns** is a file, and its agent reads and writes
  that file directly.
- A **vendor flash behind a bootloader's prompt** is on a serial line. Its agent types the
  loader's own commands, and can have the board fetch each block over the network.

## Read-back

Each backend decides the point at which a write is proved to have landed, and the write plan
names it. The rockusb backend reads back each window before it sends the next. A DFU board holds
every block until the session ends, so its region is streamed, committed and then read back
whole. The vendor-flash agent has the board read each block back into its RAM and compare it there.
Its line is too slow to carry the bytes twice. In each case the read-back is mandatory, and
its memory use stays bounded.

A device that cannot be read back at all gives that as its answer, and the write is refused.

## Partitions

The partition layer maps a sector number to a name, and a name to a range the device itself
supplied. It reads three formats, the UEFI GPT, Rockchip's own parameter block and the MBR, and
one uniform type covers all three. An MBR names no partition, so its partitions are named by
number.

It also writes the GPT and the parameter block, through the same gated, read-back write path
every other write uses. It repairs a damaged copy from an intact one, and authors a fresh table
from a layout you supply. It reads an MBR and writes none.

The GPT and the parameter block each keep more than one copy, and the reader uses the
redundancy. A table that fails its own checks is reported as damaged, not as absent. A
half-written table therefore stays visible to whoever writes to the board next.

A write can be aimed at a partition by name. That is the only form that knows where the
partition ends. It is therefore the only one that can refuse an image too large to fit.
Whichever way a write is aimed, its plan names the partitions it will land in, how much of each,
and what each holds now. A write that begins outside every partition is read there too, and the
plan names a bootloader it finds. That plan is shown before the write is confirmed.

## Verbs

The verbs are written once against `FlashAgent` and cannot tell the backends apart, so `dump`,
`flash`, `clone` and `verify` work on every backend.

## Serial drivers

These drivers consume the `Serial` seam directly, and have no `FlashAgent`:

- **StarFive's UART recovery**, a write-only XMODEM sender.
- **The RAM boots** of a StarFive JH7110 and a MediaTek MT7986, which load U-Boot through the
  BootROM and write nothing.
- **The serial console**, which watches a boot log, or drives U-Boot at its prompt.
- **The terminal**, which hands the line to a person.

None of them addresses sectors or carries a partition table, so none offers the uniform verbs.
Each has a verb of its own, rather than the uniform set with every verb disabled.

The console connects the USB and serial halves. A bootstrap loads U-Boot into DRAM: the Rockchip
maskrom bootstrap over USB, or a RAM boot over the serial line. The console then instructs that
U-Boot, at its own prompt, to answer on the bus.

## Android drivers

Two drivers consume the `Transport` seam directly, and have no `FlashAgent` either. Fastboot
writes named partitions and reads none back, so the one write loop would refuse every fastboot
write. ADB reaches no flash at all, and carries recovery's sideload.

`fastboot::Fastboot` sends commands and reads their replies, and plans each act that changes the
phone: a flash, an unlock. Each plan has a refusal function the front-ends ask and the act
enforces, and each act takes a confirmed plan, as a write does. A flash plan says it is not read
back. `adb::Adb` connects, and opens one stream at a time with the protocol's flow control. During a
sideload it answers recovery's block requests from an image read at any offset.

An Android device is found by the interface it presents rather than by its vendor ID, because
each phone maker uses its own. Discovery asks the interface first, on every vendor ID.

## TFTP

`tftp` carries a file in the three directions boards use TFTP. It pushes to a board's server,
serves a board that pulls, and receives what a board uploads. It consumes the `Datagram` seam,
and `codec::tftp` decides what each end sends next. A server's listener only receives, and every
answer goes out from a socket bound for that transfer.

TFTP has no flash agent behind it. Through a U-Boot prompt, `tftp::push_through_uboot` closes a
push with U-Boot's `crc32`. With no console, nothing can check what the board received. A
push or a serve then plans first, takes a confirmed plan, and says it is not read back.

## Codecs

Every byte layout is a pure, sans-I/O codec, unit-tested without hardware. This covers both the
layouts that cross the wire and those stored on the flash.

## Capabilities

Each backend advertises its capabilities, so the tool refuses or grays out the verbs a board
cannot perform, and states why. The reason is written once, in the layer that decides it, and
every front-end quotes it.
