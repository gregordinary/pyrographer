# Block devices

pyrographer drives block devices on Linux. A block device is an SD card in a reader, or a board
that has come up as USB mass storage. The host operating system also owns these devices: it
mounts their filesystems and caches their sectors.

Every verb that reads or writes flash works on a block device, including the
[partition-table commands](partition-tables.md). A write goes through the same plan,
confirmation and mandatory read-back as a write to a board. The commands that address a loader
or a boot ROM refuse a block device by name.

`list` prints boards, and `list --blocks` also prints the machine's disks:

```sh
pyrographer list --blocks
```

```text
No boards found.

Block devices:
  /dev/nvme0n1     1.82 TiB  nvme      [refused: running system]
  /dev/sdb        29.72 GiB  usb
  /dev/sdc        14.86 GiB  usb       [read-only: no write]

A block device is acted on only when it is named: --device <node>.
`[refused: running system]` cannot be opened at all, and has no override.
`[read-only: no write]` and `[no write]` still dump, verify and list partitions.
```

The third column is the bus. A device on an SD/MMC host controller is named by its card's own
type, which the kernel reports without privilege. An eMMC reads `emmc` and an SD card reads `sd`.
A card that reports neither reads `mmc`. On a board running Linux from an SD card, the board's
own eMMC is therefore the `emmc` row.

pyrographer chooses a single connected board by default, but never a disk. On a machine with
one disk, that disk is the one the system runs from. Name the disk with `--device`:

```sh
pyrographer dump --device /dev/sdb 0 2048 head.img
```

```text
Reading 1.00 MiB...
Read 1.00 MiB in 0.1s.
Wrote head.img
SHA-256:      <the image's SHA-256>
```

On a board in a bootstrap mode, pyrographer is the only program addressing the device, and a
read-back is a round trip to the flash. A block device is shared with the operating system. So
pyrographer opens it exclusively, bypasses the page cache, and refuses every disk the running
system rests on. The next three sections cover each of these.

## Exclusive open

pyrographer asks the kernel for exclusive use of the device. If anything else holds the device,
the kernel refuses the open. That covers a mounted filesystem, an active swap, and a volume
stacked on the device. The kernel's check is broader than any check pyrographer can make
itself, and its refusal names the remedy:

```sh
pyrographer flash --device /dev/sdb 0 debian.img
```

```text
error: invalid request: `sdb` is in use: the kernel refused an exclusive open. Something holds
it, such as a mounted filesystem, a volume stacked on it, or swap. Unmount or deactivate it first
(mounted at /media/you/BOOT)
```

## Cache bypass

Reads bypass the page cache, so the read-back returns what the device holds and not a page the
host has cached. A read served from the cache matches the image whether or not the write reached
the device.

## The running system

**pyrographer refuses every disk the running system rests on, outright and with no override.**
The refusal covers reads as well as writes. A write to one of these disks can pass its read-back
and still bring the machine down later, with no error reported. So pyrographer makes this
refusal before anything is opened.

The refusal is transitive. `/` is often a volume in an encrypted container on a partition.
pyrographer follows that stack to the physical disk and refuses it, not only the device `/` is
mounted from.

```sh
pyrographer flash --device /dev/nvme0n1 0 debian.img
```

```text
error: invalid request: `nvme0n1` holds the running system, so pyrographer will not open it, to
read or to write. A write would corrupt this machine without reporting an error at the time. There
is no override
```

Removable media is not part of the running system. The exclusive open refuses a card mounted at
`/media/you/BOOT`, and names a remedy. The running-system refusal has neither a remedy nor an
override.

An eMMC's boot partitions are refused with it. Linux lists an eMMC's boot partitions and its
replay-protected block as disks of their own, such as `mmcblk0boot0` beside `mmcblk0`. On a
machine that runs from that eMMC, the first boot partition holds the bootloader the machine
starts from. `list --blocks` names each one by its card, as `[boot0 of mmcblk0]`. The kernel keeps
eMMC boot partitions read-only, and pyrographer does not lift that protection.

## Write-protected cards

pyrographer opens a card with its lock switch on for reading. The read verbs work on it, and a
write is refused with the reason:

```sh
pyrographer dump --device /dev/sdc 0 2048 head.img
```

```text
Reading 1.00 MiB...
Read 1.00 MiB in 0.1s.
Wrote head.img
SHA-256:      <the image's SHA-256>
```

A `flash` to that card prints its plan, as it does for any target, then this in place of the
question:

```text
error: invalid request: `sdc` is marked read-only by the kernel, so it cannot be written
```

## A UF2 bootloader's drive

A microcontroller in its UF2 bootloader appears as a small USB drive, such as `RPI-RP2` for an
RP2040. The bootloader builds that drive's FAT volume itself. It unpacks a UF2 file copied to the
drive and writes each block to its flash. Any other sector written there reaches no flash, so a raw
write cannot be read back.

A write open reads the drive's root directory, at sector 0 or in the first MBR partition that
holds a FAT12 or FAT16 volume. A drive whose root directory lists `INFO_UF2.TXT` is refused as a
write target. The read verbs still work on it:

```text
error: invalid request: `sdc` is the drive a UF2 bootloader presents: its root directory lists INFO_UF2.TXT. The bootloader builds that drive's FAT volume itself and unpacks only UF2 files written to it, so a raw write reaches no flash and cannot be read back. Copy a UF2 file to the mounted drive instead
```

## The block-device plan

A block device runs no loader, so the [wrong-loader gate](flash.md#the-wrong-loader-gate) has
nothing to compare. pyrographer refuses `--soc` on a block device, rather than ignoring it:

```sh
pyrographer flash --device /dev/sdb --soc rk3576 0 boot.img
```

```text
error: --soc rk3576 gates a write on the answer a loader gives, and `/dev/sdb` is a block
device with no loader on it to ask. This write is guarded instead by the kernel's exclusive
open, and no disk the running system rests on can be opened. Drop --soc.
```

In place of the loader's answer, the plan's `held` row states what guards the write:

```sh
pyrographer flash --device /dev/sdb 2048 boot.img
```

```text

This will overwrite 4.00 MiB of /dev/sdb.

  image        boot.img
               4.00 MiB
  LBA range    2048 through 10239 (8192 sectors)
  byte range   1048576 through 5242879
  touches      nothing that can be named: this device has no partition table
  device       29.72 GiB (62333952 sectors of 512 bytes)
  held         exclusively by this command. The kernel granted `sdb` with nothing else
               holding it. No disk the running system rests on can be opened.

Each window is read back and compared before the next one is written. A mismatch stops the
write at that window.
Nothing here can be undone.
Proceed? [y/N]
```

## Privilege

`list --blocks` needs no privilege. It reads everything it shows from `/sys` and `/proc`,
including the running-system refusal.

Every other command opens the device first, and that includes building a plan, even under
`--dry-run`. Opening the device needs root, or membership of the `disk` group. Without
privilege, the open fails with this error:

```text
error: I/O error: `sdb` cannot be opened without root or membership of the `disk` group.
Listing it needs no privilege, but planning or writing opens it
```

## Durability

On a device the operating system also owns, a write that passes its read-back can still be
overwritten. If a filesystem on the device is mounted elsewhere, the kernel can later write its
cached copy back over the new bytes. That behavior is measured on Windows. On Linux, the
exclusive open prevents it, which is why the exclusive open has no override either.
