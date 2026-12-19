# Android devices

An Android device in fastboot is driven by the `fastboot` commands. Fastboot is the protocol a
phone's bootloader serves, and fastbootd serves the same protocol from Android's userspace. It
writes named partitions and reads none back, so an Android device has no flash agent. The block
verbs (`info`, `dump`, `flash` and `verify`) refuse a phone, and the commands on this page drive
it instead. A phone in recovery takes an update package by `sideload`.

Every command on this page is `[UNVERIFIED]`. Each is pinned against a scripted device, and no
phone has answered one yet.

## Finding a phone

`list` finds an Android device by the interface it presents, because each phone maker uses its
own vendor ID. A phone in fastboot reads `fastboot`, and one serving ADB reads `ADB`:

```text
18d1:4ee0  fastboot      bus 003 address 21  (bcdUSB 0200)
```

A Rockchip device booted into Android serves ADB on Rockchip's vendor ID. It is listed as `ADB`,
not as a board in maskrom.

The fastboot commands act on the one phone in fastboot without being told which. A board in
another mode on the same bus does not count. With two phones in fastboot, name one with
`--device`, as `list` prints it.

On Linux, opening a phone needs a udev rule. [Installing](../../getting-started/installing.md)
gives one that covers every phone by its interface.

## Reading what the bootloader reports

`fastboot info` asks the bootloader for every variable it lists, and lays them out:

```sh
pyrographer fastboot info
```

```text
Device:       18d1:4ee0  003:21 (fastboot)
Answered by:  the bootloader
Product:      hammerhead
Serial:       0123456789abcdef
Bootloader:   HHZ20h
Unlocked:     no
Secure:       yes
Slots:        not reported
Download:     up to 1.00 GiB at a time

Partitions:
  boot         22.50 MiB  raw
  recovery     22.50 MiB  raw

Every variable, as the device listed it:
  version-bootloader: HHZ20h
  product: hammerhead
  ...
```

The output above is illustrative. A value the bootloader leaves out reads `not reported`.
Bootloaders differ in what they list, and in how they write each line `[COMMUNITY]`. The last
section is the list as the device sent it, which is what a report about a phone needs.

| Row | What it says |
|---|---|
| Answered by | The bootloader, or fastbootd |
| Product | The codename a build is made for |
| Unlocked | Whether the bootloader accepts images it did not sign. A locked one refuses a write. |
| Secure | Whether the bootloader requires signed images |
| Slots | How many slots an A/B device has, and which one is active |
| Download | The most one download can stage. A larger image is sent in parts. |

A bootloader that does not answer `getvar:all` is asked for these variables one at a time.

`fastboot getvar <name>` asks for one variable, and prints its value:

```sh
pyrographer fastboot getvar product
```

A variable the device does not know is reported as such, and the command exits non-zero.

## Rebooting

`fastboot reboot` reboots the device to its system, or to a target you name:

```sh
pyrographer fastboot reboot recovery
```

| Target | Where the device goes |
|---|---|
| `system` (the default) | A normal boot of the installed system |
| `bootloader` | The bootloader's own fastboot |
| `fastboot` | fastbootd, the fastboot in Android's userspace |
| `recovery` | The recovery |

`reboot` and `reboot bootloader` are documented commands `[DOC]`. The other two are the ones
AOSP's own tool sends `[COMMUNITY]`, and a bootloader that does not know one refuses it with its
own reason. A device that leaves the bus before it answers has rebooted, and the command
succeeds.

## Booting an image from RAM

`fastboot boot` sends a boot image to the device and runs it, without writing flash:

```sh
pyrographer fastboot boot lineage-recovery.img
```

The file must be a boot image, which begins with `ANDROID!`. It must also fit one download, the
limit `fastboot info` shows. A file of any other kind is refused before anything is sent, a zip
archive among them. Nothing on the phone changes, so the command asks for no confirmation. Most
bootloaders refuse `boot` while they are locked `[COMMUNITY]`.

A recovery booted this way runs until the phone restarts, and can install an update package by
sideload with the phone's recovery partition untouched.

## Writing a partition

`fastboot flash` writes an image to a partition the device names:

```sh
pyrographer fastboot flash recovery lineage-recovery.img
```

```text
Device:       18d1:4ee0  003:21 (fastboot)
Product:      hammerhead
Unlocked:     yes
Partition:    recovery
Holds:        22.50 MiB
Image:        lineage-recovery.img (16.00 MiB), a boot image
Sends:        one download
Read back:    no. Fastboot reads no partition back. The device's OKAY says it took the image
and wrote it, not that the partition holds it.

Proceed? [y/N]
```

**A fastboot write is not read back.** Fastboot has no way to read a partition, so pyrographer
cannot check what landed. The device's `OKAY` says it took the image and wrote it. Every plan says
so, and so does the line printed when the write ends.

The plan is made before anything is written, and it checks what it can:

| Check | Refused when |
|---|---|
| The file against the partition | A zip, or an image whose magic names another kind than the partition holds, such as a boot image aimed at `vbmeta` |
| The size | The image lays down more than the partition holds. A sparse image is measured by what it expands to. |
| The product | `--product` names a codename the device does not answer |
| The slot | `--slot` names a slot for a partition that has none, or for one the device does not say has slots |
| The image | It is empty |
| A logical partition | The partition lies inside `super`. It needs resizing first, and pyrographer does not resize one. |

On a partition with slots, the flash aims at the active slot, and the plan names it:
`boot_b (slot b)`. `--slot other` aims at the slot that is not active, and `--slot a` names one.
That is how AOSP's own tool aims a flash `[COMMUNITY]`. A device that does not answer `has-slot`
for a partition is sent its bare name, as AOSP's tool sends it `[DOC]`. Where that device counts
two slots, the bootloader decides which one the bare name means, and the plan warns you. Name the
partition with its slot instead, as in `boot_a`, to be sure.

`--product dumpling` makes the flash refuse unless the device answers that product. It is the
codename a build is made for, and `fastboot info` shows it.

An image larger than one download goes as several sparse images, each under the device's limit.
The device lays each part down where it belongs `[COMMUNITY]`. The plan says how many. A
device that reports no limit is sent the image whole, and refuses it if it cannot take it. No
download carries 4 GiB, so a larger image is split for every device.

If a flash of several parts stops between them, the partition holds part of the image. The error
says how many parts the phone took. Flash the partition again before the phone starts from it.

A locked bootloader refuses a flash itself, and the plan shows the lock state before you agree.
`--dry-run` prints the plan and stops, and `--yes` answers the question.

## Unlocking the bootloader

`fastboot unlock` unlocks the bootloader. **The phone erases everything on it as it unlocks**:
every app, account, photo and file `[DOC]`. The phone also asks on its own screen, usually
answered with its volume and power keys `[COMMUNITY]`.

Phones take one of two commands, and `--via` names which:

| `--via` | Sends | Taken by |
|---|---|---|
| `flashing` | `flashing unlock` | Current bootloaders `[DOC]` |
| `oem` | `oem unlock` | Older ones, the Nexus 5 and the OnePlus 5T among them `[COMMUNITY]` |

pyrographer never tries one after the other. A second command sent after a refusal is a second
destructive act, and nobody agreed to it.

```sh
pyrographer fastboot unlock --via oem
```

```text
Device:       18d1:d00d  003:21 (fastboot)
Product:      dumpling
Serial:       not reported
Unlocked now: no
Secure:       yes
Sends:        oem unlock

Unlocking erases everything on the phone: every app, account, photo and file. The phone also
asks on its own screen, usually answered with its volume and power keys. A phone that was never
set to allow unlocking refuses.

Type the device (003:21) to unlock it, or anything else to stop:
```

Typing the coordinate agrees to one phone, where a keystroke agrees to whatever is on the screen.
`--dry-run` prints the plan and stops. `--yes` answers the question only beside `--device`,
which names the phone by another route. A bootloader that reports itself unlocked already is not
sent the command.

A phone's answer to the command is not proof that it unlocked. Some phones answer first and ask on
their screen afterward `[COMMUNITY]`. One that erases itself leaves the bus without answering, and
so does one whose cable came out. `unlock` says which of the two it saw. The phone's screen, or
`fastboot info` once it is back, says whether it unlocked.

Many phones need a setting turned on before they take an unlock. On a OnePlus 5T, it is *OEM
unlocking* in Developer options `[COMMUNITY]`. A phone that is not set to allow it refuses, with
its own reason.

Locking is not offered. Locking a bootloader over an image it does not trust can leave a phone
that refuses to boot `[COMMUNITY]`.

## Changing the active slot

`fastboot set-active` makes a slot the one an A/B device boots:

```sh
pyrographer fastboot set-active b
```

A slot is one letter. `fastboot info` shows how many a device has, and which one is active.

## Sending a raw command

`fastboot cmd` sends one command as it is typed, and prints the device's lines and its answer:

```sh
pyrographer fastboot cmd "oem device-info"
```

**This command is ungated.** It has no plan and no confirmation, and it reaches every command the
other actions gate or leave out, locking included. It is there for what a maker adds, such as an
unlock that takes a code: `oem unlock <code>` `[COMMUNITY]`. A command over 64 bytes is refused,
because older bootloaders read no more.

## Installing an update package by sideload

`sideload` sends an update package, such as a LineageOS build, to the phone's recovery. On the
phone, boot recovery, then choose *Apply update* and *Apply from ADB*. Recovery then serves ADB,
and `list` shows the phone as `ADB`.

```sh
pyrographer sideload lineage-22.1-20260901-nightly-dumpling-signed.zip
```

```text
Device:       18d1:d001  003:22 (ADB)
State:        sideload
Phone says:   dumpling
Serial:       2f1c3a9b
Package:      lineage-22.1-20260901-nightly-dumpling-signed.zip (1.21 GiB)
Package for:  dumpling

Recovery checks the package's signature before it installs it, and asks on its own screen about
one it cannot check.

Proceed? [y/N]
```

The plan names the state the phone connected in, the device it says it is, and its serial number.
It also names the device the package names in its own metadata. A phone that is not in recovery's sideload is
refused before anything is sent, and the refusal says which menu entries start it. The serial
number is the phone's USB serial string, because recovery's ADB names none of its own `[DOC]`.
A sideload is sent only to the phone with that serial number. A phone with another, or with none
where the planned phone had one, is refused.

If the package names its devices and the phone says it is none of them, the plan warns you. It is
not refused, because one build can serve phones whose recovery gives another name. Recovery makes
its own checks either way, of the package's signature and of the device `[COMMUNITY]`. Where
either side names nothing, there is nothing to compare, and the plan says so. A package whose
metadata is compressed is reported as not read.

Recovery reads the package more than once: once to verify it, and again to install it
`[UNVERIFIED]`. The progress line is measured against twice the package for that reason. A
sideload is not read back. Recovery's own checks are what stand behind it.

**A sideload that ends does not mean the package installed.** Recovery ends every sideload the same
way, whatever the install did `[DOC]`. The phone's screen says whether it worked. If the transfer
stops partway, recovery can have installed part of the package. Sideload again before the phone
starts its system.

Recovery's sideload asks for no ADB authentication `[DOC]`. A phone serving ADB from a running
system does ask, and `sideload` refuses it with what to do instead. A running `adb` server holds
the phone's ADB interface, so stop it with `adb kill-server` first.

`--dry-run` prints the plan and stops, and `--yes` answers the question.

## Seeing the wire

Each fastboot command takes `--wire-log <file>`, and writes every command and reply to that file,
in the layout [Serial lines](serial.md#seeing-the-wire) describes. A capture of `fastboot info`
from a phone is what pins how its bootloader answers. `sideload` takes `--wire-log` too, and its
log holds the whole package.

## When a reply does not come

A bootloader that refuses a command answers `FAIL` with its reason, and the command reports it.
A reply that never comes, or one the protocol does not define, leaves pyrographer unsure where
the device is. The command then stops, and sends nothing more.

A quick command waits 10 seconds for its reply `[WEAK]`. A command that writes or erases a
partition, or waits for a person to confirm something on the phone, waits 10 minutes `[WEAK]`.
