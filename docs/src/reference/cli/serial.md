# Serial lines

Five commands work over a serial line rather than over USB. `recover` writes a bootloader to a
StarFive board's flash, and `uartboot` boots a StarFive or MediaTek board into U-Boot without
writing anything. `console` watches what a board prints on its serial console, and `uboot`
drives a bootloader prompt. `term` hands the console to you, as a terminal program does.

## The serial port

Each command claims the serial port it opens, and holds it until the command ends. A port that
another program holds is refused:

```text
error: device is busy: serial port /dev/ttyUSB0 is in use: another program holds its lock. A
terminal such as tio or picocom holds the port for as long as it is open. Close it, then try
again.
```

Two programs reading one port split its bytes between them. During a transfer, a terminal left
open in another window takes the board's answers, and the transfer fails. The terminal programs
claim a port the same way: tio always, and picocom in its usual build. Neither can open a port
that pyrographer holds. A program that claims nothing, such as `screen`, is not stopped.

On Windows, a COM port's driver refuses a second open by itself. The claim is `[UNVERIFIED]`
against tio and picocom, and on Windows.

## Seeing the wire

Each of the five commands takes `--wire-log <file>`, and writes every byte sent and received to
that file. Each event is stamped with the seconds since the port opened, and shown in hex and in
ASCII. `>` marks bytes sent to the board and `<` bytes read from it. `=` marks a change the host
made to the line: its rate, a control line, or a break. A log never overwrites a file, so a name
that is already taken is refused.

```text
    0.000030 > 03                                                |.|
    0.923280 < 3c 49 4e 54 45 52 52 55  50 54 3e 0d 0a           |<INTERRUPT>..|
    0.923407 < 3d 3e 20                                          |=> |
    0.923458 > 63 72 63 33 32 20 30 78  34 30 30 30 30 30 30 30  |crc32 0x40000000|
             > 20 30 78 31 30 30 0d                              | 0x100.|
```

An event longer than 16 bytes continues on lines with no stamp. A log that cannot be written is
reported at the end, and the command carries on without it.

`recover` and `uartboot` also take `--verbose`, which prints each block as it is sent and the
board's answer to it. A board that asks for a block again shows here. Several `NAK`s read together
are one request, and the line says how many arrived and which block the sender holds at:

```text
  sent block 1 (128 bytes)
  block 1 (128 bytes) asked for again by 3 requests read together
  sent block 1 (128 bytes) again, resend 1
  block 1 (128 bytes) accepted
```

For a MediaTek board, `--verbose` prints each step of the boot, and each packet of the FIP. A
packet that BL2 found corrupt is sent again:

```text
  BL2 moved the line to 921600 baud
  sent FIP packet 0 (16384 bytes)
  FIP packet 0 accepted
  sent FIP packet 1 (16384 bytes)
  FIP packet 1 arrived corrupt: BL2 computed 0x1c2e, where 0x1c2f was sent
  sent FIP packet 1 (16384 bytes) again, resend 1
  FIP packet 1 accepted
```

## Recovering a StarFive board

StarFive's JH7110 boards, such as the VisionFive 2 and the Milk-V Mars CM, recover over a serial
line. Their BootROM has no USB, and acts as an XMODEM receiver. The board therefore does not
appear in `list`, and takes no `--device`. Strap the board into UART recovery, and name the
serial port with `--port`. `recover` then waits for you to power the board on.

`recover` sends StarFive's recovery agent to the BootROM. It then writes the board's QSPI NOR
flash through the agent's menu:

```sh
pyrographer recover --port /dev/ttyUSB0 --agent jh7110-recovery-20230322.bin \
    --spl u-boot-spl.bin.normal.out --uboot u-boot.itb
```

```text

This will write the boot flash of a StarFive JH7110 board over /dev/ttyUSB0.

  agent        161.41 KiB, sent to the BootROM first
  SPL          137.72 KiB at 0x0, agent menu entry 0, its header checked
  U-Boot       1.24 MiB at 0x100000, agent menu entry 2

The agent writes a backup copy of the SPL at 0x200000, inside the U-Boot region. U-Boot is written after it and overwrites that copy, as StarFive's own procedure does.

Warning: this write is not read back. The recovery protocol cannot read
flash. Each block's acknowledgment confirms that the board received it,
and the agent's verdict that its write finished, not that the flash
holds it.
Nothing here can be undone.
Proceed? [y/N]
```

The whole recovery is `[UNVERIFIED]` against hardware.

`recover` takes three files:

- `--agent` takes the recovery agent, a `jh7110-recovery-*.bin` from StarFive's Tools
  repository. `recover` checks its header, and that it carries the agent's menu.
- `--spl` takes the SPL, as a raw `u-boot-spl.bin` or as a `u-boot-spl.bin.normal.out`.
  `recover` adds the 1024-byte StarFive header to a raw file, and checks the header a
  `.normal.out` already carries.
- `--uboot` takes the U-Boot payload, a FIT image such as `u-boot.itb`, and sends it unchanged.

At least one of `--spl` and `--uboot` is required, and `--spl` requires `--uboot` as well. The
agent writes a second copy of the SPL at 2 MiB, inside the U-Boot region. An SPL written alone
therefore breaks the U-Boot already on the board. With both files, the SPL is written first and
U-Boot second, as StarFive's own procedure does.

`recover` refuses a file larger than the agent writes: 1 MiB for the SPL with its header, and
15 MiB for U-Boot. `--dry-run` prints the plan and stops without opening the port. `--yes` skips
the confirmation, as it does for `flash`.

**`recover` types at the agent only when the agent asks.** Whenever the agent is not receiving a
file, it reads a line of input, and it reads stray bytes as typing. `recover` waits for the
agent's prompt before it types a menu choice, and for the agent to ask for a file before it sends
one. If the agent answers a block with text, `recover` stops at once.

**OTP fuses are never touched.** The agent's menu also offers to burn the SoC's OTP fuses, which
cannot be undone. `recover` never chooses that entry. If the fuse menu ever appears, `recover`
stops, sends nothing more, and tells you to power the board off.

**The write is not read back.** The recovery protocol cannot read flash. After each file the agent
reports `updata success` or `updata fail`, and `recover` reports a failure as an error. Neither
verdict proves that the flash holds the file. Every other write in pyrographer reads each window
back. The plan states this before you confirm, and `recover` repeats it at the end:

```text
Recovery complete. The agent reported every write as done. This board's write cannot be read back.
Power off, return the boot strap to normal, and power on.
```

`recover` writes the QSPI NOR flash and not the eMMC. The agent's eMMC entries write the SPL over
the start of the disk, where its partition table is. To write a board's eMMC, boot U-Boot in RAM
and write the eMMC as a disk, as the next section describes.

On Linux, opening a serial port requires your user to be in the `dialout` group, or in `uucp` on
some distributions. If the open is refused, pyrographer says so. The window has the same recovery
flow, as [Recovering a StarFive board](../gui.md#recovering-a-starfive-board) describes.

## Booting a StarFive board into U-Boot

`uartboot` brings a board up into U-Boot in RAM, and writes nothing. It is the serial counterpart
of `db`, which loads U-Boot into a Rockchip board over USB. `--rom` names the board's chip, and is
required. A StarFive and a MediaTek BootROM speak unrelated protocols, and a serial line does not
say which one is on its far end. Each chip takes its files under the names its vendor's builds
use, and `uartboot` refuses a file flag that belongs to the other chip.

For a StarFive JH7110, `uartboot --rom jh7110` sends an SPL to the BootROM, and the SPL loads
U-Boot over the same serial line by YMODEM. `uartboot` then stops U-Boot at its prompt.

```sh
pyrographer uartboot --rom jh7110 --port /dev/ttyUSB0 \
    --spl u-boot-spl.bin.normal.out --uboot u-boot.itb
```

```text

Booting U-Boot in RAM on a StarFive JH7110 board over /dev/ttyUSB0. Nothing is written to the board.

  SPL          137.72 KiB, sent to the BootROM, its header checked
  U-Boot       1.24 MiB, sent to the SPL by YMODEM

U-Boot is running in RAM, stopped at its prompt. Nothing was written to the board.
Run `pyrographer uboot --port /dev/ttyUSB0 --gadget ums` to hand its eMMC to this machine as a disk, or `pyrographer term --port /dev/ttyUSB0` to type at the prompt yourself.
```

The SPL must be a mainline U-Boot SPL built with `CONFIG_SPL_YMODEM_SUPPORT`, which mainline's
VisionFive 2 configuration sets. With the board still strapped for UART recovery, that SPL loads
U-Boot from the serial line. StarFive's own SPL loads U-Boot from SPI flash instead, and
`uartboot` reports the device the SPL names. `--prompt` names a U-Boot prompt other than `=> `.

`uartboot` is `[UNVERIFIED]` against hardware.

### Writing a StarFive eMMC as a disk

A RAM-booted U-Boot built with `CONFIG_CMD_USB_MASS_STORAGE` hands the board's eMMC to this
machine as a disk. Mainline's VisionFive 2 configuration does not enable it, so U-Boot has to be
built with it. The [block-device commands](block-devices.md) then write the disk, and read back
every window they write:

1. Strap the board into UART recovery. Connect the serial adapter, and a USB cable from this
   machine to the board's USB device port.
2. Run `uartboot`, and power the board on.
3. Run `uboot --gadget ums` on the same port. If the eMMC is not `mmc:0`, name it with
   `--gadget-dev`. `uboot --cmd 'mmc list'` lists the board's MMC devices.
4. Run `list --blocks` to find the disk, and write it with `flash --device`.

The route is `[UNVERIFIED]` against hardware.

## Booting a MediaTek board into U-Boot

`uartboot --rom mt7986` brings a MediaTek MT7986 board, such as the Banana Pi BPI-R3, up into
U-Boot in RAM, and writes nothing. The MT7986 BootROM listens on the board's debug UART for a
moment after power-on, whatever medium the board's switches select. Start `uartboot` with the
board powered off, and then power the board on. `uartboot` probes for the BootROM until it
answers.

```sh
pyrographer uartboot --rom mt7986 --port /dev/ttyUSB0 \
    --bl2 bl2.bin --fip bananapi_bpi-r3-emmc-bl31-uboot.fip --prompt 'MT7986> '
```

```text

Booting U-Boot in RAM on an MT7986 board over /dev/ttyUSB0. Nothing is written to the board.

  BL2          185.25 KiB, sent to the BootROM at 460800 baud, run at 0x201000
  FIP          268.92 KiB, sent to BL2 at 921600 baud

The board must be powered off now. Its BootROM listens for a moment after
power-on, and pyrographer probes for it until it answers.

Waiting for the BootROM. Power the board on now.
```

The boot has two stages. The BootROM takes BL2, TF-A's second-stage loader, into its SRAM and
runs it. BL2 then takes the FIP, which holds BL31 and U-Boot, over the same line, and runs it.
`uartboot` stops U-Boot at its prompt, and prints what the BootROM said the chip is. Each stage
is checked before what follows it runs:

- The BootROM's hardware code must be the MT7986's. A BootROM with secure boot or an
  authorization turned on is refused, because `uartboot` sends an unsigned BL2.
- The BootROM returns a checksum over the BL2 it received. `uartboot` compares it with the
  file's, and BL2 runs only when the two agree.
- BL2 checks every 16 KiB packet of the FIP, and a packet it finds corrupt is sent again.
- BL2 reports how much of the FIP it received, and the count must equal the file's length.

**The files.** `--bl2` is the raw `bl2.bin` of a TF-A built with `BOOT_DEVICE=ram` and
`RAM_BOOT_UART_DL=1`. OpenWrt publishes no such BL2. Its `*-preloader.bin` files are BL2s for a
flash medium, and carry the BootROM's boot header, which `uartboot` refuses. OpenWrt's
`arm-trusted-firmware-mediatek` package defines the variant `mt7986-ram-ddr4` that builds one for
a DDR4 board. `--fip` is a FIP, such as OpenWrt's `*-bl31-uboot.fip`. Whether a RAM BL2 runs a FIP
built for a flash medium is `[UNVERIFIED]`.

**The rates.** BL2 goes at 460800 baud and the FIP at 921600. `--bl2-baud` and `--fip-baud` lower
either rate, for an adapter or a line that cannot carry it. The console runs at 115200 before the
boot and after it, so U-Boot answers there.

**A board that is already running.** The probe sends one byte, `0xa0`, until the BootROM answers,
and nothing else. A console that sends that byte straight back is not the BootROM. A boot log
from the board's own storage means the BootROM's moment has passed. `uartboot` stops at either,
and says to power the board off and start again.

**An adapter that stops receiving.** An FTDI FT232R adapter reads one `0x00` when the board loses
power with the port open. It then receives nothing until the port is opened again `[COMMUNITY]`.
A board switched off and on while `uartboot` waits is then never heard, so power the board off
before you start `uartboot`. A 10 kOhm pull-up resistor on the adapter's RX line also prevents it
`[COMMUNITY]`.

A probe that heard one `0x00` and then nothing names this adapter behavior when it gives up.

The BPI-R3 has no USB device port, so no gadget follows the boot. `uboot` on the same port drives
the RAM-booted U-Boot from its prompt. `--prompt` names the prompt the U-Boot in the FIP presents.
OpenWrt's BPI-R3 build presents `MT7986> `.

`uartboot --rom mt7986` is `[UNVERIFIED]` against hardware. The BootROM's protocol comes from
community tools, and BL2's from MediaTek's own TF-A source.

## Watching a serial console

`console` watches a board's serial console for text you name, such as the verdict of a self-test
the board runs at boot. Give the port, the text that means the board worked (`--expect`), and the
text that means it did not (`--or-fail`):

```sh
pyrographer console --port /dev/ttyUSB0 --expect 'selftest: PASS' --or-fail 'selftest: FAIL'
```

```text
[    0.000000] Booting Linux ...
selftest: PASS

Saw "selftest: PASS" on /dev/ttyUSB0.
```

The console watch is `[UNVERIFIED]` against hardware.

`console` writes the transcript to standard error as it arrives, and the verdict to standard
output. A script can read the verdict and log the transcript. If an `--or-fail` pattern
appears, `console` exits non-zero. Its message is then a plain sentence rather than an `error:`,
because the board reported the failure and pyrographer ran correctly.

Both options can repeat. `console` reports whichever pattern the board printed first, in
whatever order the options were given. If a board prints `FAIL` at stage one and `PASS` at stage
two, `console` reports the `FAIL`.

Patterns match as bytes, with no line splitting and no normalization. A trailing space is part
of the pattern. To write a byte that your shell removes or interprets, use one of these escapes:

- `\n`, `\r` and `\t`
- `\0`
- `\\`
- `\xNN`, a byte in hex

`console` refuses an unknown escape as it reads the option, so a typo cannot become a pattern
that never matches.

`--reads <n>` sets how long the line can stay quiet, counted in reads rather than seconds. Each
quiet read lasts about a second, and the default is 30. A board that is printing keeps the wait
open, so a long boot log does not use it up. `--baud <rate>` sets the line's baud rate, which
defaults to 115200.

If no pattern matches before the line falls quiet, `console` reports that the pattern did not
appear. It does not claim the board failed. The cause can be a failure, a slow boot, a wrong baud
rate, or a console on another UART:

```sh
pyrographer console --port /dev/ttyUSB0 --expect PASS --reads 5
```

```text
error: protocol error: nothing matching "PASS" arrived on the console before the line fell quiet
for 5 reads in a row. Recent console output:
U-Boot SPL 2026.04
```

`console` reads only what a board prints by itself. It does not drive a login prompt, because a
login needs credentials and pyrographer handles none.

## Driving a U-Boot prompt

`uboot` drives a U-Boot prompt, the last stage before an operating system, over the same serial
port. Every form first sends Ctrl-C to interrupt autoboot. It sends nothing else until the prompt
appears, unless `--interrupt` names other keys:

| Where the board is | What Ctrl-C does |
|---|---|
| A countdown | Stops it |
| A boot menu | Closes the menu without running an entry |
| The prompt | Prints `<INTERRUPT>` and a new prompt |

Any other key is unsafe at a boot menu. Enter runs the highlighted entry, and from U-Boot 2025.10
a letter or digit runs the entry it labels. On OpenWrt's BPI-R3 U-Boot, entries 6 and 7 install
a bootloader to NOR and NAND.

`uboot` stops and reports two cases that Ctrl-C cannot interrupt. A boot menu from U-Boot 2021.01
or earlier has no key that closes it, and reaching its console means choosing an entry. Stop such
a board at a terminal, then run `uboot` again. A U-Boot built with `AUTOBOOT_KEYED` stops only for
its own key or string, which `--interrupt` names.

Some loaders count down with no banner at all. Mainline U-Boot prints each second of its
countdown as three backspaces and the next number. A build with its banner taken out prints only
those, as the loader of a Hasivo S600WP-5XGT-1S+ switch does. `uboot` treats a second from 9
down to 1 as the countdown, and answers it as it would the banner.

A board that runs out its countdown boots, and U-Boot prints `Starting kernel ...` as it hands
over. If no prompt follows, `uboot` reports that the board booted, and whether a key went out at
its countdown first.

`--interrupt-at` sets when the first Ctrl-C goes out:

| Value | When Ctrl-C goes out |
|---|---|
| `start` (the default) | At once, and again at the first countdown or boot menu |
| `countdown` | Only once the board prints its countdown or a boot menu |

A board with `bootdelay=0` checks for a key only once, so `start` sends the key early. Some vendor
loaders hang on a key that arrives during their boot. A Gemtek W1700K's stock loader stopped that
way twice, before its countdown, and needed a power cycle. `countdown` sends nothing while the
board prints. A board already at its prompt prints nothing, so a line that stays silent from the
start gets one Ctrl-C:

```sh
pyrographer uboot --port /dev/ttyUSB0 --prompt 'ECNT> ' --interrupt-at countdown --cmd version
```

`--interrupt` names the keys a board's countdown asks for, in order and separated by commas. The
default is `ctrl-c`. Three keys go by name: `ctrl-c`, `esc` and `space`. Letters are typed as
written, case included.

Some vendor loaders stop only for Esc, and a keyed build stops only for its own string. Hasivo's
RTL930x switches stop for Ctrl-C, then `z`, then `h`. The sequence is measured on an
S600WP-5XGT-1S+, typed by hand, and reported on other models `[COMMUNITY]`:

```sh
pyrographer uboot --port /dev/ttyUSB0 --baud 38400 --prompt 'RTL9300#' --interrupt ctrl-c,z,h --cmd version
```

The keys answer the first countdown or autoboot notice. A boot menu still gets Ctrl-C alone,
because a letter selects the menu entry it labels. A digit and Enter are refused outright. Once
the prompt appears, `uboot` sends one Ctrl-C, which clears whatever the keys left on the command
line. Under `--interrupt-at start`, the key sent at once is still Ctrl-C.

`uboot` checks each command before it runs. It types the text, waits for the board to echo it,
and only then presses Enter. If the echo differs from what was typed, a byte was lost on the way.

`uboot` then sends Ctrl-C, which discards the line unrun, and types the line again one byte at a
time. If a byte still comes back wrong, `uboot` discards the line and stops, and the command never
runs. Some vendor loaders drop bytes from a line sent all at once, and this is what catches them.
A command is printable ASCII.

`uboot` matches the prompt only where it begins a line. U-Boot's own `crc32` prints `==> ` before
the checksum, which holds the default prompt `=> `, and the whole line still comes back:

```sh
pyrographer uboot --port /dev/ttyUSB0 --cmd 'crc32 0x40000000 0x100'
```

```text
crc32 for 40000000 ... 400000ff ==> e417ec0a
```

`--reads <n>` sets how long each wait lets the line stay quiet, as for `console`. A board that
stays silent through a long DRAM calibration needs more than the default 30. A warm reboot of an
RTL838x switch can stay silent for over 30 seconds `[COMMUNITY]`.

`uboot --capture` has run on a Realtek RTL9300 switch, as
[Hardware support](../../getting-started/hardware-support.md) records. The rest of the `uboot`
driver is `[UNVERIFIED]` against hardware.

### Rebooting a running Linux

A board that has booted Linux holds its console with a login prompt or a shell, and its
bootloader comes up only after a reset. `--from-linux sysrq` resets it from the console, with no
login, by the kernel's SysRq. On a serial console, a BREAK makes the kernel take the next
character as a SysRq key `[DOC]`. `uboot` sends three, each after its own BREAK:

| Key | What the kernel does |
|---|---|
| `s` | Syncs every filesystem |
| `u` | Remounts every filesystem read-only |
| `b` | Resets the board at once |

The reset key alone neither syncs nor unmounts, which is why `s` and `u` go first. Each key goes
out only once the kernel has printed its answer to the one before. The kernel prints that answer
on a quiet console too. A key its SysRq mask leaves off is answered `This sysrq operation is
disabled.`, and the next key follows. A refused reset stops `uboot` with the board still running
Linux.

```sh
pyrographer uboot --port /dev/ttyUSB0 --from-linux sysrq --gadget ums
```

`uboot` says what it will send and asks first. `--yes` skips the question, and `--dry-run`
prints it and sends nothing. Programs on the board are not stopped, so anything they have not
saved is lost.

The kernel takes SysRq from its serial console only when SysRq is on and the kernel is built with
`CONFIG_MAGIC_SYSRQ_SERIAL`. Otherwise the `s` reaches whatever reads the console, a shell or a
login prompt, as ordinary input with no Enter. `uboot` then stops and sends nothing more. Without
that build option, the BREAK reaches it too. The reboot is `[UNVERIFIED]` against hardware.

### Starting a gadget

`--gadget` starts a USB gadget at the U-Boot prompt, which exposes the board's flash over USB.
It completes the RAM-boot that `db` starts, once `db` has put a full mainline U-Boot into DRAM
over USB. With `--gadget rockusb`, the board returns to `list` as a loader:

```sh
pyrographer uboot --port /dev/ttyUSB0 --gadget rockusb
```

```text
Hit any key to stop autoboot:  2
=>
At the prompt.
rockusb 0 mmc 0

Ran `rockusb 0 mmc 0`. The gadget is running, so the prompt does not return.
Run `pyrographer list` to find the board on USB.
```

A running gadget holds the console and never returns to the prompt. `uboot` therefore treats a
prompt that does not come back as success. If the prompt does come back, the command has
returned, for example on an unknown command or a missing device. `uboot` then reports what
U-Boot printed as the failure.

`--gadget ums` starts U-Boot's USB mass-storage gadget instead. The board's flash then appears in
`list --blocks` as a disk, and the [block-device verbs](block-devices.md) read and write it. On an
RK3576, `dd` read the whole eMMC through this gadget, past the 32 MiB point where rkbin's loader
returns constant fill.

Mainline U-Boot's rockusb gadget does not answer `K_FW_READ_FLASH_INFO`, so `info`, `partitions`
and `--partition` fail against it. A `dump` by LBA requests no flash information, so this
failure does not affect it. Whether that gadget reads past the 32 MiB point is `[UNVERIFIED]`.

`--gadget-dev` names the block device the gadget exposes, and defaults to `mmc:0`. If the gadget
is not on USB controller 0, use the form `<controller>:<interface>:<index>`.

### Overriding the boot order

`--boot-from` sets what the board boots from, for one boot:

```sh
pyrographer uboot --port /dev/ttyUSB0 --boot-from mmc0
```

```text

This will change what the board on /dev/ttyUSB0 boots from, for one boot.

  boots from now   mmc1 mmc0 usb0 pxe dhcp
  would boot from  mmc0

Note: the change is not saved. U-Boot keeps its environment in RAM until
`saveenv` writes it to storage, and the override never sends `saveenv`. The
board's own boot order is untouched, and the next reset restores it. The
board boots immediately after the order is set.
Proceed? [y/N]
```

**The override is never saved.** pyrographer has no `saveenv` operation at all. The board's own
boot order is untouched in every case, and the next reset restores it.

To build the plan, `uboot` asks the board: it runs `printenv boot_targets` and shows the answer
beside the new order. `--dry-run` asks that question and stops.

The confirmation is a plain yes, not a typed coordinate, because an override has no second board
and destroys nothing.

### Running one command

`--cmd` types one command at the prompt and prints U-Boot's response:

```sh
pyrographer uboot --port /dev/ttyUSB0 --cmd 'mmc info'
```

```text
Device: mmc@2a330000
Manufacturer ID: 15
Capacity: 58.2 GiB
```

**`--cmd` is ungated.** U-Boot runs exactly what you type, `saveenv` included, with no plan and
no confirmation. A `saveenv` writes U-Boot's environment to the board's storage. `--cmd`, `term`
and `fastboot cmd` are the commands in pyrographer that work this way, and the help text of each
says so.

`--prompt` names the prompt of a board whose prompt is not `=> `, such as `U-Boot> `, or whatever
`CONFIG_SYS_PROMPT` was built with. The trailing space is part of the prompt. pyrographer keeps
no catalog of board prompts, so give the one the transcript shows.

### Reading RAM back over the console

`--capture` copies a range of the board's RAM to a file, with nothing but the console:

```sh
pyrographer uboot --port /dev/ttyUSB0 --capture 0x40400000 --length 0x410e1 --out captured.bin
```

```text
Reading 260.22 KiB of RAM from 0x40400000 with md.b. The bytes go to the file, and none are shown.
Read 260.22 KiB in 1.7s.
Wrote captured.bin: 260.22 KiB of RAM from 0x40400000.
Every chunk agreed with the board's own crc32 of it.
SHA-256:      2ce12a53e34c096e820b2028575574c95df76b4cfe1b3143d415ff34f5e0102b
CRC-32:       3cfa2317, the value `crc32 0x40400000 0x410e1` prints on the board
```

The example is U-Boot in QEMU, whose console has no baud rate. A real UART at 115200 moves about
2.3 KiB a second, and a Realtek switch's console at 38400 moves 708 bytes a second. `--capture`
and `--length` are hexadecimal, as U-Boot reads them. While a capture runs, its progress line
shows the time left at the rate so far.

`uboot` reads the range 64 KiB at a time. It types `md.b` for each chunk and reads the hex back
into bytes, checking that every line's address follows the last. It then types `crc32` for the
same chunk and compares the board's answer with the CRC-32 of what arrived. On a board with no
`crc32`, it reads each chunk twice, and the two reads must agree. A chunk that disagrees is read
again, up to three more times.

The bytes go to `<file>.partial`, which is renamed to `<file>` only once the whole range has
arrived. A capture that stops leaves `<file>` as it was. An existing `<file>` is refused unless
`--force` is given. An existing `<file>.partial` is refused too, unless `--resume` continues it or
`--force` replaces it. None of the bytes are printed, because RAM can hold a board's secrets, and
an error names addresses rather than bytes. A `--wire-log` does record them.

`--resume` continues a capture that stopped, from the `<file>.partial` it left:

```sh
pyrographer uboot --port /dev/ttyUSB0 --capture 0x40400000 --length 0x410e1 --out captured.bin --resume
```

A capture writes each chunk only once it is checked, so `uboot` cuts the file back to its last
whole chunk. It then types `crc32` over the bytes the file keeps, and reads on only if the board's
answer matches them. The board vouches for those bytes. A file cut short partway through a write
is caught this way, and so is RAM that holds other bytes after a reset. A board with no `crc32`
cannot vouch for them, and `--resume` refuses there. With no `<file>.partial`, `--resume` starts at
the beginning, so a script can pass it every time.

`--capture` types `md.b` and `crc32`, which read RAM and write nothing. To capture a part of the
board's flash, load it into RAM first with `--cmd`, using the command the board's U-Boot has for
its flash. Read what that command prints before the capture. On some vendor loaders, a flash read
that meets a worn block rewrites the bad-block table. Some SoCs map their NOR flash into the
address space, and `--capture` reads it there with no command first. A Realtek RTL9300 maps its
32 MiB at `0xb4000000`.

`--capture-baud` runs the console faster for the capture, and puts it back at `--baud`
afterward:

```sh
pyrographer uboot --port /dev/ttyUSB0 --baud 38400 --capture 0x40400000 --length 0x410e1 --out captured.bin --capture-baud 115200
```

`uboot` types `setenv baudrate`, and U-Boot answers `## Switch baudrate to` the new rate. Once
the line falls quiet, `uboot` switches its own end and sends the carriage return U-Boot waits for.
U-Boot keeps the variable in RAM, and `uboot` sends no `saveenv`. A reset therefore brings the
board back at the rate its stored environment names. A board that refuses the rate says why, and
the capture does not start.

The board's `crc32` still checks every chunk, so a faster rate cannot let a damaged byte into the
file. The rate goes back whether the capture finished or failed. Before it switches back, `uboot`
sends one Ctrl-C, which stops an `md.b` that is still printing. If the console does not go back,
`uboot` says so, and a power cycle restores the board's own rate.

**Pressing Ctrl-C yourself ends `uboot` at once, before it can switch back.** The console then
stays at the capture's rate. Pass that rate as `--baud` to the next command, the one with
`--resume` included, or power-cycle the board.

`--capture-baud` is `[UNVERIFIED]` against hardware.

## The vendor flash behind a stock loader

`--device ecnt@<port>` names the vendor flash behind the stock loader of a Gemtek W1700K, an
Airoha AN7581 router. `info`, `dump`, `flash` and `verify` then work on it. They type the
loader's own `flash` command at its `ECNT> ` prompt:

```sh
pyrographer dump 16 8 dsd.bin --device ecnt@/dev/ttyUSB0
```

The loader names its flash only at power-on, so each command opens the board from a power-on.
Run the command, then power the board on. pyrographer sends nothing while the board boots, and
stops the countdown with one Ctrl-C. It refuses a board already at its prompt.

The open reads the boot banner and pins the part it names. Two parts are pinned. The W25N04LV is
pinned by a unit's own banner. The W25N04KV, the part most units carry, is pinned from public boot
logs `[COMMUNITY]`. It runs `help`, which must list `flash`, `crc32`, `md` and `loady`. It then
finds the vendor's two tables, the factory bad-block table and the remap table, with `flash read`
and `md.b`.

| | |
|---|---|
| Sector | One erase block: 256 KiB on a W25N04LV, where LBA 24 is byte 0x600000, and 128 KiB on a W25N04KV, where LBA 48 is |
| Last sector | The logical end: the blocks below the pool, less one for each factory-bad block |
| Partition table | None on the flash. The stock layout is in the kernel's command line |

Past the logical end, the loader's command reaches the chip itself, where the vendor keeps its
tables. A range that reaches past it is refused.

**A write goes one block at a time.** The block goes to the board's RAM, and the board's `crc32`
of it must equal the file's. A block that arrives wrong is sent again, three times at most.
Nothing on the flash changes until the two agree. Then `flash erase` and `flash write`, and `flash
read` into a second buffer for `crc32` again.

`--via` chooses how each block reaches the board's RAM:

| Route | How | A 256 KiB block |
|---|---|---|
| `console`, the default | `loady`, over the serial line | about 25 seconds for 256 KiB at 115200 baud |
| `pull` | the board's own `tftpboot`, from this machine | well under a second |

```sh
pyrographer flash 24 chainloader.itb --device ecnt@/dev/ttyUSB0 --via pull
```

The network route needs a cable to the board's network port, an address on the board's subnet,
and port 69. [Setting up a Linux machine for TFTP](../../guides/tftp-setup.md) prepares all three.

The board's address is the loader's own `ipaddr`, or the one `--board-ip` names for the session.
Before the plan, one 4 KiB load proves the route, and the plan names it. `serverip` changes for the
session only, and nothing is saved. A block whose load fails is stopped with Ctrl-C and sent again,
within its three attempts. The read-back is on the board either way, so the network shortens a write
and not a `dump`.

A short image is padded to its last block with `0xff`. A difference stops the write, and the
error names the first byte that differs.

`verify` compares on the board, by `crc32`, and brings no block back. `dump` brings each block
back with `md.b`, about two minutes a block at 115200 baud. A `dsd` dump holds the unit's MAC
addresses, its serial number and its stock credentials, so keep it as a secret.

**The vendor's layer can change its own tables during a read or a write.** A page with too many
bit flips makes it retire the block to its pool, and a failed program moves a block. pyrographer
stops at the first line that says so, sends nothing more, and refuses every command after it.
Take a physical backup before anything else reads or writes the flash.

`--soc` is refused, because the write is gated on the medium. It reads both tables again before
its first block, and refuses a table that changed since the plan. pyrographer types no
`saveenv` here.

The vendor flash is `[UNVERIFIED]` against hardware. Each line it reads is one that unit 1's
loader printed, and its tests run against a simulated loader.

## Typing at a serial console

`term` hands a board's serial console to you, as a terminal program such as tio or picocom does:

```sh
pyrographer term --port /dev/ttyUSB0
```

```text
Connected to /dev/ttyUSB0 at 115200 baud. Ctrl-] then q leaves, and Ctrl-] then ? lists the
other keys.
What you type goes to the board as you type it, Ctrl-C included. This is ungated: U-Boot runs
whatever it is sent, saveenv included, with no plan and no confirmation.
```

Keys go to the board as you press them, Ctrl-C and the arrow keys included. A boot menu is
therefore driven with the arrow keys and Enter. Enter sends a carriage return, which U-Boot and
StarFive's recovery agent read. `--enter lf` or `--enter crlf` sends another line ending.
`--baud` sets the rate, as for `console`.

**`term` is ungated**, as `--cmd` is. The board receives whatever you type.

Ctrl-] is the escape key. The key you press after it is a command to pyrographer, not a key for
the board:

| Key | What it does |
|---|---|
| `q` | Leaves the terminal |
| `b` | Holds the line in break for 250 ms |
| `d` | Raises or drops DTR |
| `r` | Raises or drops RTS |
| `s` | Sends the file `--send-xmodem` or `--send-ymodem` names |
| Ctrl-] | Sends one Ctrl-] to the board |
| `?` | Lists these keys |

Opening a port on Linux and macOS raises DTR and RTS. Most ESP32 and Arduino-style boards reset
when those lines move, so such a board resets when any program opens its port. `[COMMUNITY]` A
port with no control lines refuses `d` and `r` and says so, and the terminal stays open.

`term` reads your keys from a terminal. A script drives a prompt with `uboot --cmd` instead.

### Sending a file

To send a file to U-Boot, name it when you start `term`. Type the receiver's command at the
prompt, then press Ctrl-] and then `s`:

```sh
pyrographer term --port /dev/ttyUSB0 --send-xmodem payload.bin
```

```text
=> loadx
## Ready for binary (xmodem) download to 0x40200000 at 115200 bps...
C
[pyrographer: waiting for the receiver to ask for payload.bin by XMODEM. U-Boot's loadx at the prompt starts one]
[pyrographer: sent 3000 of 3000 bytes, 100%]

[pyrographer: sent payload.bin, 3000 bytes, by XMODEM]
## Total Size      = 0x00000bb8 = 3000 Bytes
## Start Addr      = 0x40200000
```

`loadx` receives by XMODEM and `loady` by YMODEM. `term` sends nothing until the receiver asks for
the file. A receiver asks with a `C`, or with a `NAK` when it is an older receiver that wants
XMODEM's original checksum. A `C` at the start of a line of text is not taken for a request,
because the rest of the line follows it. YMODEM has no checksum mode, so a YMODEM send to a
receiver that asks with a `NAK` is refused.

When no receiver asks within about 30 seconds of quiet, the send is refused, and the refusal
names the command to type. The file is read when you press the key, so a file rebuilt since
`term` started goes as it is now. A file can be at most 64 MiB. `--verbose` prints each block of
the transfer and the receiver's answer to it.

The same key sends a file to a Linux shell on the line. Type `rx <file>` there for XMODEM, or
`rb` for YMODEM, and then send. XMODEM carries no length, so `rx` writes the file padded to a
whole 128-byte block. `rb` writes it at its own length. Both wait one second before they accept
the end of a file, and `term` waits three for that answer before it sends the end again.

**Warning:** `loadx` and `loady` write to flash when the address they load to is inside a NOR
flash map. A U-Boot built with NOR flash support writes each block to the flash as it arrives
`[DOC]`. `term` sends the file to whatever address the command names, and makes no check of it.
On a board whose flash is mapped into memory, name an address in RAM.

### Timestamps and hex

`--timestamps` starts each line with the time it arrived, in seconds since the port opened:

```text
[     0.912] U-Boot 2026.10 (Oct 11 2026 - 15:44:25 -0400)
```

`--hex` shows every byte each way in hex and ASCII, as [the wire log](#seeing-the-wire) lays it
out, in place of the text. `--wire-log` writes the same to a file, alongside the text.

### A lost port

When the port goes away, for example when its adapter is unplugged, `term` waits for it to come
back, then carries on:

```text
[pyrographer: the port is gone. Waiting for /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_A50285BI-if00-port0 to come back. Ctrl-] then q leaves]
```

On Linux, `term` waits under the adapter's name in `/dev/serial/by-id/`. That name follows the
adapter, so an adapter that comes back as `/dev/ttyUSB1` is still found. Ctrl-] then `q` leaves
while it waits.

### Your terminal

On Linux and macOS, `term` switches your terminal to raw mode, so each key goes to the board as
you press it. It switches the terminal back as it leaves, after a crash too. A signal that kills
`term` leaves the terminal raw, and `stty sane` restores it.

On Windows, `term` reads a line at a time, and Enter sends it. A line that starts with Ctrl-] is
a command there: Ctrl-] `q` leaves. The window is the full terminal on Windows. `term` on
Windows is `[UNVERIFIED]`.

When `uartboot` or `uboot --cmd` leaves a board at its prompt, its last line names the `term`
command for the same port.

`term` has run against mainline U-Boot in QEMU, through a pseudo-terminal, and these held:

- A boot menu closed with Ctrl-C, and commands typed at the prompt ran.
- A file sent by `loadx`, and one sent by `loady`, arrived whole. U-Boot's CRC-32 of each matched
  the file's.
- With QEMU stopped, `term` waited for the port, and Ctrl-] then `q` left.

The U-Boot bench under `bench/` in the repository repeats the menu, the `loady` file and the
leaving on every run. The modem bench there sends a file to lrzsz's `rx` and `rb`, and each
arrived whole.

On hardware, `term` has carried the keys that stop the countdown of a Realtek RTL9300 switch's
U-Boot, at 38400 baud, and kept a wire log. A file send is `[UNVERIFIED]` against hardware.

The window has the same console flow, and a terminal of its own, as
[The serial console](../gui.md#the-serial-console) describes.
