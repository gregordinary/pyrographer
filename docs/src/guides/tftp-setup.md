# Setting up a Linux machine for TFTP

A board that moves a file by TFTP talks to fixed addresses, over its own network port. This guide
prepares a Linux machine for that in three parts. The port wired to the board gets an address on
the board's subnet. The firewall admits the board's traffic on that port. Then pyrographer gets
the privilege to listen on UDP port 69.

Each TFTP command needs some of the three:

| Command | Address | Firewall rule | Port 69 |
|---|---|---|---|
| `tftp push` | Yes | Yes | No |
| `tftp serve` and `tftp receive` | Yes | Yes | Yes |
| [`flash --via pull`](../reference/cli/serial.md#the-vendor-flash-behind-a-stock-loader) on a W1700K, and the window's *Route* | Yes | Yes | Yes |

[TFTP](../reference/cli/tftp.md) describes each command.

Nothing in this guide writes to a board. It changes this machine's network settings, and
[Taking the setup down](#taking-the-setup-down) reverses each change. The guide covers Linux. On
Windows and macOS, listening on port 69 is `[UNVERIFIED]`.

The examples put the board at 192.168.1.1, and this machine at 192.168.1.254, on a /24 subnet. Use
the addresses your board expects instead.

## Requirements

Have these before you start:

- A wired network port for the board. A USB Ethernet adapter kept for boards works, and keeps the
  board off the network this machine already uses.
- The board's address, and the address it expects this machine at. At a U-Boot prompt,
  `printenv ipaddr serverip` prints both.
- `sudo` on this machine
- pyrographer, installed as [Installing](../getting-started/installing.md) describes

## Finding the port

List the network ports, plug the adapter in, and list them again:

```sh
ip -br link
```

The port wired to the board is the one the second list adds. A USB adapter's name often begins
with `enx`. A port built into the machine is in both lists, under a name such as `enp3s0`.

Put the port's name in a variable, so the commands below paste as they are. Run the rest of this
guide in the same terminal:

```sh
IF=enx00e04c680001
```

## Giving the port an address

NetworkManager configures a port it manages each time a link appears on it, and a board's link
appears again each time the board restarts. So where NetworkManager runs, take the port out of its
hands for the session:

```sh
sudo nmcli device set "$IF" managed no
```

`nmcli device status` then lists the port as `unmanaged`. On a machine without NetworkManager,
skip that command. Then bring the port up, and give it the address:

```sh
sudo ip link set "$IF" up
sudo ip addr add 192.168.1.254/24 dev "$IF"
```

The address lasts until the adapter is unplugged or this machine restarts.

Ask which port a datagram to the board leaves by:

```sh
ip route get 192.168.1.1
```

```text
192.168.1.1 dev enx00e04c680001 src 192.168.1.254 uid 1000
    cache
```

That output proves that a datagram to the board leaves by the port wired to it, from the address
the board expects. If the output names another port, this machine has a second way onto the same
subnet. A home network that uses 192.168.1.0/24 over Wi-Fi is the usual one. Turn Wi-Fi off for
the transfer:

```sh
nmcli radio wifi off
```

## Opening the firewall

A firewall on this machine drops the board's traffic until a rule admits it. Ask whether ufw is
active:

```sh
sudo ufw status
```

If it prints `Status: active`, admit UDP from the board's subnet on the port wired to the board:

```sh
sudo ufw allow in on "$IF" from 192.168.1.0/24 proto udp
```

The rule admits no traffic from another port or another subnet. On a machine whose firewall is
firewalld or nftables, admit the same traffic there. A machine with no firewall running needs no
rule.

**A rule for port 69 alone does not admit what `tftp push` needs.** A board's TFTP server answers
from a new port, so that rule lets the push's request out and drops every answer. The push then
reports that nothing answered. `tftp serve` and `tftp receive` work with either rule. A test
between two network namespaces, one standing in for the board, shows this with ufw 0.36.2.

## Granting port 69

`tftp serve` and `tftp receive` listen on UDP port 69. Linux lets a program listen on a port below
1024 only with a privilege. Three grants supply it, and they differ in reach and in how long they
last:

| Grant | What it reaches | How long it lasts |
|---|---|---|
| The capability | The one file it is granted to, for anyone who runs that file | Until the file is replaced, as every install replaces it |
| The sysctl | Every program on this machine, on ports 69-1023 | Until this machine restarts, or always with a file in `/etc/sysctl.d` |
| `sudo` | One run of the command-line tool | That run |

Grant the capability. It gives one file one privilege, where the sysctl reaches every program and
`sudo` runs all of pyrographer as root.

### The capability

Grant it to the command-line tool:

```sh
sudo setcap cap_net_bind_service=+ep "$(command -v pyrographer)"
```

The window listens on port 69 for a W1700K's network route. Grant it the capability too:

```sh
sudo setcap cap_net_bind_service=+ep "$(command -v pyrographer-gui)"
```

An install replaces the file, and the new file carries no capability. Run `setcap` again after each
`cargo install`.

### The sysctl

Let every program listen from port 69 up:

```sh
sudo sysctl net.ipv4.ip_unprivileged_port_start=69
```

The setting lasts until this machine restarts. To keep it across restarts, write it to a file:

```sh
echo 'net.ipv4.ip_unprivileged_port_start = 69' | sudo tee /etc/sysctl.d/60-pyrographer.conf
```

### sudo

Run the command-line tool under `sudo`, by its full path:

```sh
sudo "$(command -v pyrographer)" tftp serve recovery.itb --bind 192.168.1.254
```

Debian, Ubuntu and Fedora give `sudo` a search path without `~/.cargo/bin`. There, a bare `sudo
pyrographer` fails with `command not found`. A file that `tftp receive` writes under `sudo` belongs
to root. Give the window the capability rather than `sudo`. Under `sudo`, every part of the window
runs as root.

## Checking the setup

A dry run of `tftp serve` binds the port, prints its plan and stops. Any file will do:

```sh
pyrographer tftp serve recovery.itb --bind 192.168.1.254 --dry-run
```

With the `sudo` grant, run it under `sudo` as the section above does. The plan ends:

```text
Dry run: the port was bound to check it, and nothing was served.
```

That line proves that this machine has the address, and that pyrographer can listen on port 69
there. A dry run sends nothing, so the first transfer is what proves the cable and the firewall.

**`needs a privilege this program does not have`.** The grant has not reached the file that ran.
A capability stays with the file it was granted to, so check which file `command -v pyrographer`
names. If that file has the capability and is still refused, ask how its filesystem is mounted:

```sh
findmnt -no OPTIONS --target "$(command -v pyrographer)"
```

If the options include `nosuid`, Linux ignores file capabilities there. Use the sysctl instead.

**`this machine does not have the address`.** The port has lost the address, or never had it. An
adapter that was unplugged comes back without it. `ip -br addr show "$IF"` lists the port's
addresses. Give the address again as [Giving the port an address](#giving-the-port-an-address)
does.

**`is already in use by another program`.** Another program on this machine listens on port 69,
such as tftpd-hpa or dnsmasq. Name it:

```sh
sudo ss -ulpn 'sport = :69'
```

Stop that program while pyrographer listens.

## Taking the setup down

An unplug or a restart removes the address. The firewall rule stays until it is deleted. To
reverse each change now:

```sh
sudo ip addr del 192.168.1.254/24 dev "$IF"
sudo nmcli device set "$IF" managed yes                            # where NetworkManager runs
sudo ufw delete allow in on "$IF" from 192.168.1.0/24 proto udp    # where ufw was active
nmcli radio wifi on                                                # where Wi-Fi was turned off
```

The capability can stay, because it reaches only the file it was granted to. To remove it sooner:

```sh
sudo setcap -r "$(command -v pyrographer)"
```

To take back the sysctl:

```sh
sudo sysctl net.ipv4.ip_unprivileged_port_start=1024
sudo rm /etc/sysctl.d/60-pyrographer.conf
```
