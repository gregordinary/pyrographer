//! The agent against a simulated stock loader, from the open to a write read back.

use super::testing::{BLOCK, BMT_BLOCK, Boot, EcntBoard, Faults, LOADADDR, RAWB_BLOCK};
use super::*;
use crate::agent::{FlashAgent, ReadBack};
use crate::image::{SyncReader, SyncWriter};
use crate::transport::testing::{ScriptedSerial, ScriptedTransport};
use crate::verbs;
use pollster::block_on;

/// Where OpenWrt's chainloader goes, in blocks: 0x600000.
const CHAINLOADER: u64 = 24;

fn open(board: &EcntBoard) -> Result<UBootAgent<ScriptedSerial>> {
    block_on(UBootAgent::open_vendor_flash(
        ScriptedSerial::far_end(board.clone()),
        &mut |_| {},
        &Cancel::new(),
    ))
}

fn agent(board: &EcntBoard) -> FlashAgent<ScriptedTransport> {
    FlashAgent::UBoot(Box::new(open(board).expect("the board opens")))
}

/// An image the size of OpenWrt's chainloader, which ends partway through its
/// second block.
fn chainloader() -> Vec<u8> {
    (0..306_812u32).map(|i| (i * 7 + i / 251) as u8).collect()
}

/// What the board ran after the open.
fn since_open(board: &EcntBoard) -> Vec<String> {
    board.commands()[OPEN_COMMANDS..].to_vec()
}

/// How many commands the open runs.
const OPEN_COMMANDS: usize = 8;

#[test]
fn unit_1_opens_from_a_power_on_with_both_tables_found() {
    let board = EcntBoard::unit1();
    let agent = open(&board).expect("the board opens");

    let flash = agent.vendor_flash();
    assert_eq!(flash.banner.chip, "_SPI_NAND_DEVICE_ID_W25N04L");
    assert_eq!(flash.part.block, 0x4_0000);
    assert_eq!(flash.system_blocks(), 1885);
    assert_eq!(
        (flash.rawb_block, flash.rawb.bad.clone()),
        (1885, vec![1024])
    );
    assert_eq!((flash.bmt_block, flash.bmt.mapped.len()), (2047, 0));
    // One factory-bad block takes one block off the logical end, as the design
    // record works it out for unit 1: 0x1d700000.
    assert_eq!(flash.logical_blocks(), 1884);
    assert_eq!(agent.info().size_bytes, 0x1d70_0000);
    assert_eq!(agent.address_ceiling().past_last, 1884);
    assert_eq!(agent.sector_size(), 0x4_0000);
    assert_eq!(
        agent.buffers(),
        Buffers {
            arrived: LOADADDR,
            read_back: LOADADDR + BLOCK,
        }
    );

    assert!(!board.is_hung(), "nothing went out while the board booted");
    assert_eq!(
        board.commands(),
        [
            "help",
            "printenv loadaddr",
            "flash read 0x1d740000 0x1000 0x81840000",
            "md.b 0x81840000 0x200",
            "crc32 0x81840000 0x200",
            "flash read 0x1ffc0000 0x1000 0x81840000",
            "md.b 0x81840000 0x2a0",
            "crc32 0x81840000 0x2a0",
        ]
    );
    assert_eq!(board.commands().len(), OPEN_COMMANDS);
}

#[test]
fn the_identity_names_the_chip_and_both_tables() {
    let agent = open(&EcntBoard::unit1()).unwrap();
    assert_eq!(
        agent.vendor_flash().identity(),
        "_SPI_NAND_DEVICE_ID_W25N04L, 512 MiB in 256 KiB blocks; pool of 163 blocks; factory \
         bad-block table in block 1885 lists 1: 1024; remap table in block 2047 maps 0"
    );
}

#[test]
fn the_open_waits_for_a_board_powered_on_late() {
    let board = EcntBoard::unit1().booting(Boot::PowerOnAfter(40));
    open(&board).expect("the board opens once it is powered on");
    assert!(!board.is_hung());
}

#[test]
fn a_board_already_at_its_prompt_is_asked_to_be_powered_on() {
    let board = EcntBoard::unit1().booting(Boot::AtPrompt);
    let Err(Error::Protocol(message)) = open(&board) else {
        panic!("a board at its prompt prints no banner");
    };
    assert!(message.contains("Power the board on"), "{message}");
    assert!(board.commands().is_empty(), "nothing was typed");
}

#[test]
fn a_boot_without_the_banner_is_refused_before_anything_is_typed() {
    let board = EcntBoard::unit1().booting(Boot::NoBanner);
    let Err(Error::Protocol(message)) = open(&board) else {
        panic!("a boot log with no flash line names no flash");
    };
    assert!(message.contains("banner"), "{message}");
    assert!(board.commands().is_empty());
}

#[test]
fn a_part_with_no_pinned_row_is_refused() {
    let board = EcntBoard::unit1().with_faults(Faults {
        chip: Some("_SPI_NAND_DEVICE_ID_W25N04K"),
        ..Faults::default()
    });
    let Err(Error::InvalidRequest(message)) = open(&board) else {
        panic!("the KV has no row yet");
    };
    assert!(message.contains("_SPI_NAND_DEVICE_ID_W25N04K"), "{message}");
}

#[test]
fn a_loader_without_loady_is_refused_at_the_open() {
    let board = EcntBoard::unit1().with_faults(Faults {
        missing_command: Some("loady"),
        ..Faults::default()
    });
    let Err(Error::Protocol(message)) = open(&board) else {
        panic!("the medium needs loady");
    };
    assert!(message.contains("`loady`"), "{message}");
}

#[test]
fn a_factory_bad_block_table_that_does_not_read_stops_the_open() {
    let board = EcntBoard::unit1().with_flash(RAWB_BLOCK * BLOCK, &[0u8; 512]);
    let Err(Error::Protocol(message)) = open(&board) else {
        panic!("no table, no logical end");
    };
    assert!(message.contains("factory bad-block table"), "{message}");
}

#[test]
fn a_table_is_found_in_the_next_block_when_the_first_does_not_read() {
    let board = EcntBoard::unit1().with_flash(BMT_BLOCK * BLOCK, &[0u8; 1024]);
    // A copy of the remap table one block down.
    let mut page = board.flash(BMT_BLOCK * BLOCK, 0x2a0);
    page[..7].copy_from_slice(&[0x42, 0x4d, 0x54, 0x01, 0xff, 0x00, 0x01]);
    let board = board.with_flash((BMT_BLOCK - 1) * BLOCK, &page);
    let agent = open(&board).expect("the scan steps down one block");
    assert_eq!(agent.vendor_flash().bmt_block, 2046);
}

#[test]
fn a_line_that_loses_a_byte_is_typed_again_slowly() {
    let board = EcntBoard::unit1().with_faults(Faults {
        lose_from_burst: 2,
        ..Faults::default()
    });
    open(&board).expect("the byte-at-a-time retry types every line whole");
    assert_eq!(board.commands().len(), OPEN_COMMANDS, "no line ran short");
}

#[test]
fn a_dump_reads_blocks_back_over_the_console() {
    let contents: Vec<u8> = (0..BLOCK as usize).map(|i| (i % 253) as u8).collect();
    let board = EcntBoard::unit1().with_flash(0x40_0000, &contents);
    let mut agent = agent(&board);

    let mut out = SyncWriter::new(Vec::new());
    block_on(verbs::dump(
        &mut agent,
        16,
        1,
        &mut out,
        &mut |_| {},
        &Cancel::new(),
    ))
    .expect("the dump runs");
    assert_eq!(out.into_inner(), contents);
    assert_eq!(
        since_open(&board)[0],
        "flash read 0x400000 0x40000 0x81840000"
    );
}

#[test]
fn the_plan_reads_no_partition_table_and_names_the_padding() {
    let board = EcntBoard::unit1();
    let mut agent = agent(&board);
    let image = chainloader();

    let plan = block_on(verbs::plan_write(
        &mut agent,
        CHAINLOADER,
        image.len() as u64,
        None,
    ))
    .expect("the plan is made");
    assert_eq!(plan.sectors, 2);
    assert_eq!(plan.padding_bytes, 2 * BLOCK - image.len() as u64);
    assert_eq!(plan.pad_byte, 0xff);
    assert_eq!(plan.read_back, ReadBack::PerWindowOnBoard);
    assert_eq!(plan.touches, verbs::Touches::NoTable);
    assert!(verbs::plan_refusal(&agent, &plan).is_none());
    assert_eq!(
        String::from_utf8_lossy(&plan.chip_version),
        agent_identity(&agent)
    );
    // The plan read the two table pages again, and nothing else.
    assert!(
        since_open(&board)
            .iter()
            .all(|command| !command.contains("0x40000")),
        "{:?}",
        since_open(&board)
    );
}

fn agent_identity(agent: &FlashAgent<ScriptedTransport>) -> String {
    let FlashAgent::UBoot(agent) = agent else {
        unreachable!()
    };
    agent.vendor_flash().identity()
}

/// Plan and write `image` at `lba` through the verbs.
fn write(agent: &mut FlashAgent<ScriptedTransport>, lba: u64, image: &[u8]) -> Result<()> {
    let plan = block_on(verbs::plan_write(agent, lba, image.len() as u64, None))?;
    block_on(verbs::flash(
        agent,
        plan.confirm(),
        &mut SyncReader::new(image),
        &mut |_| {},
        &Cancel::new(),
    ))
}

#[test]
fn a_write_lands_padded_with_ff_and_each_block_is_read_back_on_the_board() {
    let board = EcntBoard::unit1();
    let mut agent = agent(&board);
    let image = chainloader();

    write(&mut agent, CHAINLOADER, &image).expect("the write lands");

    let written = board.flash(0x60_0000, 2 * BLOCK);
    assert_eq!(&written[..image.len()], &image[..]);
    assert!(written[image.len()..].iter().all(|&b| b == 0xff));

    let commands = since_open(&board);
    assert!(commands.iter().all(|command| !command.contains("saveenv")));
    let block = |flash: u64| {
        vec![
            "loady 0x81800000".to_string(),
            "crc32 0x81800000 0x40000".to_string(),
            format!("flash erase {flash:#x} 0x40000"),
            format!("flash write {flash:#x} 0x40000 0x81800000"),
            format!("flash read {flash:#x} 0x40000 0x81840000"),
            "crc32 0x81840000 0x40000".to_string(),
        ]
    };
    let mut expected = block(0x60_0000);
    expected.extend(block(0x64_0000));
    // The write re-reads both tables before its first block.
    let at = commands
        .iter()
        .position(|command| command == "loady 0x81800000")
        .expect("a block was sent");
    assert_eq!(commands[at..], expected[..]);
    assert_eq!(commands[at - 6], "flash read 0x1d740000 0x1000 0x81840000");
    // Once for the plan, and once more before the first block.
    let table_reads = commands
        .iter()
        .filter(|command| command.starts_with("flash read 0x1d740000"))
        .count();
    assert_eq!(table_reads, 2);
}

#[test]
fn a_block_that_lands_wrong_in_ram_is_sent_again() {
    let board = EcntBoard::unit1().with_faults(Faults {
        garbled_loads: 1,
        ..Faults::default()
    });
    let mut agent = agent(&board);
    let image = vec![0x5au8; BLOCK as usize];

    write(&mut agent, CHAINLOADER, &image).expect("the second load agrees");
    assert_eq!(board.flash(0x60_0000, BLOCK), image);
    let loads = since_open(&board)
        .iter()
        .filter(|command| command.starts_with("loady"))
        .count();
    assert_eq!(loads, 2);
}

#[test]
fn a_block_that_never_lands_right_stops_before_anything_is_erased() {
    let before: Vec<u8> = (0..BLOCK as usize).map(|i| i as u8).collect();
    let board = EcntBoard::unit1()
        .with_flash(0x60_0000, &before)
        .with_faults(Faults {
            garbled_loads: LOAD_ATTEMPTS,
            ..Faults::default()
        });
    let mut agent = agent(&board);

    let error = write(&mut agent, CHAINLOADER, &[0x5a; BLOCK as usize]).unwrap_err();
    assert!(
        matches!(
            error,
            Error::LoadMismatch {
                address: LOADADDR,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        board.flash(0x60_0000, BLOCK),
        before,
        "the flash is untouched"
    );
    assert!(
        since_open(&board)
            .iter()
            .all(|command| !command.starts_with("flash erase"))
    );
    assert!(!agent.is_desynchronized(), "the board stayed at its prompt");
}

#[test]
fn a_block_that_programs_wrong_names_the_byte_that_differs() {
    let bad = 0x60_0000 + 0x1_2345;
    let board = EcntBoard::unit1().with_faults(Faults {
        bad_program: Some(bad),
        ..Faults::default()
    });
    let mut agent = agent(&board);
    let image = chainloader();

    let error = write(&mut agent, CHAINLOADER, &image).unwrap_err();
    let Error::VerifyMismatch {
        offset,
        found,
        expected,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(offset, 0x1_2345);
    assert_eq!(expected, image[0x1_2345]);
    assert_eq!(found, expected ^ 0x10);
    // The write stopped at the first block.
    assert!(
        since_open(&board)
            .iter()
            .all(|command| !command.contains("0x640000"))
    );
}

#[test]
fn a_worn_page_stops_the_agent_and_every_command_after_it() {
    let board = EcntBoard::unit1().with_faults(Faults {
        worn_block: Some(17),
        ..Faults::default()
    });
    let mut agent = agent(&board);

    let mut out = SyncWriter::new(Vec::new());
    let error = block_on(verbs::dump(
        &mut agent,
        16,
        2,
        &mut out,
        &mut |_| {},
        &Cancel::new(),
    ))
    .unwrap_err();
    let Error::FlashRemapped { command, said } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(command, "flash read 0x440000 0x40000 0x81840000");
    assert!(said.contains("exceeded threshold"), "{said}");
    assert!(error.hint().unwrap().contains("physical backup"));

    assert!(agent.is_desynchronized());
    let typed = board.commands().len();
    let mut buf = vec![0u8; BLOCK as usize];
    assert!(matches!(
        block_on(agent.read(16, &mut buf)),
        Err(Error::Desynchronized)
    ));
    assert_eq!(board.commands().len(), typed, "nothing more was typed");
}

#[test]
fn verify_compares_on_the_board_and_brings_no_block_back() {
    let image = chainloader();
    let mut padded = image.clone();
    padded.resize(2 * BLOCK as usize, 0xff);
    let board = EcntBoard::unit1().with_flash(0x60_0000, &padded);
    let mut agent = agent(&board);

    let report = block_on(verbs::verify(
        &mut agent,
        CHAINLOADER,
        &mut SyncReader::new(&image[..]),
        image.len() as u64,
        &mut |_| {},
        &Cancel::new(),
    ))
    .expect("the flash holds the image");
    assert!(report.is_empty());
    assert!(
        since_open(&board)
            .iter()
            .all(|command| !command.starts_with("md.b")),
        "{:?}",
        since_open(&board)
    );
    // The board's sum covers exactly the image's bytes in the second block.
    assert!(since_open(&board).contains(&format!(
        "crc32 0x81840000 {:#x}",
        image.len() as u64 - BLOCK
    )));

    let mut other = image.clone();
    other[300_000] ^= 0x80;
    let error = block_on(verbs::verify(
        &mut agent,
        CHAINLOADER,
        &mut SyncReader::new(&other[..]),
        other.len() as u64,
        &mut |_| {},
        &Cancel::new(),
    ))
    .unwrap_err();
    let Error::VerifyMismatch {
        offset,
        found,
        expected,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(
        (offset, found, expected),
        (300_000, image[300_000], other[300_000])
    );
}

#[test]
fn a_write_past_the_logical_end_is_refused_at_the_plan() {
    let board = EcntBoard::unit1();
    let mut agent = agent(&board);
    let Err(Error::InvalidRequest(message)) =
        block_on(verbs::plan_write(&mut agent, 1884, 1, None))
    else {
        panic!("block 1884 aliases the pool's first block");
    };
    assert!(message.contains("bad-block tables"), "{message}");
}

#[test]
fn a_table_that_changes_between_the_plan_and_the_write_refuses_the_write() {
    let board = EcntBoard::unit1();
    let mut agent = agent(&board);
    let image = vec![0x5au8; BLOCK as usize];
    let plan = block_on(verbs::plan_write(
        &mut agent,
        CHAINLOADER,
        image.len() as u64,
        None,
    ))
    .unwrap();

    board.set_bmt(&[(30, 2040)]);
    let error = block_on(verbs::flash(
        &mut agent,
        plan.confirm(),
        &mut SyncReader::new(&image[..]),
        &mut |_| {},
        &Cancel::new(),
    ))
    .unwrap_err();
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    assert_eq!(board.flash(0x60_0000, BLOCK), vec![0xff; BLOCK as usize]);
    assert!(
        since_open(&board)
            .iter()
            .all(|command| !command.starts_with("loady"))
    );
}

#[test]
fn the_medium_has_no_table_to_read_erase_or_write() {
    let board = EcntBoard::unit1();
    let mut agent = agent(&board);

    assert_eq!(block_on(verbs::partitions(&mut agent)).unwrap(), None);
    assert_eq!(
        since_open(&board),
        Vec::<String>::new(),
        "no sector was read"
    );
    assert!(verbs::erase_refusal(&agent).is_some());
    let Err(Error::InvalidRequest(message)) = block_on(verbs::plan_repair_table(&mut agent, None))
    else {
        panic!("there is no table to repair");
    };
    assert!(message.contains("no partition table"), "{message}");
}
