# TFTP

Three commands move a file over a board's network port with TFTP. `tftp push` sends a file to a
board's TFTP server. `tftp serve` serves one file to a board that asks for it, and `tftp receive`
takes one file a board writes. A board uses one of these directions, and which one depends on
what it runs:

| The board runs | It | Command |
|---|---|---|
| U-Boot's `tftpsrv`, or a recovery mode that waits to be sent an image | takes a write request | `tftp push` |
| U-Boot's `tftpboot`, or a recovery mode that fetches a fixed file name | asks to read a file | `tftp serve` |
| U-Boot's `tftpput` | asks to write a file | `tftp receive` |

These commands, and every result on this page, are `[UNVERIFIED]` against hardware. They run
against mainline U-Boot 2026.10 in QEMU on every run of the bench under `bench/`, in all three
directions and through U-Boot's prompt. Every transfer there is checked with U-Boot's own `crc32`.

## The network

A board in a recovery mode talks to fixed addresses. This machine therefore needs an address on
the board's subnet, on the port wired to the board. A board's default address is often the address
of a home router too. Wire the board to a port of its own, or use a direct cable.
[Setting up a Linux machine for TFTP](../../guides/tftp-setup.md) gives that port its address,
admits the board through the firewall, and grants port 69.

A push names the address this machine faces the board from, before anything is sent. A plan that
shows an address on another network means the board is not reachable from this machine as it is
set up.

On macOS, a USB network adapter can lose its address when its link goes down, as it does while a
directly cabled board restarts `[COMMUNITY]`. A serve started before the board restarts then
listens on an address that has gone. If a serve hears nothing after the board restarts, start it
again once the link is back.

## A damaged U-Boot image is refused

A U-Boot legacy image, a uImage, carries a CRC-32 of its header and one of its data. A board that
writes what it receives checks neither. So `tftp push` and `tftp serve` read a uImage before they
send it, and refuse one that its own checksums say is damaged:

```text
error: invalid request: the file is a U-Boot legacy image named "OpenWrt kernel" whose data fails the CRC-32 its header records: the header says 5b721d06, and the data's is 3ad6fdb7. The image is damaged. Check the file, or download it again.
```

A uImage that ends before the data its header records is refused as cut short. A file can run on
past that data, as an image with a root filesystem after its kernel does. Only the data the
header records is checked. Any other file is sent as it is.

## Pushing through a U-Boot prompt

Name the serial port U-Boot's console is on:

```sh
pyrographer tftp push openwrt.itb --port /dev/ttyUSB0
```

`tftp push` stops autoboot as `uboot` does, with Ctrl-C and nothing else until the prompt. It
types `tftpsrv`, sends the file to the address `tftpsrv` says it listens on, and waits for U-Boot
to report how many bytes it took. Then it runs `crc32` over the load address and that length,
and compares U-Boot's checksum with the file's:

```text
Loaded openwrt.itb into the board's RAM at 0x40200000: 3.00 MiB in 512-byte blocks in
lock-step. U-Boot's crc32 agrees with the file's, bae51297.
Nothing was written to the board's storage.
```

The file goes to RAM only, so the command asks for no confirmation. `tftpsrv` agrees to no
option, so a push to it always runs at 512-byte blocks, one at a time.

| Option | What it does |
|---|---|
| `--to <address>` | Sets U-Boot's `ipaddr` to this address for this session, where it differs. Nothing is saved. Without it, the push goes to U-Boot's own `ipaddr`. |
| `--addr <hex>` | Where U-Boot loads the file. The default is U-Boot's `loadaddr`. |
| `--as <name>` | The name U-Boot is told. The default is the file's own name. |
| `--baud`, `--prompt`, `--reads`, `--interrupt-at`, `--interrupt`, `--wire-log` | As for `uboot`. The wire log holds the console, not the network. |

A load whose checksum disagrees with the file is refused:

```text
error: the board's RAM at 0x40200000 has a CRC-32 of deadbeef over 3150049 bytes, and the
file's is bae51297
```

A push that fails leaves `tftpsrv` listening, so `tftp push` sends Ctrl-C to return the board to
its prompt before it reports the failure. A U-Boot built without `tftpsrv` returns to its prompt
at once, and the error quotes what it said.

## Pushing to a recovery mode

Name the board's server:

```sh
pyrographer tftp push openwrt.bin --to 192.168.1.1
```

With no console, a push reaches somebody's recovery mode, which can write what it receives to
flash. The command prints a plan and asks first:

```text
This will send a file by TFTP to the server at 192.168.1.1:69.

  file   openwrt.bin, 3.00 MiB
  name   "openwrt.bin", the name the server is told
  from   192.168.1.254, the address this machine faces 192.168.1.1 from
  asks   once a second, for up to 30 seconds, until the server answers

Warning: TFTP carries no checksum the board checks, and with no console nothing can ask the
board what it received. A completed transfer says the board took every block, not what it did
with them.
A board in a recovery mode can write what it receives to its flash.
Leave the board powered until it reports a result or restarts on its own. A board can keep
writing its flash for minutes after the transfer ends, and a power cut then can leave it unable
to boot.
Proceed? [y/N]
```

The last sentence is printed again when the transfer ends, because that is when it matters. A
recovery mode can write its flash long after the last block arrives. A power cut in that window
can leave the board unable to boot `[COMMUNITY]`.

The push asks once a second until the server answers, so you can start it before the board's
server starts. It asks for 1468-byte blocks, and uses whatever the server agrees to.

| Option | What it does |
|---|---|
| `--to <address>[:<port>]` | The board's server. The port is 69 unless you name one. |
| `--wait <seconds>` | How long to keep asking. The default is 30. |
| `--as <name>` | The name the server is told. |
| `--yes` | Confirm without asking. |
| `--dry-run` | Print the plan and stop. |

A server that never answers ends the push:

```text
error: nothing answered from 192.168.1.1:69 within 30s
```

A host firewall that admits only port 69 ends a push the same way. The board's server answers
from a new port, and the firewall drops the answer.
[Opening the firewall](../../guides/tftp-setup.md#opening-the-firewall) gives the rule that admits it.

## Serving a file a board pulls

Name the file, and the address the board expects its server at:

```sh
pyrographer tftp serve recovery.itb --bind 192.168.1.254
```

A board in a recovery mode can write what it fetches. So `tftp serve` prints a plan and asks
first, as a push with no console does, and says the same about leaving the board powered. It binds the port before the plan, so a port it cannot
bind is refused before you agree to anything.

`tftp serve` serves one name, the file's own unless `--as` names another. It prints every request
it hears, and refuses every other name. The name a board asks for is often what a failed recovery
most needs to show:

```text
  192.168.1.1:1575 asks to read "wrong.bin"
  refused 192.168.1.1:1575's request for "wrong.bin": this server serves "recovery.itb" and
  nothing else
```

One complete transfer ends the serve. A transfer that fails partway is reported, and the server
keeps listening, because a board in a recovery loop asks again. U-Boot's `tftpboot` asks for a
window of blocks when its `tftpwindowsize` is above 1, and the server agrees to up to 64:

```text
Served "recovery.itb" to 192.168.1.1:1625: 3.00 MiB in 1468-byte blocks in windows of 16.
```

Some boards ask for a name nobody chose. U-Boot's `tftpboot` with no file name asks for one made
from its own address, `C0A80101.img` for 192.168.1.1. A ZTE MF286D asks for a different name on
each boot `[COMMUNITY]`. `--any-name` serves the file under whatever name a board reads, and
still prints each name. Every client that reads from the port then gets the file, and the plan
says so. A write is still refused.

Some boards report their result in a datagram of their own once they have written what they
fetched. A ZTE MF286D sends `OK:zte blank download is done` to port 69 `[COMMUNITY]`. `--linger
<seconds>` keeps listening that long after the transfer, and prints any datagram that is not TFTP
with its text, its control bytes escaped. It refuses every request in that time, because one
complete transfer still ends the serve. The message is printed, not judged:

```text
  the file is served. Listening for up to 60 seconds more, for a message from the board, and serving nothing
  192.168.1.1:1026 sent 29 bytes that are not TFTP: "OK:zte blank download is done"
```

| Option | What it does |
|---|---|
| `--bind <address>[:<port>]` | Where to listen. The default is every address on port 69. |
| `--as <name>` | The name the board asks for. |
| `--any-name` | Serve the file under whatever name a board reads. |
| `--linger <seconds>` | Listen this long after the transfer, and print any datagram that is not TFTP. |
| `--yes` | Confirm without asking. |
| `--dry-run` | Bind the port, print the plan, and stop. |

## Serving through a U-Boot prompt

Name the serial port U-Boot's console is on, as a push through the prompt does:

```sh
pyrographer tftp serve openwrt.itb --port /dev/ttyUSB0
```

`tftp serve` binds port 69 first, so a missing privilege is refused before anything is typed. It
stops autoboot, and sets U-Boot's `serverip` for this session to the address this machine faces the
board from. Then it types `tftpboot`, serves the file U-Boot asks for, and checks what landed with
U-Boot's `crc32`, as a push does:

```text
Loaded openwrt.itb into the board's RAM at 0x40400000: 3.00 MiB in 1468-byte blocks in windows
of 16. U-Boot's crc32 agrees with the file's, bae51297.
Nothing was written to the board's storage. U-Boot's serverip is 192.168.1.254 for this session,
and nothing was saved.
```

This is the direction for a U-Boot built without `tftpsrv`, which is the common build. The file
goes to RAM only, so the command asks for no confirmation. A request for any other name is refused
and printed.

| Option | What it does |
|---|---|
| `--to <address>` | Sets U-Boot's `ipaddr` to this address for this session, where it differs. Without it, U-Boot's own `ipaddr` is used, and a U-Boot with none is refused. |
| `--addr <hex>` | Where U-Boot loads the file. The default is U-Boot's `loadaddr`. |
| `--bind <address>` | Where to listen. U-Boot asks port 69. With the default, every address, `serverip` is set to the one that faces the board. |
| `--as <name>` | The name U-Boot is told to fetch. |
| `--baud`, `--prompt`, `--reads`, `--interrupt-at`, `--interrupt`, `--wire-log` | As for `uboot`. |

A board that never asks within about twenty seconds is stopped with Ctrl-C, which ends its
`tftpboot`, and the error names where this machine listened:

```text
error: no board asked 192.168.1.254:69 for "openwrt.itb" within 20s
```

Three causes look alike from this end:

- No cable in the board's network port
- No address on the board's subnet, on the port wired to the board
- A firewall that drops the request

A machine whose Wi-Fi is on the same subnet as the board can send its replies out the wrong port.
Take that port off the subnet for the transfer.

## Receiving a file a board writes

Name the output file, and the name the board writes:

```sh
pyrographer tftp receive factory.bin --name factory.bin --bind 192.168.1.254
```

Then at U-Boot's prompt, write the range with `tftpput`:

```text
=> tftpput 0x40400000 3010e1 factory.bin
```

`tftp receive` takes the first write of its name, and refuses every other request. It refuses to
overwrite an existing file unless you pass `--force`. Once the last block is in, it waits for
U-Boot's own timeout before it returns, in case U-Boot did not hear the last acknowledgment.

A write can hold at most 4 GiB. U-Boot states the file's size as it asks, and a larger write is
refused before its first block. A write that states no size is stopped before the block that would
pass the limit. `--max-size` sets another limit, such as `--max-size 8G`.

The file lands as a `dump` does. The transfer is written to `<file>.partial`, which is renamed to
`<file>` only once the transfer has ended whole. A transfer that fails leaves what arrived under
the `.partial` name, and `<file>` as it was. `tftp receive` prints the received file's CRC-32 and
SHA-256.

To have it checked, name the checksum the file must have. U-Boot's `crc32` over the same range
gives one before the upload starts:

```text
=> crc32 0x40400000 3010e1
crc32 for 40400000 ... 407010e0 ==> bae51297
```

```sh
pyrographer tftp receive factory.bin --name factory.bin --bind 192.168.1.254 --crc32 bae51297
```

A received file whose CRC-32 is not the one `--crc32` names is refused. It stays as
`<file>.partial`, and the error gives both values. `--sha256` holds the file to a SHA-256 the same
way. A board's own `crc32` is checked against what the board holds, so a `--crc32` from it closes
the transfer at both ends.

## Port 69

`tftp serve` and `tftp receive` listen on port 69, which needs privilege on Linux. Without it,
the bind is refused, and the remedy names this program's own path:

```text
error: binding UDP port 69 on 192.168.1.254 needs a privilege this program does not have

hint: on Linux, a port below 1024 needs root or the CAP_NET_BIND_SERVICE capability. Grant the
capability to this program. An install replaces the file, so grant it again after each one:

    sudo setcap cap_net_bind_service=+ep /usr/local/bin/pyrographer
```

The hint also names the sysctl that lets every program bind from port 69 up.
[Granting port 69](../../guides/tftp-setup.md#granting-port-69) compares the grants. A push needs
no privilege, because the board listens and this machine sends from any port. On Windows and macOS,
listening on port 69 is `[UNVERIFIED]`.

An address this machine does not have is refused, and the error names it. So is a port another
program holds, such as a TFTP server already running here.

## What a transfer checks

TFTP carries only UDP's optional checksum, and U-Boot checks nothing it receives. Every command
prints the CRC-32 of what it carried. Through a U-Boot prompt, `tftp push` compares it with
U-Boot's `crc32` itself. With no console, nothing can, so the plan says the transfer is not read
back.

`--verbose` prints each step of a transfer, from the request to the last acknowledgment. A silence
that sent a window again shows too:

```text
  sent the write request to 192.168.1.1:69
  192.168.1.1:1352 agreed to 512-byte blocks, in lock-step
  sent block 1
  acknowledged through block 1
```
