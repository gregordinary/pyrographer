//! The stock loader of a Gemtek W1700K, simulated, for running the agent with no
//! board.
//!
//! [`EcntBoard`] answers what it is sent, as the loader on unit 1 did on 2026-12-04.
//! It holds its own RAM and a W25N04LV's worth of flash, and it receives YMODEM. A
//! [`ScriptedSerial`] drives it through [`ScriptedSerial::far_end`]. The agent's
//! tests run through it, and so can the window's.
//!
//! It is public behind the `testing` feature, which is off in every shipped build.
//!
//! What it prints comes from unit 1's captures where they hold the line. The rest
//! comes from U-Boot's source: `loady`, and Ctrl-C at the prompt.
//!
//! [`ScriptedSerial`]: crate::transport::testing::ScriptedSerial
//! [`ScriptedSerial::far_end`]: crate::transport::testing::ScriptedSerial::far_end

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::codec::crc::crc32;
use crate::codec::xmodem;
use crate::transport::testing::FarEnd;
use crate::{Error, Result};

/// The chip's erase block.
pub const BLOCK: u64 = 0x4_0000;

/// The chip's page.
pub const PAGE: u64 = 0x1000;

/// How many blocks the chip has.
pub const BLOCKS: u64 = 2048;

/// How many blocks the pool takes, as unit 1's banner says.
pub const POOL: u64 = 163;

/// The board's `loadaddr`, as unit 1's environment says.
pub const LOADADDR: u64 = 0x8180_0000;

/// How much RAM from [`LOADADDR`] the simulated board has.
const RAM_LEN: u64 = 0x20_0000;

/// The block the factory bad-block table is in: the first of the pool.
pub const RAWB_BLOCK: u64 = BLOCKS - POOL;

/// The block the remap table is in: the last.
pub const BMT_BLOCK: u64 = BLOCKS - 1;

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
    /// How many `loady` transfers land with one byte wrong.
    pub garbled_loads: u32,
    /// A command `help` does not list.
    pub missing_command: Option<&'static str>,
    /// The chip the banner names in place of unit 1's.
    pub chip: Option<&'static str>,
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

/// The simulated board's state, behind the handle.
struct Board {
    state: State,
    boot: Boot,
    out: VecDeque<u8>,
    line: Vec<u8>,
    blocks: HashMap<u64, Vec<u8>>,
    ram: Vec<u8>,
    commands: Vec<String>,
    faults: Faults,
}

/// The stock loader of a Gemtek W1700K with a W25N04LV, simulated.
///
/// It is a handle. A clone stays with the test while another drives the line, so
/// the test reads the flash and the commands afterward.
#[derive(Clone)]
pub struct EcntBoard(Arc<Mutex<Board>>);

impl EcntBoard {
    /// Unit 1 at power-on: one factory-bad block, 1024, and nothing remapped.
    pub fn unit1() -> Self {
        let mut board = Board {
            state: State::Off(0),
            boot: Boot::PowerOn,
            out: VecDeque::new(),
            line: Vec::new(),
            blocks: HashMap::new(),
            ram: vec![0; RAM_LEN as usize],
            commands: Vec::new(),
            faults: Faults::default(),
        };
        board.set_rawb(&[1024]);
        board.set_bmt(&[]);
        Self(Arc::new(Mutex::new(board)))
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
            State::Prompt => self.typed(data),
            State::Off(_) | State::Booted | State::Hung => {}
        }
    }

    /// The banner lines, as unit 1 printed them.
    fn banner(&self) -> String {
        let mut banner = "U-Boot 2014.04-rc1 (May 07 2026 - 04:11:46) AXON 2.5\r\n\r\n\
            DRAM:  2 GiB\r\nNow running in RAM - U-Boot at: ffdb7000\r\n"
            .to_string();
        if self.boot != Boot::NoBanner {
            let chip = self.faults.chip.unwrap_or("_SPI_NAND_DEVICE_ID_W25N04L");
            banner.push_str(&format!(
                "Detected SPI NAND Flash :  {chip}, Flash Size=0x20000000\r\n\
                 bmt pool size: {POOL} \r\nBMT & BBT Init Success \r\n"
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
                ];
                for (name, does) in help {
                    if self.faults.missing_command != Some(name) {
                        self.say(&format!("{name:<8}- {does}\r\n"));
                    }
                }
            }
            ["printenv", "loadaddr"] => self.say(&format!("loadaddr={LOADADDR:#x}\r\n")),
            ["flash", "read", flash, len, ram] => {
                let (flash, len, ram) = (number(flash), number(len), number(ram));
                self.say(&format!(
                    "read: src={flash:#x}, len={len:#x}, dst={ram:#x}\r\n"
                ));
                if let Some(worn) = self.faults.worn_block
                    && (flash / BLOCK..(flash + len).div_ceil(BLOCK)).contains(&worn)
                {
                    self.faults.worn_block = None;
                    self.blocks.remove(&worn);
                    self.say(&format!(
                        "ECC exceeded threshold at page {:#x}\r\nread fail at page {:#x}\r\n\
                         Update BMT success\r\n",
                        worn * BLOCK / PAGE,
                        worn * BLOCK / PAGE
                    ));
                }
                let bytes = self.load(flash, len);
                self.ram_mut(ram, len).copy_from_slice(&bytes);
            }
            ["flash", "erase", flash, len] => {
                let (flash, len) = (number(flash), number(len));
                self.say(&format!("erase: addr={flash:#x}, len={len:#x}\r\n"));
                for block in flash / BLOCK..(flash + len).div_ceil(BLOCK) {
                    self.blocks.remove(&block);
                }
            }
            ["flash", "write", flash, len, ram] => {
                let (flash, len, ram) = (number(flash), number(len), number(ram));
                self.say(&format!(
                    "write: src={ram:#x}, len={len:#x}, dst={flash:#x}\r\n"
                ));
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
        (offset..offset + len)
            .map(|at| {
                self.blocks
                    .get(&(at / BLOCK))
                    .map_or(0xff, |block| block[(at % BLOCK) as usize])
            })
            .collect()
    }

    /// Program bytes the way NAND does: a bit goes from one to zero, never back.
    fn program(&mut self, offset: u64, bytes: &[u8]) {
        for (at, &byte) in (offset..).zip(bytes) {
            let block = self
                .blocks
                .entry(at / BLOCK)
                .or_insert_with(|| vec![0xff; BLOCK as usize]);
            block[(at % BLOCK) as usize] &= byte;
        }
    }

    /// Put bytes on the flash, whatever was there.
    fn store(&mut self, offset: u64, bytes: &[u8]) {
        for (at, &byte) in (offset..).zip(bytes) {
            let block = self
                .blocks
                .entry(at / BLOCK)
                .or_insert_with(|| vec![0xff; BLOCK as usize]);
            block[(at % BLOCK) as usize] = byte;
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
        page.resize(PAGE as usize, 0xff);
        self.store(RAWB_BLOCK * BLOCK, &page);
    }

    fn set_bmt(&mut self, mapped: &[(u16, u16)]) {
        let mut page = vec![0xffu8; PAGE as usize];
        page[..3].copy_from_slice(b"BMT");
        page[3] = 1;
        page[5] = mapped.len() as u8;
        let entries = &mut page[20..20 + 4 * POOL as usize];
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
        self.store(BMT_BLOCK * BLOCK, &page);
    }
}
