# Android devices

An Android device in fastboot is driven by the `fastboot` commands. Fastboot is the protocol a
phone's bootloader serves, and fastbootd serves the same protocol from Android's userspace. It
writes named partitions and reads none back, so an Android device has no flash agent. The block
verbs (`info`, `dump`, `flash` and `verify`) refuse a phone, and the commands on this page drive
it instead.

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

## Seeing the wire

Each fastboot command takes `--wire-log <file>`, and writes every command and reply to that file,
in the layout [Serial lines](serial.md#seeing-the-wire) describes. A capture of `fastboot info`
from a phone is what pins how its bootloader answers.

## When a reply does not come

A bootloader that refuses a command answers `FAIL` with its reason, and the command reports it.
A reply that never comes, or one the protocol does not define, leaves pyrographer unsure where
the device is. The command then stops, and sends nothing more.

A quick command waits 10 seconds for its reply `[WEAK]`. A command that writes or erases a
partition, or waits for a person to confirm something on the phone, waits 10 minutes `[WEAK]`.
