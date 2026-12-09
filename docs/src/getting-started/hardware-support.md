# Hardware support

This page lists what has run against real hardware, and on which board. Everything else is
built and tested against a scripted device, which replays the bytes a real device sends. The
reference pages carry the same evidence tags beside each command they describe.

The board results here come from two Rockchip boards and a switch. The H96 Max M9 is an RK3576
TV box, and the NanoPi R6S is an RK3588S router board. The Hasivo S600WP-5XGT-1S+ is a 10G switch
built on a Realtek RTL9300. [Rockchip RK3576](../boards/rk3576.md),
[Rockchip RK3588](../boards/rk3588.md) and [Realtek RTL9300](../boards/rtl9300.md) hold what is
measured on each.

## Evidence tags

A claim with no tag is measured on a named board, or pinned by a test that needs no hardware. A
weaker claim carries one of these tags:

| Tag | Meaning |
|---|---|
| `[DOC]` | Published by the vendor, or in a specification |
| `[COMMUNITY]` | From community tools or reports, with no vendor source |
| `[UNVERIFIED]` | Built and tested here, and not yet checked against hardware |
| `[WEAK]` | A value chosen by reasoning, such as a timeout, with no measurement behind it |
| `[CONTESTED]` | The sources disagree |

## Rockchip

| Command | RK3576, H96 Max M9 | RK3588S, NanoPi R6S |
|---|---|---|
| `list` | Measured. The mode probe tells the BootROM from a loader. | Measured. The mode probe finds the loader. |
| `info` | Measured. It agrees with rkdeveloptool field for field. | Measured |
| `chipver` | Measured. The reply is pinned as `rk3576`. | Measured. The reply is pinned as `rk3588`. |
| `capability`, `storage` | `[UNVERIFIED]` | Measured |
| `partitions` | Measured. It reads the board's 16-partition GPT. | Measured |
| `dump` | Measured. A 4 MiB dump is byte-identical to rkdeveloptool's. | Measured. Three ranges are byte-identical to a raw read. |
| `db --loader` | Measured, with rkbin's SPL loader and with a mainline U-Boot container. | Measured, with FriendlyELEC's `MiniLoaderAll.bin` |
| `db --code471 --code472` | `[UNVERIFIED]` | `[UNVERIFIED]` |
| `reset` | Measured in the default mode. The other three modes are `[COMMUNITY]`. | Measured in the default mode |
| `flash`, `verify` | `[UNVERIFIED]`. No write to this board has run. | Measured. A 168 MiB OpenWrt image is written and read back, then verified through a fresh open. A 7.26 GiB Debian image is written and read back, and boots. |
| `clone` | `[UNVERIFIED]` | `[UNVERIFIED]` |
| `repair-table`, `repair-param`, `author-gpt`, `author-param` | `[UNVERIFIED]` | `[UNVERIFIED]` |
| `write-idb`, `flash-firmware` | `[UNVERIFIED]`. The ID block layout is measured from rkbin's loader. | `[UNVERIFIED]` |
| `firmware-info` | `[UNVERIFIED]`. No package from a vendor build has been read. | `[UNVERIFIED]` |

A `flash` plan that names a SoC repeats this table's `flash`, `verify` answer for it. A person
writing an RK3576 therefore reads that no write to one has run, before agreeing to it.

The wrong-loader gate is armed for `rk3576` and `rk3588`, so a write to any other Rockchip SoC is
refused. The RK3588S write followed
[Flashing a disk image from maskrom](../guides/maskrom-flash.md). Erasing is refused. The erase opcode is published by Rockchip `[DOC]`, but no board has
confirmed what the command does to a range.

Through rkbin's SPL loader, the H96 Max M9 answers every read past its first 32 MiB with constant
fill. A ROCK 4D's SD card does the same through that loader, and its writes there land
`[COMMUNITY]`. On an RK3576, a write plan therefore refuses a range that reaches sector 65536.
[The 32 MiB read wall](../boards/rk3576.md#the-32-mib-read-wall) says how to read and write the
rest. The NanoPi R6S reads to the last sector of its eMMC.

`storage --switch` has not run on a board. Its command is `[COMMUNITY]`, from rockchiprs and
rkdeveloptool.

## Android

No phone has answered yet. Every Android command is `[UNVERIFIED]`, and pinned against a scripted
device. The bench phones are a Nexus 5 and a OnePlus 5T.

| Command | On hardware |
|---|---|
| `list`, for a phone | `[UNVERIFIED]` |
| `fastboot info`, `fastboot getvar` | `[UNVERIFIED]` |
| `fastboot reboot` | `[UNVERIFIED]` |
| `fastboot boot` | `[UNVERIFIED]` |
| `fastboot flash` | `[UNVERIFIED]`. Not read back on any device, because fastboot cannot read a partition. |
| `fastboot unlock` | `[UNVERIFIED]` |
| `fastboot set-active`, `fastboot cmd` | `[UNVERIFIED]` |
| `sideload` | `[UNVERIFIED]` |

## Mainline U-Boot on a Rockchip board

These results come from
[RAM-booting mainline U-Boot from maskrom](../guides/maskrom-uboot.md), with U-Boot v2026.04:

| Step | On hardware |
|---|---|
| RAM-booting U-Boot with `db` | Measured |
| Reading the whole eMMC through U-Boot's mass-storage gadget | Measured with `dd`. A pyrographer `dump` through the gadget is `[UNVERIFIED]`. |
| `info` and `partitions` through U-Boot's rockusb gadget | Fails. The gadget does not answer the flash-information command. |
| Writing the eMMC through either gadget | `[UNVERIFIED]` |
| Booting from USB | `[UNVERIFIED]` |

The U-Boot commands in these steps ran from a terminal program. On a Rockchip board, `console`,
`uboot` and `term`, which drive the same prompt, are `[UNVERIFIED]`. All three run against
mainline U-Boot in QEMU, and `uboot` and `term` have run on the switch below.

## A U-Boot prompt on a Realtek switch

These results come from a Hasivo S600WP-5XGT-1S+, whose Realtek U-Boot 2011.12 answers at
38400 baud:

| Command | On hardware |
|---|---|
| `term` | Measured. It carries the keys that stop the countdown, and keeps a wire log. |
| `uboot --capture` | Measured. Two 64 KiB ranges of the flash the SoC maps are read, and every chunk matches the board's own `crc32`. |
| `uboot --capture --resume` | `[UNVERIFIED]` |
| `uboot --capture-baud` | `[UNVERIFIED]` |
| Stopping the countdown with `uboot --interrupt` | `[UNVERIFIED]`. The keys, Ctrl-C then `z` then `h`, are measured, typed by hand. |
| `console` | `[UNVERIFIED]` |

The board's countdown prints no banner. `uboot` sends its keys to the first second the countdown
prints, as [Realtek RTL9300](../boards/rtl9300.md) describes.

## Ingenic XBurst

The Ingenic backend targets the camera SoCs: the XBurst1 T31, and the XBurst2 T40 and T41. The
Wyze Cam v3, for example, is built on a T31.

`usbboot` and `chipver` on a boot ROM are `[UNVERIFIED]`, and so are `dump`, `verify` and
`partitions` on a DFU device. Writing is built, and refused until an Ingenic SoC is pinned against
real hardware.

## StarFive JH7110

`recover` and `uartboot` are `[UNVERIFIED]`, because no JH7110 board has run them. How the
recovery agent reads its menu, and what it prints, are read from the agent's own code. The
BootROM's handshake timing is unsettled. So is whether U-Boot's mass-storage gadget enumerates
through a Mars CM carrier's USB port.

## MediaTek MT7986

`uartboot --rom mt7986` is `[UNVERIFIED]`, because no MT7986 board has run it. The BootROM's
protocol comes from community tools, and the checksum it returns over BL2 agrees with a public
BPI-R3 log. BL2's UART download is read from MediaTek's own TF-A source. Whether a BL2 built for
a RAM boot runs OpenWrt's published FIP for a flash medium is unsettled.

## TFTP

`tftp push`, `tftp serve` and `tftp receive` are `[UNVERIFIED]` against hardware, because no
board's network port has run them. All three run against mainline U-Boot in QEMU on every run of
the bench, in each direction. Each transfer there is checked with U-Boot's own `crc32`. On
Windows, the socket behavior TFTP rests on is unmeasured.

## Block devices

Block devices run on Linux. The bench under `bench/` in the repository runs the Block backend
against a loop device, and settles these:

- The exclusive open, and its refusal of a device the kernel holds
- A GPT written by another tool, read back through the partition codecs
- `dump`, and the range checks on a live device
- A write with its window-by-window read-back
- A `verify` through a fresh open, which finds the written bytes

A loop device keeps its data in a file in the host's page cache. So durability on a physical
medium is `[UNVERIFIED]`, and so are USB media and 4 KiB native sectors.

## The window and the web flasher

Every result on this page was produced through the command-line tool. The window runs the same
verbs on the same core. Its own flows are `[UNVERIFIED]` against hardware. The web flasher
compiles, and is `[UNVERIFIED]` in a browser.

## Host operating systems

Every result on this page was measured on a Linux host. The USB and serial crates pyrographer
builds on also support Windows and macOS. pyrographer on either is `[UNVERIFIED]`.
