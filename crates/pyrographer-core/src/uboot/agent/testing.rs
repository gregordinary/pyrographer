//! The stock loader of a Gemtek W1700K, simulated, for running the agent with no
//! board.
//!
//! [`EcntBoard`] answers what it is sent, as the loader on unit 1 did on 2026-12-04.
//! It holds its own RAM, an environment and the flash of a W25N04LV or a W25N04KV,
//! and it receives YMODEM. A [`ScriptedSerial`] drives it through
//! [`ScriptedSerial::far_end`]. Its network port answers through
//! [`EcntBoard::network`], which a [`ScriptedNetwork::far_end`] drives: `tftpboot`
//! asks the host for a file there, as U-Boot's TFTP client does. The agent's tests
//! run through it, and so can the window's.
//!
//! It is public behind the `testing` feature, which is off in every shipped build.
//!
//! What it prints comes from unit 1's captures where they hold the line. The
//! W25N04KV's banner comes from public boot logs. The rest comes from U-Boot's
//! source:
//!
//! - `loady`
//! - `tftpboot`
//! - `printenv`
//! - Ctrl-C at the prompt
//!
//! [`ScriptedSerial`]: crate::transport::testing::ScriptedSerial
//! [`ScriptedSerial::far_end`]: crate::transport::testing::ScriptedSerial::far_end
//! [`ScriptedNetwork::far_end`]: crate::transport::testing::ScriptedNetwork::far_end

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::codec::crc::crc32;
use crate::codec::tftp::{self as codec, Options, Packet};
use crate::codec::xmodem;
use crate::transport::testing::{FarEnd, NetFarEnd, delivers_to};
use crate::{Error, Result};

/// A NAND part the simulated board can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chip {
    /// The name the banner prints.
    pub name: &'static str,
    /// The erase block.
    pub block: u64,
    /// The page.
    pub page: u64,
    /// How many blocks the chip has.
    pub blocks: u64,
    /// How many blocks the pool takes, as the banner says.
    pub pool: u64,
    /// The banner's version line.
    pub version: &'static str,
}

impl Chip {
    /// The block the factory bad-block table is in: the first of the pool.
    pub fn rawb_block(&self) -> u64 {
        self.blocks - self.pool
    }

    /// The block the remap table is in: the last.
    pub fn bmt_block(&self) -> u64 {
        self.blocks - 1
    }
}

/// Unit 1's part.
pub const W25N04LV: Chip = Chip {
    name: "_SPI_NAND_DEVICE_ID_W25N04L",
    block: 0x4_0000,
    page: 0x1000,
    blocks: 2048,
    pool: 163,
    version: "U-Boot 2014.04-rc1 (May 07 2026 - 04:11:46) AXON 2.5",
};

/// The part most units carry, as public boot logs print it.
pub const W25N04KV: Chip = Chip {
    name: "_SPI_NAND_DEVICE_ID_W25N04K",
    block: 0x2_0000,
    page: 0x800,
    blocks: 4096,
    pool: 250,
    version: "U-Boot 2014.04-rc1 (Jun 12 2024 - 08:14:34) AXON 2.0",
};

/// Unit 1's erase block.
pub const BLOCK: u64 = W25N04LV.block;

/// Unit 1's page.
pub const PAGE: u64 = W25N04LV.page;

/// How many blocks unit 1's chip has.
pub const BLOCKS: u64 = W25N04LV.blocks;

/// How many blocks unit 1's pool takes, as its banner says.
pub const POOL: u64 = W25N04LV.pool;

/// The board's `loadaddr`, as unit 1's environment says.
pub const LOADADDR: u64 = 0x8180_0000;

/// How much RAM from [`LOADADDR`] the simulated board has.
const RAM_LEN: u64 = 0x20_0000;

/// The block unit 1's factory bad-block table is in.
pub const RAWB_BLOCK: u64 = BLOCKS - POOL;

/// The block unit 1's remap table is in.
pub const BMT_BLOCK: u64 = BLOCKS - 1;

/// The board's address, as the stock loader's environment gives it on unit 1.
pub const BOARD_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1));

/// The address the host has on the board's subnet, and faces the board from.
pub const HOST_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 0, 10));

/// What unit 1's loader printed before its banner, cut short.
const BOOT_ROM: &str = "AN7581DRAMC V0.8\r\npkg_type is BGA1\r\nDRAM FLOW DONE!!!\r\n";

/// How the board comes up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot {
    /// Powered on when the host first reads: a boot log, the banner, a countdown.
    PowerOn,
    /// Powered on after this many quiet reads.
    PowerOnAfter(u32),
    /// Already at its prompt, which prints nothing until a key arrives.
    AtPrompt,
    /// A boot log with no banner naming the flash.
    NoBanner,
}

/// What the simulated board gets wrong, when a test asks.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// How many lines lose a byte of their first burst before the board reads them.
    pub lose_from_burst: u32,
    /// A block whose read meets a worn page, which the vendor layer retires.
    pub worn_block: Option<u64>,
    /// A flash offset a write programs one bit wrong.
    pub bad_program: Option<u64>,
    /// A flash offset whose block's write fails, with the vendor's `write fail at
    /// page` line, after the block was erased.
    pub failed_program: Option<u64>,
    /// How many `loady` transfers land with one byte wrong.
    pub garbled_loads: u32,
    /// A command `help` does not list.
    pub missing_command: Option<&'static str>,
    /// The chip the banner names in place of the board's own.
    pub chip: Option<&'static str>,
    /// How many `tftpboot`s send no request, as a port with no cable sends none.
    pub unasked_pulls: u32,
    /// How many `tftpboot` transfers land with one byte wrong.
    pub garbled_pulls: u32,
    /// Whether binding a port below 1024 is refused, as it is without privilege.
    pub privileged_ports: bool,
}

/// Where the simulated board is.
#[derive(Debug)]
enum State {
    /// Not powered on yet, for this many more quiet reads.
    Off(u32),
    /// Printing its boot log, before the banner. A key now hangs it, as unit 1's
    /// loader hung twice.
    Booting,
    /// Counting down, for this many more quiet reads.
    Countdown(u32),
    /// At the prompt.
    Prompt,
    /// Receiving a file by YMODEM.
    Receiving(Receive),
    /// Running `tftpboot`, until the transfer ends or Ctrl-C stops it.
    Pulling,
    /// Booted past its countdown, and no longer listening.
    Booted,
    /// Hung by a key during its boot.
    Hung,
}

/// A YMODEM transfer in progress.
#[derive(Debug)]
struct Receive {
    address: u64,
    size: Option<usize>,
    data: Vec<u8>,
    ended: bool,
}

/// A `tftpboot` in progress: U-Boot's TFTP client.
#[derive(Debug)]
struct Client {
    address: u64,
    port: u16,
    server: Option<SocketAddr>,
    block_size: usize,
    next: u16,
    data: Vec<u8>,
}

/// The simulated board's state, behind the handle.
struct Board {
    chip: Chip,
    state: State,
    boot: Boot,
    out: VecDeque<u8>,
    line: Vec<u8>,
    blocks: HashMap<u64, Vec<u8>>,
    ram: Vec<u8>,
    env: BTreeMap<String, String>,
    commands: Vec<String>,
    faults: Faults,
    /// Datagrams the board sent the host: where to, where from, and the bytes.
    to_host: VecDeque<(SocketAddr, SocketAddr, Vec<u8>)>,
    client: Option<Client>,
    board_ports: u16,
    host_ports: u16,
}

/// The stock loader of a Gemtek W1700K, simulated.
///
/// It is a handle. A clone stays with the test while another drives the line, so
/// the test reads the flash and the commands afterward.
#[derive(Clone)]
pub struct EcntBoard(Arc<Mutex<Board>>);

impl EcntBoard {
    /// Unit 1 at power-on: a W25N04LV with one factory-bad block, 1024, and nothing
    /// remapped.
    pub fn unit1() -> Self {
        Self::carrying(W25N04LV, &[1024])
    }

    /// A unit with a W25N04KV at power-on, with no factory-bad block and nothing
    /// remapped.
    pub fn w25n04kv() -> Self {
        Self::carrying(W25N04KV, &[])
    }

    fn carrying(chip: Chip, bad: &[u16]) -> Self {
        let env = [
            ("loadaddr", format!("{LOADADDR:#x}")),
            ("ipaddr", BOARD_IP.to_string()),
            ("serverip", "192.168.0.205".to_string()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
        let mut board = Board {
            chip,
            state: State::Off(0),
            boot: Boot::PowerOn,
            out: VecDeque::new(),
            line: Vec::new(),
            blocks: HashMap::new(),
            ram: vec![0; RAM_LEN as usize],
            env,
            commands: Vec::new(),
            faults: Faults::default(),
            to_host: VecDeque::new(),
            client: None,
            board_ports: 1600,
            host_ports: 50_000,
        };
        board.set_rawb(bad);
        board.set_bmt(&[]);
        Self(Arc::new(Mutex::new(board)))
    }

    /// The board's network port, for a [`ScriptedNetwork::far_end`] to drive.
    ///
    /// [`ScriptedNetwork::far_end`]: crate::transport::testing::ScriptedNetwork::far_end
    pub fn network(&self) -> BoardNetwork {
        BoardNetwork(self.0.clone())
    }

    /// The variable `name` in the board's environment, as it stands now.
    pub fn env(&self, name: &str) -> Option<String> {
        self.lock().env.get(name).cloned()
    }

    /// The same board, coming up as `boot` says.
    pub fn booting(self, boot: Boot) -> Self {
        {
            let mut board = self.lock();
            board.boot = boot;
            board.state = match boot {
                Boot::PowerOn | Boot::NoBanner => State::Off(0),
                Boot::PowerOnAfter(quiet) => State::Off(quiet),
                Boot::AtPrompt => State::Prompt,
            };
        }
        self
    }

    /// The same board, getting wrong what `faults` says.
    pub fn with_faults(self, faults: Faults) -> Self {
        self.lock().faults = faults;
        self
    }

    /// Put `bytes` on the flash at `offset`, as if written before.
    pub fn with_flash(self, offset: u64, bytes: &[u8]) -> Self {
        self.lock().store(offset, bytes);
        self
    }

    /// Put `bytes` in the board's RAM at `address`, as if loaded before.
    pub fn with_ram(self, address: u64, bytes: &[u8]) -> Self {
        self.lock()
            .ram_mut(address, bytes.len() as u64)
            .copy_from_slice(bytes);
        self
    }

    /// Give the factory bad-block table these blocks.
    pub fn set_rawb(&self, bad: &[u16]) {
        self.lock().set_rawb(bad);
    }

    /// Give the remap table these entries.
    pub fn set_bmt(&self, mapped: &[(u16, u16)]) {
        self.lock().set_bmt(mapped);
    }

    /// The `len` bytes on the flash at `offset`.
    pub fn flash(&self, offset: u64, len: u64) -> Vec<u8> {
        self.lock().load(offset, len)
    }

    /// Every line the board ran, in order.
    pub fn commands(&self) -> Vec<String> {
        self.lock().commands.clone()
    }

    /// Whether a key during its boot hung the board.
    pub fn is_hung(&self) -> bool {
        matches!(self.lock().state, State::Hung)
    }

    fn lock(&self) -> MutexGuard<'_, Board> {
        self.0.lock().expect("the simulated board's lock")
    }
}

impl FarEnd for EcntBoard {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.lock().read(buf)
    }

    fn write(&mut self, data: &[u8]) {
        self.lock().write(data);
    }
}

/// The simulated board's network port, and the host's side of the wire to it.
///
/// The host's sockets bind any address it asks for, and one bound to every
/// address faces the board from [`HOST_IP`]. What the host sends the board reaches
/// its TFTP client at once, and the client's answers wait for the host to receive
/// them.
pub struct BoardNetwork(Arc<Mutex<Board>>);

impl BoardNetwork {
    fn lock(&self) -> MutexGuard<'_, Board> {
        self.0.lock().expect("the simulated board's lock")
    }
}

impl NetFarEnd for BoardNetwork {
    fn bind(&mut self, local: SocketAddr) -> Result<SocketAddr> {
        let mut board = self.lock();
        if local.port() == 0 {
            board.host_ports += 1;
            return Ok(SocketAddr::new(local.ip(), board.host_ports));
        }
        if local.port() < 1024 && board.faults.privileged_ports {
            return Err(Error::PrivilegedPort(local));
        }
        Ok(local)
    }

    fn connect(&mut self, local: SocketAddr, _peer: SocketAddr) -> Result<SocketAddr> {
        Ok(if local.ip().is_unspecified() {
            SocketAddr::new(HOST_IP, local.port())
        } else {
            local
        })
    }

    fn send(&mut self, from: SocketAddr, to: SocketAddr, datagram: &[u8]) -> Result<()> {
        self.lock().heard_from_host(from, to, datagram);
        Ok(())
    }

    fn receive(&mut self, local: SocketAddr) -> Option<(Vec<u8>, SocketAddr)> {
        let mut board = self.lock();
        let at = board
            .to_host
            .iter()
            .position(|(to, _, _)| delivers_to(*to, local))?;
        board
            .to_host
            .remove(at)
            .map(|(_, from, datagram)| (datagram, from))
    }
}

impl Board {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.out.is_empty() {
            match &mut self.state {
                State::Off(0) => {
                    self.say(BOOT_ROM);
                    self.state = State::Booting;
                }
                State::Off(quiet) => *quiet -= 1,
                State::Booting => {
                    self.say(&self.banner());
                    self.say("Hit any key to stop autoboot:  4 ");
                    self.state = State::Countdown(4);
                }
                State::Countdown(0) => {
                    self.say("\r\nflash imgread 2048\r\n");
                    self.state = State::Booted;
                }
                State::Countdown(left) => *left -= 1,
                _ => {}
            }
        }
        if self.out.is_empty() {
            return Err(Error::Timeout {
                what: "serial read",
                waited: Duration::from_secs(1),
            });
        }
        let n = buf.len().min(self.out.len());
        for (slot, byte) in buf.iter_mut().zip(self.out.drain(..n)) {
            *slot = byte;
        }
        Ok(n)
    }

    fn write(&mut self, data: &[u8]) {
        match &self.state {
            State::Booting => self.state = State::Hung,
            State::Countdown(_) => {
                self.say("\x08\x08\x08 0 \r\r\nECNT> ");
                self.state = State::Prompt;
            }
            State::Receiving(_) => self.receive(data),
            State::Pulling => {
                if data.contains(&0x03) {
                    self.client = None;
                    self.state = State::Prompt;
                    self.say("\r\nAbort\r\nECNT> ");
                }
            }
            State::Prompt => self.typed(data),
            State::Off(_) | State::Booted | State::Hung => {}
        }
    }

    /// The banner lines, as unit 1 printed them, or as public boot logs of a
    /// W25N04KV unit print them.
    fn banner(&self) -> String {
        let mut banner = format!(
            "{}\r\n\r\nDRAM:  2 GiB\r\nAN7581GT\r\nNow running in RAM - U-Boot at: \
             ffdb7000\r\n",
            self.chip.version
        );
        if self.boot != Boot::NoBanner {
            let chip = self.faults.chip.unwrap_or(self.chip.name);
            banner.push_str(&format!(
                "Detected SPI NAND Flash :  {chip}, Flash Size=0x20000000\r\n\
                 bmt pool size: {} \r\nBMT & BBT Init Success \r\n",
                self.chip.pool
            ));
        }
        banner.push_str("In:    serial\r\nU-boot version: 2.5\r\n");
        banner
    }

    /// Bytes typed at the prompt: echoed, and run at a line end.
    fn typed(&mut self, data: &[u8]) {
        let mut data = data.to_vec();
        if data.len() > 1 && self.faults.lose_from_burst > 0 {
            self.faults.lose_from_burst -= 1;
            data.remove(data.len() / 2);
        }
        for byte in data {
            match byte {
                0x03 => {
                    self.line.clear();
                    self.say("<INTERRUPT>\r\nECNT> ");
                }
                b'\r' | b'\n' => {
                    self.say("\n");
                    let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).to_string();
                    self.run(line.trim());
                }
                0x20..=0x7e => {
                    self.line.push(byte);
                    self.out.push_back(byte);
                }
                _ => {}
            }
        }
    }

    /// Run one command line.
    fn run(&mut self, line: &str) {
        if line.is_empty() {
            self.say("ECNT> ");
            return;
        }
        self.commands.push(line.to_string());
        let words: Vec<&str> = line.split_whitespace().collect();
        let number = |word: &str| {
            u64::from_str_radix(word.trim_start_matches("0x"), 16).expect("a hex number")
        };
        match words.as_slice() {
            ["help"] => {
                let help = [
                    ("crc32", "checksum calculation"),
                    ("flash", "flash - flash command\r\n"),
                    ("help", "print command description/usage"),
                    ("loady", "load binary file over serial line (ymodem mode)"),
                    ("md", "memory display"),
                    ("printenv", "print environment variables"),
                    (
                        "saveenv",
                        "save environment variables to persistent storage",
                    ),
                    ("setenv", "set environment variables"),
                    ("tftpboot", "boot image via network using TFTP protocol"),
                ];
                for (name, does) in help {
                    if self.faults.missing_command != Some(name) {
                        self.say(&format!("{name:<8}- {does}\r\n"));
                    }
                }
            }
            ["printenv", name] => match self.env.get(*name) {
                Some(value) => self.say(&format!("{name}={value}\r\n")),
                None => self.say(&format!("## Error: \"{name}\" not defined\r\n")),
            },
            ["setenv", name, value] => {
                self.env.insert(name.to_string(), value.to_string());
            }
            ["tftpboot", address, name] => {
                let address = number(address);
                let ip = self
                    .env
                    .get("ipaddr")
                    .and_then(|ip| ip.parse::<IpAddr>().ok());
                let server = self
                    .env
                    .get("serverip")
                    .and_then(|ip| ip.parse::<IpAddr>().ok());
                let (Some(ip), Some(server)) = (ip, server) else {
                    self.say("*** ERROR: `serverip' not set\r\n");
                    self.say("ECNT> ");
                    return;
                };
                self.say(&format!(
                    "Using eth0 device\r\nTFTP from server {server}; our IP address is {ip}\r\n\
                     Filename '{name}'.\r\nLoad address: {address:#x}\r\nLoading: *\x08"
                ));
                self.state = State::Pulling;
                if self.faults.unasked_pulls > 0 {
                    self.faults.unasked_pulls -= 1;
                    return;
                }
                self.board_ports += 1;
                let port = self.board_ports;
                let asked = Options {
                    block_size: Some(1468),
                    timeout: Some(5),
                    transfer_size: Some(0),
                    window_size: None,
                };
                self.to_host.push_back((
                    SocketAddr::new(server, codec::PORT),
                    SocketAddr::new(ip, port),
                    codec::read_request(name, &asked),
                ));
                self.client = Some(Client {
                    address,
                    port,
                    server: None,
                    block_size: 512,
                    next: 1,
                    data: Vec::new(),
                });
                return;
            }
            ["flash", "read", flash, len, ram] => {
                let (flash, len, ram) = (number(flash), number(len), number(ram));
                self.say(&format!(
                    "read: src={flash:#x}, len={len:#x}, dst={ram:#x}\r\n"
                ));
                let (block, page) = (self.chip.block, self.chip.page);
                if let Some(worn) = self.faults.worn_block
                    && (flash / block..(flash + len).div_ceil(block)).contains(&worn)
                {
                    self.faults.worn_block = None;
                    self.blocks.remove(&worn);
                    self.say(&format!(
                        "ECC exceeded threshold at page {:#x}\r\nread fail at page {:#x}\r\n\
                         Update BMT success\r\n",
                        worn * block / page,
                        worn * block / page
                    ));
                }
                let bytes = self.load(flash, len);
                self.ram_mut(ram, len).copy_from_slice(&bytes);
            }
            ["flash", "erase", flash, len] => {
                let (flash, len) = (number(flash), number(len));
                self.say(&format!("erase: addr={flash:#x}, len={len:#x}\r\n"));
                let size = self.chip.block;
                for block in flash / size..(flash + len).div_ceil(size) {
                    self.blocks.remove(&block);
                }
            }
            ["flash", "write", flash, len, ram] => {
                let (flash, len, ram) = (number(flash), number(len), number(ram));
                self.say(&format!(
                    "write: src={ram:#x}, len={len:#x}, dst={flash:#x}\r\n"
                ));
                if let Some(at) = self.faults.failed_program
                    && (flash..flash + len).contains(&at)
                {
                    self.faults.failed_program = None;
                    self.say(&format!(
                        "write fail at page {:#x}\r\nUpdate BMT success\r\n",
                        at / self.chip.page
                    ));
                    self.say("ECNT> ");
                    return;
                }
                let mut bytes = self.ram_mut(ram, len).to_vec();
                if let Some(at) = self.faults.bad_program
                    && (flash..flash + len).contains(&at)
                {
                    bytes[(at - flash) as usize] ^= 0x10;
                }
                self.program(flash, &bytes);
                // The prompt follows the dots with no line break (log D).
                self.say(&".".repeat((len.div_ceil(0x1_4000)) as usize));
                self.say("ECNT> ");
                return;
            }
            ["md.b", address, len] => {
                let (address, len) = (number(address), number(len));
                let bytes = self.ram_mut(address, len).to_vec();
                for (index, row) in bytes.chunks(16).enumerate() {
                    let hex: String = row.iter().map(|b| format!(" {b:02x}")).collect();
                    let text: String = row
                        .iter()
                        .map(|&b| {
                            if (0x20..0x7f).contains(&b) {
                                b as char
                            } else {
                                '.'
                            }
                        })
                        .collect();
                    self.say(&format!(
                        "{:08x}:{hex:<48}    {text}\r\n",
                        address + 16 * index as u64
                    ));
                }
            }
            ["crc32", address, len] => {
                let (address, len) = (number(address), number(len));
                let sum = crc32(self.ram_mut(address, len));
                self.say(&format!(
                    "CRC32 for {address:08x} ... {:08x} ==> {sum:08x}\r\n",
                    address + len - 1
                ));
            }
            ["loady", address] => {
                let address = number(address);
                self.say(&format!(
                    "## Ready for binary (ymodem) download to 0x{address:08X} at 115200 bps...\r\nC"
                ));
                self.state = State::Receiving(Receive {
                    address,
                    size: None,
                    data: Vec::new(),
                    ended: false,
                });
                return;
            }
            [command, ..] => self.say(&format!("Unknown command '{command}' - try 'help'\r\n")),
            [] => {}
        }
        self.say("ECNT> ");
    }

    /// A YMODEM frame from the host.
    fn receive(&mut self, data: &[u8]) {
        let State::Receiving(rx) = &mut self.state else {
            return;
        };
        match data.first().copied() {
            Some(start @ (xmodem::SOH | xmodem::STX)) => {
                let len = if start == xmodem::SOH { 128 } else { 1024 };
                assert_eq!(
                    data.len(),
                    3 + len + 2,
                    "a CRC-16 block, whole in one write"
                );
                let payload = &data[3..3 + len];
                if data[1] == 0 && rx.size.is_none() {
                    let name_end = payload.iter().position(|&b| b == 0).expect("a name");
                    let size: String = payload[name_end + 1..]
                        .iter()
                        .take_while(|&&b| b.is_ascii_digit())
                        .map(|&b| b as char)
                        .collect();
                    rx.size = Some(size.parse().expect("a size in the header"));
                    self.out.extend([xmodem::ACK, xmodem::CRC_REQUEST]);
                } else if data[1] == 0 && rx.ended {
                    self.out.push_back(xmodem::ACK);
                    self.finish();
                } else {
                    rx.data.extend_from_slice(payload);
                    self.out.push_back(xmodem::ACK);
                }
            }
            Some(xmodem::EOT) => {
                rx.ended = true;
                self.out.extend([xmodem::ACK, xmodem::CRC_REQUEST]);
            }
            Some(xmodem::CAN) => {
                self.state = State::Prompt;
                self.say("\r\n## Binary (ymodem) download aborted\r\nECNT> ");
            }
            _ => {}
        }
    }

    /// Land a finished transfer in RAM.
    fn finish(&mut self) {
        let State::Receiving(rx) = std::mem::replace(&mut self.state, State::Prompt) else {
            return;
        };
        let size = rx.size.expect("a header came first");
        let mut data = rx.data;
        data.truncate(size);
        if self.faults.garbled_loads > 0 {
            self.faults.garbled_loads -= 1;
            data[size / 2] ^= 0x01;
        }
        self.ram_mut(rx.address, size as u64).copy_from_slice(&data);
        self.say(&format!(
            "\r\n## Total Size      = 0x{size:08x} = {size} Bytes\r\n\
             ## Start Addr      = 0x{:08X}\r\nECNT> ",
            rx.address
        ));
    }

    fn say(&mut self, text: &str) {
        self.out.extend(text.as_bytes());
    }

    fn ram_mut(&mut self, address: u64, len: u64) -> &mut [u8] {
        assert!(
            address >= LOADADDR && address + len <= LOADADDR + RAM_LEN,
            "{len:#x} bytes at {address:#x} lie outside the simulated board's RAM"
        );
        let from = (address - LOADADDR) as usize;
        &mut self.ram[from..from + len as usize]
    }

    /// The flash's bytes, erased where nothing was written.
    fn load(&self, offset: u64, len: u64) -> Vec<u8> {
        let size = self.chip.block;
        (offset..offset + len)
            .map(|at| {
                self.blocks
                    .get(&(at / size))
                    .map_or(0xff, |block| block[(at % size) as usize])
            })
            .collect()
    }

    /// Program bytes the way NAND does: a bit goes from one to zero, never back.
    fn program(&mut self, offset: u64, bytes: &[u8]) {
        let size = self.chip.block;
        for (at, &byte) in (offset..).zip(bytes) {
            let block = self
                .blocks
                .entry(at / size)
                .or_insert_with(|| vec![0xff; size as usize]);
            block[(at % size) as usize] &= byte;
        }
    }

    /// Put bytes on the flash, whatever was there.
    fn store(&mut self, offset: u64, bytes: &[u8]) {
        let size = self.chip.block;
        for (at, &byte) in (offset..).zip(bytes) {
            let block = self
                .blocks
                .entry(at / size)
                .or_insert_with(|| vec![0xff; size as usize]);
            block[(at % size) as usize] = byte;
        }
    }

    /// A datagram from the host, for the TFTP client where one is running.
    ///
    /// The client answers from the port it asked from, as U-Boot's does, and takes
    /// blocks only from the port the server first answered from.
    fn heard_from_host(&mut self, from: SocketAddr, to: SocketAddr, datagram: &[u8]) {
        let Some(client) = &mut self.client else {
            return;
        };
        if to.port() != client.port || client.server.is_some_and(|server| server != from) {
            return;
        }
        let me = to;
        let mut finished = false;
        let mut failed = None;
        match codec::parse(datagram) {
            Ok(Packet::OptionAck(options)) => {
                client.server = Some(from);
                if let Some(size) = options.block_size {
                    client.block_size = usize::from(size);
                }
                self.to_host.push_back((from, me, codec::ack(0)));
            }
            Ok(Packet::Data { block, data }) => {
                client.server = Some(from);
                if block == client.next {
                    client.data.extend_from_slice(data);
                    client.next = client.next.wrapping_add(1);
                    finished = data.len() < client.block_size;
                }
                self.to_host.push_back((from, me, codec::ack(block)));
            }
            Ok(Packet::Error { code, message }) => failed = Some(format!("{message} ({code})")),
            _ => {}
        }
        if let Some(why) = failed {
            self.client = None;
            self.state = State::Prompt;
            self.say(&format!(
                "\r\nTFTP error: '{why}'\r\nNot retrying...\r\nECNT> "
            ));
        } else if finished {
            let client = self.client.take().expect("a client is running");
            let mut data = client.data;
            if self.faults.garbled_pulls > 0 {
                self.faults.garbled_pulls -= 1;
                let middle = data.len() / 2;
                data[middle] ^= 0x01;
            }
            let n = data.len();
            self.ram_mut(client.address, n as u64)
                .copy_from_slice(&data);
            self.state = State::Prompt;
            self.say(&format!(
                "#\r\n\t 1.4 MiB/s\r\ndone\r\nBytes transferred = {n} ({n:x} hex)\r\nECNT> "
            ));
        }
    }

    fn set_rawb(&mut self, bad: &[u16]) {
        let mut page = vec![0u8; 512];
        page[..4].copy_from_slice(b"RAWB");
        page[8] = 1;
        page[9] = bad.len() as u8;
        page[10..12].fill(0xff);
        for (slot, &block) in page[12..].as_chunks_mut::<2>().0.iter_mut().zip(bad) {
            *slot = block.to_le_bytes();
        }
        let sum = page[12..]
            .iter()
            .fold(1u16.wrapping_add(bad.len() as u16), |sum, &b| {
                sum.wrapping_add(u16::from(b))
            });
        page[4..8].copy_from_slice(&u32::from(sum).to_le_bytes());
        page.resize(self.chip.page as usize, 0xff);
        self.store(self.chip.rawb_block() * self.chip.block, &page);
    }

    fn set_bmt(&mut self, mapped: &[(u16, u16)]) {
        let mut page = vec![0xffu8; self.chip.page as usize];
        page[..3].copy_from_slice(b"BMT");
        page[3] = 1;
        page[5] = mapped.len() as u8;
        let entries = &mut page[20..20 + 4 * self.chip.pool as usize];
        entries.fill(0);
        for (slot, (from, to)) in entries.as_chunks_mut::<4>().0.iter_mut().zip(mapped) {
            slot[..2].copy_from_slice(&from.to_le_bytes());
            slot[2..].copy_from_slice(&to.to_le_bytes());
        }
        let sum = entries
            .iter()
            .fold(1u8.wrapping_add(mapped.len() as u8), |sum, &b| {
                sum.wrapping_add(b)
            });
        page[6] = sum;
        self.store(self.chip.bmt_block() * self.chip.block, &page);
    }
}
