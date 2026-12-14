# Bootstrapping a board

A board running its on-chip boot code serves no flash commands. The commands on this page upload
code that does serve them, over the vendor's own download protocol. `db` uploads to a Rockchip
BootROM, and `usbboot` to an Ingenic boot ROM. Neither command writes flash. A StarFive or
MediaTek board's BootROM is reached over its serial line instead, and `uartboot` boots it into
U-Boot there, as [Serial lines](serial.md#booting-a-starfive-board-into-u-boot) describes.

## Bringing a maskrom board to loader mode

`db` brings a Rockchip board from maskrom mode, where the BootROM runs, to loader mode. It takes
a Rockchip loader container for the SoC, and uploads it over the maskrom download-boot protocol.
rkbin ships one as `*_loader.bin`, and board vendors ship one as `MiniLoaderAll.bin`.

`list` shows the board in maskrom mode:

```sh
pyrographer list
```

```text
2207:350e  maskrom       bus 003 address 12  (bcdUSB 0200)
```

`db` uploads the loader, and the board comes back in loader mode:

```sh
pyrographer db --soc rk3576 --loader rk3576_spl_loader_v1.12.108.bin
```

```text
This loader's chip field holds 36 37 35 33 "6753" (rk3576). Its signature flag is 00: the container says it is unsigned.
Uploading 420.01 KiB...
  100.0%  420.01 KiB of 420.01 KiB  455.10 KiB/s
Uploaded 420.01 KiB in 0.9s.
Loader uploaded. A Rockchip loader appeared at 003:13.
```

`db` parses the file before it opens any device, and refuses a file that is not an RKBOOT
loader. A container ends in a checksum over all of it. `db` refuses one whose checksum fails,
because the BootROM would run whatever a damaged stage holds. `db` also refuses a board that is
not in maskrom mode. A Rockchip firmware package
(`update.img`) carries a loader, and `--loader` takes the package itself, as
[A board in maskrom](firmware.md#a-board-in-maskrom) shows.

The container names the SoC it was built for, and `db` prints that claim first. With `--soc`,
`db` checks the claim, and refuses a file built for another SoC before it uploads a byte.
Without `--soc`, `db` prints the claim and checks nothing.

The container's signature flag follows the claim. Rockchip's own tool reads an `S` there as
signed and anything else as unsigned. A BootROM with secure boot enabled refuses a loader its key
did not sign `[UNVERIFIED]`. On such a board, compare a refused upload with this line. It is
information, and nothing checks it.

This check is weaker than the [wrong-loader gate](flash.md#the-wrong-loader-gate) on a write.
Whoever built the file wrote the claim, so the check catches a wrong file chosen by mistake, and
not a false claim. It is the only check available, because a maskrom board does not answer `chipver`.

When an upload appears to go wrong, four behaviors matter:

- **A corrupt upload fails silently.** Measured on an RK3576, the BootROM acknowledges every
  transfer of a bad section. It checks the section's trailing CRC after the last chunk, and
  discards a bad section without reporting an error. The failure surfaces one stage later, as an
  upload that stalls. A BootROM left with a partial upload also refuses a fresh one. Power-cycle
  the board and put it back into maskrom before you retry.
- **The board comes back at a new address.** After the final stage, the loader tears down the
  maskrom USB device and re-enumerates. An RK3576 takes somewhat over three seconds, and an
  RK3588S takes under one. `db` watches for the board for ten seconds. If the board has not
  reappeared by then, `db` tells you to run `list`, and reports no error.
- **A U-Boot can come back as a disk.** A U-Boot that starts USB mass storage by itself presents
  the board's flash as a disk, not a loader. When no loader returns, `db` lists the disks again
  and names any that appeared during the upload, with the node the block verbs take.
- **A loader can stop answering.** Seen once on an RK3588S, the loader enumerated and then
  answered nothing until the board was power-cycled. Every command then reports maskrom.
  Power-cycle the board into maskrom and upload again.

The board that comes back can still carry an even `bcdUSB` flag, because the RK3576 SPL loader
and the RK3588 usbplug loader never set it. The verbs resolve that by asking, as
[Listing devices](index.md#listing-devices) describes.

Such a board is listed as a loader because it presents a serial string, and `db` refuses it. No
BootROM has been seen to present one. If `info` says that nothing answers on a board listed that
way, power it off and on in maskrom mode, and run `db` with `--maskrom`. `db` does not ask the
board itself. An RK3588 BootROM that is sent a command takes no upload until its next power cycle
`[COMMUNITY]`.

### Raw stages

Mainline U-Boot's `CONFIG_ROCKCHIP_MASKROM_IMAGE` has binman emit the download-boot stages as
two bare files:

- `u-boot-rockchip-usb471.bin`, the DRAM init
- `u-boot-rockchip-usb472.bin`, the SPL and the full FIT after it

`db` sends those in place of a container:

```sh
pyrographer db --code471 u-boot-rockchip-usb471.bin --code472 u-boot-rockchip-usb472.bin
```

The result is a mainline U-Boot running entirely from RAM. Because nothing is written to flash,
the board's storage can be untouched, broken or not yet trusted. From that prompt, U-Boot's
gadgets hand the flash to the host, and its distro boot can test-boot a system before it is
installed.

You can give one stage or both, and `db` always sends stage 471 first. The chunking, the pad rule
and the trailing CRC are the same as for a container. A container's sections are these same
payloads, each under a name. Bare stages carry no container, so they name no SoC. `db` reports
that nothing checks which board they are for.

On an RK3576, a 3 MiB 472 stage packed in a `boot_merger` container and sent with `--loader`
RAM-boots to a U-Boot prompt. The raw form sends the same payloads, and is `[UNVERIFIED]`
against hardware. [RAM-booting U-Boot from maskrom](../../guides/maskrom-uboot.md) gives the
whole procedure. It includes the load-address check that catches a 472 stage the BootROM will
not run.

A board booted this way answers on its serial console, and does not return to the USB bus by
itself. At its U-Boot prompt, [`uboot`](serial.md#driving-a-u-boot-prompt) tells it to start a
gadget. The board then appears in `list` as a loader, or its flash appears in `list --blocks`
as a disk.

## Bringing an Ingenic board to DFU

`usbboot` brings an Ingenic XBurst board from its boot ROM to DFU mode. The Ingenic backend
targets the camera SoCs: the XBurst1 T31, and the XBurst2 T40 and T41. These SoCs are found in IP
cameras such as the Wyze Cam v3, which is built on a T31. The whole upload sequence is
`[UNVERIFIED]` against hardware.

`usbboot` uploads two stages: a DRAM-init SPL, then a DFU-capable U-Boot.

```sh
pyrographer usbboot --stage1 spl.bin --stage1-addr 0x80001000 \
    --stage2 u-boot.bin --stage2-addr 0x80100000
```

Supply the stages and their load addresses for your board. `usbboot` has no default addresses. It
also takes stage 1 alone, which brings up DRAM and stops there, for a loader under test. Thingino's own tool loads stage 1 at `0x80001000` and U-Boot at `0x80100000` on every
XBurst part. `[COMMUNITY]`

A stage 1 built to boot from flash starts with a 2 KiB boot header, and its code starts after
the header. `usbboot` starts such a file `0x800` bytes past where it loads, and starts any other
file where it loads. `--stage1-entry` names the start address instead. A stage 1 with a boot
header that is told to start where it loads is refused before the board is touched. The board
would run the header as code.

`--dram-settle-ms` sets how long `usbboot` waits after stage 1 for DRAM to come up. The default is
2000 ms. Thingino's own tool waits 1000 ms. `[COMMUNITY]`

Before it uploads anything, `usbboot` asks the boot ROM which chip it is, and prints the answer.
The board then re-enumerates as a DFU device, and `usbboot` watches the board's USB port for it
for 30 seconds. If a boot ROM comes up on that port instead, `usbboot` stops. The board reset, or
another board is on the port now.

The boot ROM runs a stage 1 once per power-up. Power the board off and on again before another
try. `[COMMUNITY]`

### Asking an Ingenic boot ROM which chip it is

`chipver` on a board in its Ingenic boot ROM reads the boot ROM's answer and uploads nothing. The
board still takes a bootstrap afterward. It prints these lines:

- *CPU info*: the 8 bytes the boot ROM answers `VR_GET_CPU_INFO` with, as bytes and as text. A
  T31, a T32 and a T41 all answer `T31V`. `[COMMUNITY]`
- *SoC ID*: the SoC ID register, which names the family.
- *grade* and *secure boot*: the part's grade and its secure-boot flags, read from its eFuses.
- *gate bytes*: the CPU info, the SoC ID and the two grade words. A `soc` entry is pinned from
  this line.

The family, grade and secure-boot names are the community's reading of the bytes. `[COMMUNITY]`
Whether the boot ROM answers the reads of its SoC ID register and eFuses is `[CONTESTED]`. An
early note in the community's tool says the boot ROM hangs on them, and a later part of the same
tool reads them. A boot ROM that hangs needs a power cycle, and nothing is written.

### Writing a board that starts in its boot ROM

A DFU device can tell the host nothing about the chip, so the write gate compares what the boot
ROM said before the bootstrap. `flash` takes the `usbboot` options for a board in its Ingenic
boot ROM. It bootstraps the board, finds the DFU device that comes up on the same USB port, and
writes through it. The boot ROM's answer is carried to the gate.

```sh
pyrographer flash --dry-run --stage1 spl.bin --stage1-addr 0x80001000 \
    --stage2 u-boot.bin --stage2-addr 0x80100000 --partition flash image.bin
```

A dry run bootstraps the board too, which puts a loader in its RAM and writes nothing to its
flash. A platform that reports no USB port path cannot carry the answer, and refuses the write.

A DFU board addresses named regions, its DFU alt-settings, rather than a device-wide LBA.
`partitions` lists those regions, and `dump`, `verify` and `flash` aim at one with `--partition`.
Thingino's loaders expose one region, `flash`, which is the whole boot flash. `[COMMUNITY]`

The same loaders also expose `erase` and `reboot`, which are commands to the loader. pyrographer
does not list them, read them, or write them. Every verb refuses a raw LBA. `clone` and the
partition-table commands refuse a DFU board outright, because each addresses a device-wide LBA. All three reads are `[UNVERIFIED]` on a DFU board. A
DFU write is built, and refuses at the [wrong-loader gate](flash.md#the-wrong-loader-gate)
because no Ingenic SoC is pinned.
