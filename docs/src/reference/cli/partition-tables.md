# Partition tables

pyrographer reads three partition-table formats: GPT, Rockchip's `parameter` block and the MBR.
It repairs a damaged copy of a GPT or a parameter block from an intact one, and writes a fresh
one from a layout. It reads an MBR, and neither repairs nor writes one. A table also lets you aim
`dump`, `flash` and `verify` at a partition by its name.

## Reading the partition table

`partitions` prints the board's partition table:

```sh
pyrographer partitions
```

```text
Device:       2207:350e (loader)

Partition table: GPT (5 partitions)

  NAME                    FIRST LBA      SECTORS  SIZE
  uboot                       16384         8192  4.00 MiB
  trust                       24576         8192  4.00 MiB
  misc                        32768         8192  4.00 MiB
  boot                        40960       229376  112.00 MiB
  rootfs                     270336    121872384  58.11 GiB

A partition can be named instead of an LBA:  --partition <name>
The table records where each partition ends, so on a write, only a name
can refuse an image too big to fit in it.
```

A board carries one of three table formats. Modern Rockchip boards use a standard GPT. Older
ones use Rockchip's own parameter block, whose `CMDLINE` line lists the partitions. Allwinner and
Amlogic SD cards use an MBR, and so does OpenWrt's image for a Rockchip board. pyrographer
detects the format by probing for each in turn:

1. `EFI PART` at sector 1
2. A `PARM` block, at each sector where one is kept
3. An MBR in sector 0
4. A backup GPT in the last sector, as [Damaged tables](#damaged-tables) describes

### MBR partitions

An MBR names no partition, so pyrographer names each by the number Linux gives it. The four
entries of sector 0 are `1` to `4`, by slot, and an empty slot leaves a gap. Logical partitions
in an extended partition follow from `5`, in the order their chain reaches them. The extended
partition holds only that chain, so it is not listed and its number names nothing:

```text
Partition table: MBR (3 partitions)

  NAME                    FIRST LBA      SECTORS  SIZE
  1                            2048        63488  31.00 MiB
  3                          465536       100000  48.83 MiB
  5                           67584       100000  48.83 MiB
```

Aim a write at an MBR partition by its number, such as `--partition 1`.

### Bootable partitions

Each format can mark a partition bootable:

- A GPT entry's legacy BIOS bootable attribute, bit 2
- An MBR entry's `0x80` status
- A parameter block's `:bootable` flag behind a name

U-Boot's
distro boot and its standard boot scan only the bootable partitions, or partition 1 alone where
none is marked `[DOC]`. A table that marks a partition gains a `BOOTABLE` column:

```text
Partition table: MBR (3 partitions)

  NAME                    FIRST LBA      SECTORS  SIZE        BOOTABLE
  1                            2048        63488  31.00 MiB   yes
  3                          465536       100000  48.83 MiB
  5                           67584       100000  48.83 MiB
```

Sector 0 ends in the bytes `55 AA` on more disks than carry an MBR. pyrographer reads no table
from three of them:

- A GPT disk's protective MBR, whose entry has type `0xEE`. The GPT is read first, so only a
  disk whose GPT signature is gone shows one. Its table is then read from the backup GPT.
- The boot sector of a FAT, exFAT or NTFS volume that fills a card with no table.
- A sector whose entries hold bytes no entry carries, such as boot code.

An MBR whose partitions overlap, or run past the end of the device, is damaged, and `partitions`
fails as it does for a damaged GPT.

A board with no partition table is in a valid state. `partitions` says so, and succeeds:

```text
Device:       2207:350e (loader)

This device has no partition table.
```

### Damaged tables

A GPT keeps two copies: the primary near the front of the device, and the backup in its last
sector. If the primary is damaged and the backup is intact, `partitions` prints a warning, then
lists the backup's partitions:

```text
Device:       2207:350b (loader)

Warning: The primary GPT is damaged (the header's CRC is 0x2ab4f019, and the header says 0x00000000). The device's partitions are read from the backup GPT in the device's last sector, which can be older than what was on the disk.

Partition table: GPT (5 partitions)

  NAME                    FIRST LBA      SECTORS  SIZE
  uboot                       16384         8192  4.00 MiB
  ...
```

The plan of a write on such a board carries the same warning wherever it names one of those
partitions. A tool can have rewritten only the primary, and the backup's partitions are then the
old ones.

pyrographer looks for the backup in the device's last sector. An image written to a larger card
leaves its backup short of the card's end. If the last sector holds no intact backup, the
primary's header can still say where one is. pyrographer looks there, provided the header itself
is undamaged.

A disk whose first sectors were overwritten can lose the primary's signature too. pyrographer
then reads the backup only if the disk holds nothing newer. Each of these answers first:

- A parameter block or an MBR partition table, intact or damaged. The backup is not read.
- A filesystem or a container that begins at sector 0, such as ext4, btrfs, LVM or Linux software
  RAID. The disk reads as having no table.

A backup GPT outlives its table when a disk is given another format, so the old one is not used
there. pyrographer recognizes a format by its magic number. A format it does not know cannot
answer first, so check the warning's partitions against what you expect on the disk.

With no signature at sector 1 and no intact backup in the last sector, the disk has no partition
table.

If the primary's signature is there and neither copy is intact, `partitions` fails with an error
rather than printing an empty list. The error tells you the table is damaged, for example
half-written, before you write to the board again:

```text
error: the GPT partition table on this device is damaged: the primary GPT is damaged
(the header's CRC is 0x2ab4f019, and the header says 0x00000000), and the backup GPT header
expected in the last sector (LBA 60620799) is absent
```

An RK3576 loader does not read a disk's last sector on anything larger than 32 MiB, as
[The 32 MiB read wall](../../boards/rk3576.md#the-32-mib-read-wall) describes. A backup there is
reported as unknown rather than absent, and a repair or a fresh GPT is refused. Write the table
through U-Boot's mass-storage gadget instead.

Commands that take a raw LBA still work on such a board. With no intact copy to repair from,
[author a fresh table](#authoring-a-partition-table).

## Repairing a damaged partition table

`repair-table` rewrites a damaged GPT copy from the intact one, in either direction:

- A damaged primary is rebuilt from the backup, the case `partitions` warns about. A primary
  whose signature is gone is rebuilt in the same way.
- A stale, damaged or missing backup is rebuilt from the primary.
- A primary that names the wrong sector for the backup has its header sector rewritten to name the
  last one.
- A sector 0 that has lost its protective MBR has it restored, as
  [The protective MBR in sector 0](#the-protective-mbr-in-sector-0) describes.

Either way, the device ends with two intact copies. A repair is a write like `flash`. It
overwrites the damaged copy, and cannot be undone. The loader must match the SoC you name with
`--soc`, and `repair-table` reads back every window. `--dry-run` and `--yes` work as they do for
`flash`.

This repair rebuilds a damaged primary from the backup:

```sh
pyrographer repair-table --soc rk3588
```

```text

This will repair the GPT table on 2207:350b,
from the backup GPT in the device's last sector.

  rewriting    the primary GPT (sector 1 onward)
               LBA 1 through 33 (33 sectors of 512 bytes)
  restores     uboot            8192 sectors
               trust            8192 sectors
               misc             8192 sectors
               boot             229376 sectors
               rootfs           60350431 sectors
  warning      The primary GPT is damaged (the header's CRC is 0x2ab4f019, and the header says 0x00000000). The device's partitions are read from the backup GPT in the device's last sector, which can be older than what was on the disk.
  flash        28.91 GiB (60620800 sectors of 512 bytes)
  medium       eMMC, the medium the loader is addressing
  loader says  38 38 35 33 ff ff ff ff ff ff ff ff ff ff ff ff  "8853............"
  named SoC    rk3588: the loader's answer matches

The intact copy is not touched. Each window is read back and compared before the next one is written. A mismatch stops the write at that window.
Nothing here can be undone.
Proceed? [y/N] y
Repairing 16.50 KiB...
  100.0%  16.50 KiB of 16.50 KiB  1.63 MiB/s
Repaired 16.50 KiB in 0.1s.
Rewrote the primary GPT (sector 1 onward) and read every window of it back.
```

The other direction rewrites the backup in the last sectors of the disk. It is the safer of the
two, because the partition entries the board boots from are never written. A stale backup passes its
checksums but describes an older layout, such as one a tool left behind after rewriting only the
primary. `repair-table` treats a stale backup as damaged, because the primary is authoritative.

An image written to a larger card needs both the second repair and the third. The card's last
sector holds no backup, and the primary still names the image's own last sector. `repair-table`
writes the backup at the end of the card, then the primary's header sector:

```text
  rewriting    the backup GPT in the device's last sector
               LBA 16351 through 16383 (33 sectors of 512 bytes)
               the primary GPT's header at sector 1, to name the backup in the last sector
               LBA 1 through 1 (1 sectors of 512 bytes)
```

The rewritten copy is byte-faithful. `repair-table` copies the intact copy's partition entries
exactly, so every partition keeps its type GUID and unique GUID. The plan says what is left as it
was. That is the whole intact copy, or its entries where the primary's header sector is rewritten.

If both copies are intact and agree, or the device has no GPT, there is nothing to repair. An
MBR disk has no GPT. `repair-table` says so and writes nothing:

```sh
pyrographer repair-table --soc rk3588
```

```text
error: invalid request: both copies of this device's GPT are intact and agree, so there is
nothing to repair
```

The refusal on a device with no GPT says what was found instead, such as an MBR, or a backup
whose own checks fail. Where the last sector could not be read, it says that whether a backup
exists is unknown.

### The protective MBR in sector 0

A GPT disk carries a protective MBR in sector 0. Firmware and disk tools that look there first
find no table without it, even with both GPT copies intact. `repair-table` restores a lost one
after the GPT copies, and also when it is the only thing missing. It changes bytes 446 to 511
of the sector and no others, so boot code and the disk signature stay:

```text
  rewriting    the primary GPT (sector 1 onward)
               LBA 1 through 33 (33 sectors of 512 bytes)
               the protective MBR in sector 0, changing bytes 446-511 and no others
               LBA 0 through 0 (1 sectors of 512 bytes)
```

`repair-table` restores it only where nothing is there to lose. It leaves a sector 0 that holds
any of these:

- A protective MBR, or a hybrid MBR
- An MBR partition table, intact or damaged
- A Rockchip parameter block, a bootloader, or another format pyrographer recognizes
- Data it does not recognize in bytes 446 to 509, where the partition entries go

A damaged GPT copy is still repaired beside such a sector. Where the disk is left without a
protective MBR, the plan says so on a `warning` line, and gives the reason:

```text
  warning      Sector 0 has no protective MBR, and this repair leaves it as it is, because it holds an MBR partition table. Firmware and disk tools that look for a protective MBR first will not find the GPT.
```

### A bootloader where the primary GPT goes

Before it rebuilds a primary, `repair-table` reads the sectors the primary would overwrite. If
one of them begins with a bootloader, it refuses. An Allwinner boot0 sits at sector 16, inside a
GPT's entry array. Written over a disk that had a GPT, it damages the primary and leaves the
backup intact. The repair would then put the old table back over the boot0:

```text
error: invalid request: sector 16 holds an Allwinner boot0 (eGON.BT0, checksum intact).
Repairing the primary GPT rewrites sectors 1-33 from the backup, so the repair would destroy it.
The likely cause is a bootloader written over a disk that had a GPT. It overwrote part of the
primary's entry array, and the backup in the last sector still describes the old table. Dump the
disk before you change its table
```

The check names the bootloaders pyrographer recognizes: a Rockchip ID block, an Allwinner boot0
and an Amlogic boot image. `author-gpt` makes the same check over the sectors its new primary
covers, from sector 0, and refuses in the same way. A board reads its bootloader from that sector,
and a GPT's entry array cannot share it. To replace the bootloader with a GPT, overwrite it with
a plain `flash` first.

### Repairing a parameter block

`repair-param` does the same for Rockchip's parameter block. Raw NAND keeps several copies of
it, so `repair-param` rewrites a damaged copy from an intact one. An eMMC keeps a single copy,
with no other copy to rebuild it from. On an eMMC, [author a fresh
table](#authoring-a-partition-table) instead.

## Authoring a partition table

`author-gpt` and `author-param` write a fresh table from a layout you supply. Authoring is the
fix for a board with no intact copy anywhere. Each is a write like `flash`. It is gated on the
loader match, reads back every window, and cannot be undone.

Both read the same native layout, one partition per line:

```text
name first_lba sectors [type] [uuid=<GUID>] [bootable]
```

Numbers are hex or decimal. A `-` in place of `sectors` grows the partition to the end of the
device. For `author-gpt` it stops at the last sector before the backup GPT. `#` starts a
comment.

Both commands also read a Rockchip partition list from a file given with `--mtdparts`. The file
can hold a whole parameter file, its `CMDLINE:` line, an `mtdparts=` token or the bare
`rk29xxnand:` list. A parameter file's `uuid:<name>=<GUID>` lines pin GUIDs, as they do in a
firmware package.

A parameter file's `TYPE: GPT` line says its offsets are true LBAs. A parameter without it counts
its offsets from the medium's base, sector `0x2000` on an eMMC. Read for the other table, every
partition would land 4 MiB from where the file means. So `author-gpt` refuses a parameter file
without `TYPE: GPT`, and `author-param` refuses one with it. A bare list or an `mtdparts=` token
states neither. `author-gpt` reads its offsets as true LBAs, and `author-param` counts them from
the medium's base.

`bootable` marks the partition bootable, as `:bootable` does in an `mtdparts=` line. On a
Rockchip layout, partition 1 is `uboot` or `security`. Mark the root filesystem, or U-Boot looks
for a boot script in the wrong place. `author-gpt` sets the GPT's bootable attribute on a marked
partition, `author-param` writes the flag back behind its name, and the plan lists the mark. An
`mtdparts=` line whose names carry a flag other than `grow` and `bootable` is refused by name,
because the authored table would drop it.

A layout file, `board.layout`:

```text
# name    first_lba  sectors  type
uboot     0x4000     0x2000   linux
trust     0x6000     0x2000   linux
boot      0x8000     0x38000  linux
rootfs    0x40000    -        linux
```

```sh
pyrographer author-gpt --soc rk3588 --layout board.layout
```

`author-gpt` writes the backup GPT in the device's last sectors first, then a protective MBR
and the primary. A write cut short between the two leaves the primary the board boots from as
it was, as the UEFI specification intends `[DOC]`. A partition's type comes from its type token:

- `linux` or `data`, for Linux data
- `esp` or `efi`, for an EFI system partition
- `swap`, for Linux swap
- `jh7110-spl`, for the partition a StarFive JH7110 boot ROM loads its SPL from in SD mode
- A raw type GUID, for any other type

A partition with no type token is Linux data.

The plan names each copy and where it goes. Where one lands on a partition of the table the device
has now, the plan says so. A card partitioned by an MBR to its last sector loses the end of that
partition to the backup GPT:

```text
  writing      the backup GPT in the device's last sectors
               LBA 8159 through 8191 (33 sectors of 512 bytes)
               over 33 of the 6144 sectors of partition '1', as the device is now
```

`author-gpt` synthesizes the disk GUID and each partition's unique GUID from the layout.
Authoring the same layout twice therefore yields the same table, and a re-author verifies
against an earlier dump. To pin a specific value, add a `disk-guid <GUID>` line or a `uuid=`
attribute.

`author-param` writes a Rockchip parameter block, and requires `--medium emmc` or
`--medium nand`. The medium decides where the copies go and what a layout's offsets count from.
On eMMC, the block has one copy at sector `0x2000`. On raw NAND, it has several, from sector 0.
Two choices are refused:

- A medium the loader contradicts. `storage` prints the medium the loader is addressing.
- A layout with a partition over a sector the medium keeps a copy in. The next write to that
  partition would destroy the copy.

A GPT's offsets are absolute, so `author-gpt` takes no medium.

`author-param` also takes `--from-block <file>`, the whole text of an existing parameter block.
It frames that text verbatim, so `FIRMWARE_VER` and every other key are kept. A block built from
a layout is minimal, and carries none of them.

Both commands check the table as they build the plan, before anything is written. They refuse
each of these:

- A partition in a region the table format reserves
- A partition that runs past the end of the device
- Two partitions that overlap
- A partition of zero sectors
- Two partitions with the same name

Names must be unique because `--partition` aims a write by name, at a range whose end is known.
[Addressing a partition by name](#addressing-a-partition-by-name) describes it.

### The JH7110 eMMC fix-up

A StarFive JH7110 boot disk carries two words in its first two sectors that the GPT does not
own. In eMMC mode, the boot ROM reads a header from the start of the disk. A sentinel fails the
header's check, and the ROM loads its SPL from a backup address instead. `spl_tool -i` writes
both words: the backup address at byte `0x4`, and the sentinel `0x5A5A5A5A` at byte `0x290`.

`author-gpt` writes a fresh protective MBR over the first word. `repair-table` rewrites the sector
that holds the second, and restores a lost protective MBR beside the first. Both commands keep the
fix-up a disk already carries, and so does `flash-firmware`. The plan says so on a `keeps` line.
The line names the backup address and the partition it falls in:

```text
  keeps        This write keeps the JH7110 boot ROM's eMMC fix-up that the disk carries. The ROM loads its SPL from byte 0x200000, inside partition 'spl'.
```

A disk without the sentinel gets no fix-up, and its plan has no `keeps` line. A repair does not
rebuild a backup address that was erased with the rest of sector 0. The `keeps` line then says the
ROM loads its SPL from byte `0x0`. A repair of the backup GPT writes nothing near the fix-up.

## Addressing a partition by name

Every command that takes an `<lba>` also takes `--partition <name>` in its place. The range then
comes from the device's own table:

```sh
pyrographer dump --partition boot boot.img
```

```text
Partition:    boot (LBA 40960, 229376 sectors, 112.00 MiB)
Reading 112.00 MiB...
  100.0%  112.00 MiB of 112.00 MiB  4.18 MiB/s
Read 112.00 MiB in 26.8s.
Wrote boot.img
SHA-256:      <the image's SHA-256>
```

With `--partition`, `dump` takes no sector count, because the table records each partition's
length.

On a write, a name is the safer form. An LBA is a number you supply, and pyrographer cannot check
it against a partition. A name resolves against the table, which records where the partition
ends, so only a name can refuse an image too big to fit:

```sh
pyrographer flash --partition uboot too-big.img
```

```text
error: invalid request: the image is 5242880 bytes, which needs 10240 sectors, and the
partition 'uboot' is 8192 sectors long. Writing it there would overrun the end of 'uboot'
into whatever follows it
```

At a raw LBA, the same image runs through the end of `uboot` and into `trust`. The board accepts the
write, because the sectors after a partition are valid sectors.

Names match exactly. If the board has no partition with the name you give, the error lists the
names it has:

```sh
pyrographer flash --partition Boot boot.img
```

```text
error: this device has no partition named 'Boot'. Its partitions are: uboot, trust, misc, boot,
rootfs
```

pyrographer does not correct a near miss such as `Boot` for `boot`. On a board with both `boot`
and `boot_a`, a guessed match can aim a write at the wrong partition.
