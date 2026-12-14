# Reading and writing flash

These four commands copy or compare an image between a file and a device's flash, or between
two devices:

- `dump` reads a range of flash into a file.
- `flash` writes an image to a range of flash, then reads it back to check the result.
- `verify` compares flash with a file, and changes neither.
- `clone` copies the whole of one board's flash onto another board.

A write permanently replaces the existing data on its target. Before each write, pyrographer
prints a plan of the changes and proceeds only on explicit confirmation. Each command streams a
window at a time, so no image has to fit in memory.

## Dumping flash

`dump` reads a range of sectors into a file:

```sh
pyrographer dump 0 2048 blank.img
```

```text
Reading 1.00 MiB...
  100.0%  1.00 MiB of 1.00 MiB  4.21 MiB/s
Read 1.00 MiB in 0.2s.
Wrote blank.img
SHA-256:      30e14955ebf1352266dc2ff8067e68104607e750abb9d3b36582b8af909fcb58
```

The arguments are the starting LBA, the number of sectors, and the output file.
`--partition <name>` replaces the first two. The SHA-256 is of the bytes written to the file, in
the form `sha256sum` prints, so the image can be checked later without the board.

`dump` refuses an output file that already exists. To overwrite it, pass `--force`. The read goes
to `<file>.partial` beside the output file, and becomes the output file only once the whole range
has been read. A dump that fails or is stopped leaves the output file as it was, even with
`--force`, and keeps what it read:

```text
Warning: the dump did not finish. What was read is in blank.img.partial, and blank.img was left as it was.
```

From a failing medium, the sectors that came back can be the only copy there is, so the partial
file is kept rather than deleted. `dump` refuses to start over an existing `.partial` file
without `--force`.

### Constant-fill warnings

If a large region reads back as one repeated byte, with a success status, `dump` prints a
warning and still writes the image:

```text
Warning: 84.00 MiB from sector 65536 (32.00 MiB in) read back as constant 0xcc.
         Constant fill reported as a successful read can be a silent read failure rather than data. If this region holds data, read it again another way, such as through mass storage or the board's console, before you trust the image.
```

Some loaders answer a read past a certain point with a buffer they never filled. Every sector
holds the same byte, and the read reports success. A dump across such a region looks complete
and is not. The fill is stable, so reading again does not reveal it.

The warning does not stop the dump. The same fill can be valid data on another board, so you
decide whether the region is trustworthy.

A run of `0x00` or `0xff` is how erased or unallocated flash normally reads, so `dump` reports
it as a note rather than a warning:

```text
Note: 12.00 GiB read back as constant 0x00 or 0xff, across 2 regions, consistent with erased or unallocated flash.
```

Both messages go to standard error. A silent read failure that returns `0x00` or `0xff` looks the
same as blank flash, so it produces the note and not the warning.

### Reading a dump twice

A read can come back wrong in a different way each time, with every read reporting success. A
marginal cable or hub can do this, and so can a worn NAND block whose error correction succeeds on
some reads and not others. The bytes are not one repeated value, so the fill check does not see
them. To find such errors, read the same range again with [`verify`](#verifying-flash-against-an-image)
against the dump:

```sh
pyrographer dump 0 2048 backup.img
pyrographer verify 0 backup.img
```

`verify` compares the second read with the first, byte for byte. When they agree, the range read
the same twice. When they differ, one of the two reads was wrong, and the error names the first
byte where they part. Find the cause before you rely on the dump, then dump the range again.

Two reads that agree can still both be wrong in the same way. A loader's constant fill is the
same on every read, so the fill warning still applies.

## Writing an image to flash

`flash` writes an image to the device, permanently replacing the data in the range it covers. It
first prints a plan of the write, and writes only once you confirm it:

```sh
pyrographer flash --soc rk3576 16384 u-boot.img
```

```text

This will overwrite 4.01 MiB of flash on 2207:350e.

  image        u-boot.img
               4.01 MiB, padded with 1.52 KiB to 4.01 MiB
  LBA range    16384 through 24589 (8206 sectors)
  byte range   8388608 through 12590079
  touches      uboot            the whole of it (8192 sectors)
                                now holds a FIT image holding 3 images
               trust            14 of its 8192 sectors
                                now holds data in no format pyrographer recognizes
  flash        58.24 GiB (122142720 sectors of 512 bytes)
  medium       eMMC, the medium the loader is addressing
  loader says  36 37 35 33 00 00 00 00 00 00 00 00 00 00 00 00  "6753............"
  named SoC    rk3576: the loader's answer matches

No image write to an RK3576 has run through pyrographer on a board yet. The write path is tested against a scripted loader.
Each window is read back and compared before the next one is written. A mismatch stops the write at that window.
Nothing here can be undone.
Proceed? [y/N]
```

pyrographer builds the plan by querying the device, through the same code path as the write. The
`medium` line is the loader's own answer to which storage medium it is addressing. A loader
addresses one medium at a time, and on a board with an eMMC and a SPI NOR both populated, the
loader chooses which. Every sector in the plan is on the medium this line names.

The RK3588 usbplug loader answers the question. Whether the RK3576 SPL loader answers is
`[UNVERIFIED]`. A loader that refuses it gets the line `not reported`, and the plan goes ahead.

The sentence under the SoC lines says whether an image write to the named SoC has run on a board.
It comes from the record [Hardware support](../../getting-started/hardware-support.md) keeps. A SoC
no write has run on is not refused for it.

`--dry-run` prints the plan and stops there. It gives the gate's answer too. A write the gate
would refuse ends its dry run with the refusal and a failing exit status:

```text
Dry run: nothing was written. This write would be refused.
error: <the refusal>
```

`--yes` skips the question. If no terminal is attached and `--yes` is absent, `flash` refuses.
When the plan goes to a file, the terminal shows it as well, above the question.

### A copy of what the write replaces

`--backup <file>` copies the sectors the write will overwrite to a file, after you confirm and
before the first byte is written. The copy covers the plan's whole LBA range, the padded last
sector included. It is read through the same open device the write uses.

```sh
pyrographer flash --soc rk3576 --backup uboot-before.img 16384 u-boot.img
```

The plan gains a line before its last one:

```text
The 8206 sectors it overwrites are copied to uboot-before.img before the write starts.
Nothing here can be undone.
```

After the write, `flash` prints the command that puts the copy back:

```text
Backed up what the write overwrites to uboot-before.img
SHA-256:      <the copy's SHA-256>
Wrote u-boot.img and read every window of it back.
To put back what was there: pyrographer flash --device 003:12 --soc rk3576 16384 uboot-before.img
```

The copy lands as a dump does: under `uboot-before.img.partial`, renamed once whole, with its
SHA-256 printed. A copy that fails stops the command before anything is written, and the error
says so. A name that is already taken is refused before a device is opened, because a backup
never overwrites a file.

A copy that reads back as one repeated byte also stops the command. A loader that cannot serve a
read can answer with such a fill, and the write would then destroy what the copy does not hold.
Erased flash reads as `0x00` or `0xff`, and does not stop it.

The copy costs a read of the whole range. On a NOR flash that is quick. On an eMMC it takes
about as long as the write.

### Files that are unpacked first

`flash` refuses a file that a tool unpacks before it is written, because none of these boots when
written raw:

- A compressed image, such as an `.img.xz` or `.img.gz` download. Decompress it, and write the
  file that produces.
- An Android sparse image. Expand it to a raw image with `simg2img`.
- A zip or tar archive. Extract the image from it.
- A Rockchip firmware package or loader container.
  [Firmware files written raw](firmware.md#firmware-files-written-raw) shows the commands that
  write each.
- An Amlogic upgrade package. Extract its partition images, and write each where it belongs.
- A UF2 file. Copy it to the drive the board's UF2 bootloader presents.
- An NXP Secure Binary 2 file (`.sb2`). Send it to the device's boot ROM, with NXP's `blhost`
  for example.

The refusal reads the file's first bytes, before a device is chosen:

```sh
pyrographer flash --soc rk3588 0 openwrt.img.gz
```

```text
error: invalid request: the image is a gzip stream, which is decompressed before it is written. Written raw, the flash holds the compressed bytes, and nothing boots from them. Decompress it first, with `gzip -dk` for example, and write the file that produces.
```

A filesystem image and a whole-disk image are written as they are, whatever they hold.

### A bootloader aimed at the wrong sector

A BootROM reads its bootloader from a fixed sector of an SD card or an eMMC, ahead of every
partition. An image that begins with such a bootloader boots only when the write starts there.
`flash` reads the image's first bytes, and the plan warns when the write starts somewhere else:

```sh
pyrographer flash --device /dev/sdb 0 idbloader.img --dry-run
```

```text
Warning: The image begins with a Rockchip ID block (RKNS). A Rockchip BootROM reads an ID block from sector 64 of an eMMC or an SD card. This write starts at sector 0.
```

The plan knows these bootloaders, each from U-Boot's own board documentation `[DOC]`:

| The image begins with | Its BootROM reads it from |
| --- | --- |
| A Rockchip ID block | Sector 64 |
| An Allwinner boot0 | Sector 16. SoCs from the H3 on also read sector 256. |
| An Amlogic boot image | Sector 1 |

The sectors are 512 bytes each, on an SD card or in an eMMC's user area. Other media differ. An
Allwinner BootROM reads sector 0 of an eMMC boot partition and of SPI flash. U-Boot's Rockchip
image for SPI flash is written from offset 0. The plan therefore says nothing when a Rockchip
loader answers that it is addressing a medium other than an eMMC or an SD card.

The warning refuses nothing. A whole-disk image carries its bootloader inside it, at the right
sector, and begins with a partition table, so it draws no warning.

### The touches line

Read the `touches` line before you confirm. It names the partitions the range lands in, which
you can check against what you intended. The LBA range is arithmetic, and is correct whether or
not it is what you meant. In the plan above, the write covers the whole of `uboot` and 14
sectors of `trust`. If you meant to write `boot`, answer `n`.

The line under each partition says what it holds now, which is what the write destroys. The plan
reads the first 68 KiB of each partition the range lands in, and names the format whose magic
number it finds there. It recognizes the common filesystems, boot images, bootloaders, compressed
streams and archives. It names a U-Boot legacy image and says whether its header's checksum holds,
and names an ESP-IDF application's chip, project and version. A recognized format is still a
reading of a few bytes, so check it against what you expect the partition to hold.

A U-Boot environment has no magic number, so the plan names it by the size its CRC holds at
within the 68 KiB read. A longer environment, such as the BPI-R3's 512 KiB, is named as text that
reads as one, with its CRC unchecked.

Most raw images carry no magic number, so `holds data in no format pyrographer recognizes` is a
common answer and not a sign of damage. A partition whose first 68 KiB repeat one byte names the
byte:

```text
               misc             the whole of it (8192 sectors)
                                now reads as 0x00 throughout its first 68 KiB
```

Erased flash reads as `0xff`, and unwritten eMMC usually reads as `0x00`. Any other repeated byte
can be a loader's answer to a read it cannot serve, as
[Constant-fill warnings](#constant-fill-warnings) describes.

The image in this plan is 14 sectors too long for `uboot`. The device accepts the write, because
the sectors after `uboot` are valid sectors. pyrographer refuses the same write aimed by name,
as [Addressing a partition by name](partition-tables.md#addressing-a-partition-by-name) shows.

A write that begins outside every partition reads the sectors it begins at, the same way. If
they hold a format pyrographer recognizes, the `touches` line leads with it. That is usually the
bootloader the write replaces, such as the boot0 an Allwinner card keeps at sector 16:

```text
  touches      sectors 16-1023 lie outside every partition, and hold an Allwinner boot0 (eGON.BT0, checksum intact)
```

The sentence names the stretch from the write's first sector to the next partition. A write from
sector 0 begins on the card's MBR. So the plan also looks for a bootloader at each sector the
write reaches in its first 68 KiB. It names the first one it finds, and the sector it begins at. Where the
write runs on into a partition, the partition follows on the next line. Where the sectors hold
data in no format pyrographer recognizes, the plan names the stretch alone.

Every other stretch of the write outside the partitions has a line too. A write that runs out of
its partition into unpartitioned space then says where it goes.

If the primary GPT is damaged and the partitions were read from its backup, a warning follows
them, as [Damaged tables](partition-tables.md#damaged-tables) describes. The backup can be older
than the table the primary held, so a name can stand for a range it no longer has.

Where one partition holds a Rockchip board's whole boot chain, the plan reads further. The
partition has to begin with a Rockchip ID block, and the write has to cover sector 16384. The
plan then reads the FIT image U-Boot keeps there, and lists its images. It also says whether the write reaches the
`nvdata` image edk2-rk3576 keeps saved UEFI settings in, as
[edk2-rk3576 firmware](../../boards/rk3576.md#edk2-rk3576-firmware) describes.

On a board with no partition table, the plan says so:

```text
  touches      nothing that can be named: this device has no partition table
```

On a board whose table is damaged, the plan says so. It still plans the write, because writing
a fresh table is how a damaged one is repaired:

```text
  touches      unknown: the GPT on this device is damaged,
               so the plan cannot name what these sectors hold:
               the header's CRC is 0x2ab4f019, and the header says 0x00000000
```

### Read-back

`flash` writes each window, reads it back from the flash, and compares it with what was sent,
before the next window goes out. The read-back is mandatory, and no flag turns it off. Both eMMC
and NAND can report success before a block is committed, so only a read-back confirms a write.

Progress counts a window once it is written and verified, so the reported rate is roughly half
the raw bus throughput.

A difference stops the write and names the byte:

```sh
pyrographer flash --soc rk3576 64 boot.img --yes
```

```text
error: flash differs from the image at byte 777: read 0xff, expected 0x5a
```

pyrographer neither retries nor rolls back. A retry that succeeds can make a failing eMMC look
healthy. The windows already written stay written, and the data they replaced is gone, unless
[`--backup`](#a-copy-of-what-the-write-replaces) copied it first. You decide whether the difference
is a bad block, the wrong image, or a failing board.

A read-back that comes back as one repeated byte is reported differently. Here every byte from
the sector of the first difference to the end of the window is the same, and is not `0x00` or
`0xff`. A loader that cannot serve a read answers this way, so the error does not say the flash
differs:

```text
error: reading the flash back from byte 33554432 returned 1048576 bytes of constant 0xcc, where
the image holds other bytes. A device that cannot serve a read can answer this way with a
success status, so whether the flash holds the image there is unknown. Nothing has confirmed it
```

The write stops there as it does for any difference. The windows before it were read back and
matched.

### Read-back on a DFU board

The per-window read-back applies to a rockusb board and to a block device. On a DFU board,
`flash` writes and commits the whole range, then reads it back and checks it. A DFU board, such
as an Ingenic board brought up by `usbboot`, holds every block of a download until the session
ends. It serves no read until then. The [wrong-loader gate](#the-wrong-loader-gate) refuses a
write to an Ingenic DFU board, because no Ingenic SoC is pinned.

The check is still mandatory, and still holds for an image larger than memory. A difference is
found only once the whole range is written, not after one window of it. The plan's closing lines
state which read-back applies:

```text
This device can be read back only after the write is committed. The whole range is written,
then read back and compared. The comparison cannot be skipped, and a mismatch is found with the
whole range already written.
```

The image streams once and is never held in memory, so the error names the window that differs
rather than the byte. It also states that the range was written:

```text
error: the flash differs from what was written, in the 1048576-byte window at byte 0. This
backend can be read back only after a write is committed, so the difference was found after the
region was written. The region does not hold the image and must be written again
```

`flash` refuses a board that cannot be read back at all. A DFU device that detaches as it commits
is one, because the device that returns is not the one the write went through.

### The wrong-loader gate

Every write to a board is checked against the loader's answer to which SoC it runs on, shown on
the plan's `loader says` line. Name the board's SoC with `--soc`. pyrographer compares the
answer with the reply pinned for that SoC, and refuses the write on any difference. A loader is
built for one SoC, but runs on whatever board it was uploaded to. The wrong loader writes to the
wrong offsets, and returns a plausible status for every command.

The comparison is exact. The reply must be as long as the one a real board of that SoC gave. It
must also start with the bytes pinned from that board, byte for byte. Nothing is decoded or
guessed.

`rk3576` and `rk3588` are pinned. The `rk3576` entry pins all 16 bytes of the reply.
The `rk3588` entry pins the first 4, because the 12 after them change from one boot to the
next, as [Rockchip RK3588](../../boards/rk3588.md#identity) records.

The gate refuses in three cases, each before anything is written. The first is a write with no
SoC named:

```sh
pyrographer flash 64 boot.img
```

```text
[... the plan, with:  named SoC    none: the write will be refused until a SoC is named (--soc) ...]

error: invalid request: rockusb write: name the board's SoC. The write proceeds only when the
loader's chip-version reply matches it
```

The second is a SoC with no pinned reply. pyrographer refuses it before opening a device, and the
error lists the pinned names.

The third is a loader that answers as a different SoC from the one you named:

```text
error: the loader does not match rk3576, the SoC this write was planned for. Loaders for
rk3576 answer 36 37 35 33 ... ("6753..."), and this loader answered 38 38 35 33 ...
("8853..."). A loader for the wrong SoC writes to the wrong offsets, so nothing was written
```

The first and third refusals come after the plan and before the question. The plan still prints
in full, and its `named SoC` line carries the gate's verdict. pyrographer does not ask you to
confirm a write it will refuse.

### Refusals after the loader matches

Once the loader matches, the plan meets two more refusals, at the same point. The first is a
range that reaches the sector where the loader's reads stop being served. Every RK3576 loader
measured answers reads at and past sector 65536 with fill, so nothing written there can be read
back:

```sh
pyrographer flash --soc rk3576 0 openwrt.img
```

```text
error: this write runs to sector 344063, and every rockusb loader measured on an rk3576 answers
a read at or past sector 65536 with constant fill and a success status. A write there lands, and
its read-back cannot confirm it, so the plan is refused before anything is written. U-Boot's USB
mass-storage gadget reads the whole medium, and a write through it is read back in full

hint: keep the write below sector 65536, or write the medium through U-Boot instead. A U-Boot
that RAM-boots over maskrom can start its USB mass-storage gadget, and the host then writes the
medium as a disk, reading back every window.
Upload a U-Boot that RAM-boots with `pyrographer db`, start its mass-storage gadget with
`pyrographer uboot --gadget ums`, and aim `--device` at the disk that appears. The maskrom
U-Boot guide in the book walks through it.
```

The limit is keyed on the loader's reply, and only RK3576 loaders carry one, as
[The 32 MiB read wall](../../boards/rk3576.md#the-32-mib-read-wall) records. The table writes
and `flash-firmware` refuse a run that reaches it the same way, naming the run.

The second is a plan made against one storage medium, after the loader has been switched to
another, as [Switching the storage medium](loader.md#switching-the-storage-medium) describes.
Its sector numbers named places on the earlier medium, so the write is refused. Plan it again to
aim it at the medium the loader addresses now.

## Verifying flash against an image

`verify` reads flash and compares it with a file, a window at a time:

```sh
pyrographer verify 0 boot.img
```

```text
Verifying 1.00 MiB...
  100.0%  1.00 MiB of 1.00 MiB  4.05 MiB/s
Verified 1.00 MiB in 0.2s.
Flash matches boot.img.
```

The arguments are the starting LBA and the file, or `--partition <name>` and the file. The
file's length sets how far the comparison runs, so there is no sector count. A difference names
the byte:

```sh
pyrographer verify 0 other.img
```

```text
error: flash differs from the image at byte 1234: read 0xaa, expected 0xff
```

A read that comes back as one repeated byte, other than `0x00` or `0xff`, is named as fill. It is
not reported as a difference, as in a write's [read-back](#read-back).

An image that ends partway through a sector is compared only over the bytes it has. The device
still reads that last sector in full.

`verify` checks for constant fill as `dump` does, and prints the same warning. A passing verify
over a filled region does not confirm the data. If the image was dumped across the same silent
read failure, both copies hold the same fill and agree.

## Cloning one board onto another

`clone` copies the whole of one board's flash onto another, and overwrites everything on the
destination. It works as `dump` and `flash` in one pass, a window at a time, with no
intermediate file. A 64 GiB part clones in a megabyte of memory.

```sh
pyrographer clone --soc rk3588 --from 003:12 --to 003:14
```

```text

This will overwrite the whole of 2207:350b on bus 003 address 14.

  source       2207:350b on bus 003 address 12
               --from 003:12
               28.91 GiB (60620800 sectors of 512 bytes)
               eMMC, the medium the loader is addressing
  destination  2207:350b on bus 003 address 14
               --to 003:14
               28.91 GiB (60620800 sectors of 512 bytes)
               eMMC, the medium the loader is addressing
  LBA range    0 through 60620799 (60620800 sectors)
  touches      sectors 0-16383 lie outside every partition, and hold a Rockchip ID block (RKNS) from sector 64
               sectors 60620767-60620799 lie outside every partition
               uboot            the whole of it (8192 sectors)
                                now holds a FIT image holding 3 images
               trust            the whole of it (8192 sectors)
                                now holds data in no format pyrographer recognizes
               misc             the whole of it (8192 sectors)
                                now reads as 0x00 throughout its first 68 KiB
               boot             the whole of it (229376 sectors)
                                now holds a FIT image holding 2 images
               rootfs           the whole of it (60350431 sectors)
                                now holds an ext4 filesystem
  loader says  38 38 35 33 ff ff ff ff ff ff ff ff ff ff ff ff  "8853............"
  named SoC    rk3588: the loader's answer matches

The source is only read. Each window is read back and compared before the next one is written. A mismatch stops the write at that window.
Nothing here can be undone.
Type the destination (003:14) to confirm, or anything else to stop:
```

The `touches` list names every partition on the destination in full, and what each holds now,
because a clone overwrites all of it. The line under each board's size is the storage medium its
loader says it is addressing. A clone copies whichever medium that is.

Name both boards with `--from` and `--to`. `clone` infers neither, even with exactly two boards
connected, because that choice decides which board is overwritten. `--dry-run` and `--yes` work
as they do for `flash`.

### Typed confirmation

To confirm a clone, type the destination's coordinate, `003:14` in the plan above. Any other answer
stops the clone. The plan prints both boards in the form `--from` and `--to` take, so the
coordinate to type is on the screen. The window asks for the same confirmation.

A `flash` names one device, so a `y` against a plan naming it is enough. A clone names two, and
the mistake to guard against is a swapped source and destination. Reading the plan does not
reveal a swap, because both halves of it are accurate. A `y` confirms whatever plan is on the
screen, and a typed coordinate confirms one device. If you believe the other board is the
destination, you type its coordinate instead, and the clone stops.

### What a clone reads and writes

The source is only read, so a clone does not write to the board being copied. The destination is
read back and compared window by window, as a `flash` target is. `clone` refuses a source larger
than the destination rather than truncating it, because a truncated clone is not a bootable
board.

`clone` checks the source for constant fill as `dump` does. With `dump`, a fill affects only the
image file, which you can discard. A clone writes the fill onto the destination before the
warning appears. The warning therefore prints at the end of the clone, as a finding about the
board just written:

```text
Cloned, and read every window of it back.
Warning: 84.00 MiB from sector 1048576 (512.00 MiB in) read back as constant 0xcc.
         Constant fill reported as a successful read can be a silent read failure rather than data. If this region holds data, read it again another way, such as through mass storage or the board's console, before you trust the image.
```

Like `flash`, `clone` is gated on the [loader match](#the-wrong-loader-gate). `--soc` names the
destination's SoC, because the destination is the board that is written.

The plan also asks the source which SoC its loader runs on. A source that answers as an RK3576
loader is refused when the clone would read past sector 65536. Its reads there return fill, and
the clone would write the fill onto the destination and read it back as a match.
