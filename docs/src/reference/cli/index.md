# Command line

The pages in this part cover the command-line tool, one group of commands to a page. Each
section gives what to type, what it prints, and what it refuses. This page covers finding a
device and naming one.

`pyrographer --help` prints every command and option, and `pyrographer --version` prints the
version. `-h` and `-V` are their short forms.

## Listing devices

Connect a board in its boot or recovery mode, then list the detected devices:

```sh
pyrographer list
```

```text
2207:350e  loader        bus 003 address 12  (bcdUSB 0201)
```

`list --blocks` also lists the machine's own disks, which [Block devices](block-devices.md)
covers.

`list` needs no permission to open a device, because it reads everything it prints from
descriptors the operating system has already cached. Discovery scans by vendor ID, so it finds
any Rockchip SoC in device mode, including a part pyrographer has no entry for.

An Android device is found by the interface it presents rather than by its vendor ID, because
each phone maker uses its own. Its mode reads `fastboot` or `ADB`, whatever vendor ID it is on.
That includes a Rockchip device booted into Android. Neither mode reads flash back, so the block
verbs refuse an Android device.

A Rockchip or Ingenic board running Linux can present a network port, a serial port, a camera or a
keyboard over USB. It keeps its maker's vendor ID as it does. It is in no boot mode, so it is not
listed.

The mode column is a claim, read from the low bit of `bcdUSB` and the serial string. An odd
flag means a loader, and pyrographer trusts it. An even flag means either the BootROM or a loader
that does not set the flag. The RK3576 SPL loader and the RK3588 usbplug loader both leave it
even.

Both loaders present a serial string, and the BootROM on both presents no string at all. An even
flag with a serial string is therefore listed as a loader. Two boards are the evidence for that
reading.

The device-bound commands settle every even flag by asking. They open the board and send one probe
command, which a running loader answers. A BootROM presents the same bulk endpoints with nothing
serving them, so it fails the probe. The command then refuses, names the mode as maskrom, and
points to [`db`](bootstrapping.md#bringing-a-maskrom-board-to-loader-mode).

A board that answers the probe is running a loader, even when pyrographer refuses the answer.
The command then reports that refusal, and not maskrom, because an upload would not fix it.

## Choosing between boards

If one board is connected, every device-bound command acts on it without being told which. If
more than one is connected, name the board with `--device` and the bus and address that `list`
prints:

```sh
pyrographer list
```

```text
2207:350e  loader        bus 003 address 12  (bcdUSB 0201)
2207:350e  loader        bus 003 address 14  (bcdUSB 0201)
```

```sh
pyrographer info --device 003:14
```

The bus and address distinguish two identical boards, which share a product ID.

`--device` also names a block device by its node, as in `--device /dev/sdb`. It names a flash
behind a bootloader prompt by its medium and its serial port, as in `--device ecnt@/dev/ttyUSB0`,
which [Serial lines](serial.md#the-vendor-flash-behind-a-stock-loader) describes. A bus and
address begins with a digit, a node with a slash, and a medium with a letter. pyrographer never
chooses a block device or a medium by default, so `--device` is the only way to select one.
