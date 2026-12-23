//! The GUI's reasoning, pinned without a board and without a window.
//!
//! Every test here runs a real job, over core's real verbs, against core's scripted
//! transport. The scripted transport asserts the exact bytes of every transfer. A job
//! whose transfers differ from the script is therefore caught here, before it
//! reaches a board. No egui type appears here, because [`state`](super) has none to
//! test.

use std::io::Write;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use pyrographer_core::Error;
use pyrographer_core::agent::{AgentId, DfuAgent, FlashAgent, FlashInfo, ReadBack, RockusbAgent};
use pyrographer_core::codec::bot::Direction;
use pyrographer_core::codec::dfu_alt::AltSetting;
use pyrographer_core::codec::rkboot::{self, CHUNK_SIZE, CodeBlob, LoaderImage};
use pyrographer_core::codec::rockusb::{self, Opcode, ResetMode};
use pyrographer_core::codec::sha256::Sha256;
use pyrographer_core::codec::{splhdr, xmodem};
use pyrographer_core::discovery::{DeviceInfo, Mode, Vendor};
use pyrographer_core::image::{SyncReader, SyncWriter};
use pyrographer_core::partition::TableFormat;
use pyrographer_core::testing::{
    CHIP_VERSION, FLASH_SECTORS, RK3588_CHIP_VERSION, a_boards_partitions, cbw, cbw_with_subcode,
    fastboot_plan_variables, gpt_copy, gpt_table, partition_head, scripted_chip_version,
    scripted_chip_version_of, scripted_gpt, scripted_holdings, scripted_info, scripted_info_of,
    scripted_no_table, scripted_plan, scripted_plan_with_gpt, scripted_protective_mbr,
    scripted_read, scripted_storage_medium, sector,
};
use pyrographer_core::transport::testing::{
    ScriptedNetwork, ScriptedSerial, ScriptedTransport, SerialStep, Step, typed_line,
};
use pyrographer_core::uboot::agent::PullRoute;
use pyrographer_core::uboot::agent::testing::{BLOCK, Boot, EcntBoard, Faults, LOADADDR};
use pyrographer_core::uboot::{
    CAPTURE_CHUNK, Gadget, GadgetDevice, INTERRUPT, InterruptAt, InterruptKeys, Resume,
};
use pyrographer_core::verbs::{MediumAnswer, TableAction, Touches, WritePlan};

use super::*;
use crate::platform::{BoxedReader, BoxedWriter, PickedBlob, PickedImage};

/// A board on the bus, as a scan would report one.
fn a_device(bus: &str, address: u8) -> DeviceInfo {
    DeviceInfo {
        vendor: Vendor::Rockchip,
        vendor_id: 0x2207,
        product_id: 0x350e,
        bcd_usb: 0x0201, // odd: a loader is running
        mode: Mode::Loader,
        bus_id: bus.to_string(),
        device_address: address,
        port_chain: Vec::new(),
        serial: None,
    }
}

/// An agent over a scripted conversation.
fn an_agent(steps: Vec<Step>) -> FlashAgent<ScriptedTransport> {
    FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)))
}

/// A wake callback that does nothing, because a test has no frame loop to poke.
fn no_wake() -> Wake {
    Box::new(|| {})
}

/// A session with a board open, and a second board on the bus beside it.
fn a_session(steps: Vec<Step>) -> Session<ScriptedTransport> {
    let mut session = Session::new(ConfirmBy::Coordinate);
    session.devices_seen(vec![a_device("003", 12), a_device("003", 14)], 0.0);
    session.select_target(a_device("003", 12), a_device("003", 12));
    session.target.opened(an_agent(steps));
    session
}

/// Run a job to completion on the test's own thread, with no window and no board.
fn run(session: &mut Session<ScriptedTransport>, task: Task) {
    let work = session
        .start(task, 0.0, no_wake())
        .expect("the board is idle, so a job can start on it");
    pollster::block_on(work.run());
    assert!(session.harvest(), "the job ended, so it was harvested");
}

/// An image, as a person picks one.
fn an_image(name: &str, bytes: u64) -> PickedImage {
    PickedImage {
        name: name.to_string(),
        bytes,
        path: name.into(),
    }
}

/// An image's bytes as a job reads them, the way a picked file's reader hands
/// them over.
fn a_reader(bytes: Vec<u8>) -> BoxedReader {
    Box::new(SyncReader::new(std::io::Cursor::new(bytes)))
}

/// A dump's sink, and a way to look inside it afterwards.
fn a_sink() -> (BoxedWriter, Arc<Mutex<Vec<u8>>>) {
    let landed = Arc::new(Mutex::new(Vec::new()));
    let sink = Shared(Arc::clone(&landed));
    (Box::new(SyncWriter::new(sink)), landed)
}

/// A sink whose bytes a test can read back.
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A dump of one 1 MiB window, as a device answers it: its size, which bounds the
/// range, and then sixty-four reads of thirty-two sectors, which is the most one
/// rockusb command moves.
fn one_window(fill: u8) -> Vec<Step> {
    let mut steps = scripted_info(1); // tags 1 and 2
    steps.extend(
        (0..64u32).flat_map(|i| scripted_read(i + 3, u64::from(i) * 32, vec![fill; 32 * 512])),
    );
    steps
}

/// A dump that runs past the device's end is refused from the size the device
/// gives, and nothing is read: the script holds the size and no read after it.
#[test]
fn a_dump_past_the_end_reads_nothing() {
    let mut session = a_session(scripted_info(1));
    let (sink, landed) = a_sink();
    run(
        &mut session,
        Task::Dump {
            lba: FLASH_SECTORS - 1,
            sectors: 2,
            sink,
            name: "dump.img".to_string(),
        },
    );
    let Some(Err(Error::InvalidRequest(why))) = &session.last else {
        panic!("{:?}", session.last.as_ref().map(|last| last.is_ok()));
    };
    assert!(why.contains("past the end"), "{why}");
    assert!(landed.lock().unwrap().is_empty(), "no byte was written");
}

/// A job borrows the agent, and the connection reports *busy* while it has it.
///
/// The agent goes out with the job and comes back at the job's end. For that whole
/// time the connection reports busy, not absent. The CLI never needs this. A GUI
/// does, because an agent has to outlive the errors it reports.
#[test]
fn a_job_borrows_the_agent_and_hands_it_back() {
    let mut session = a_session(one_window(0xaa));
    let (sink, landed) = a_sink();

    let work = session
        .start(
            Task::Dump {
                lba: 0,
                sectors: 2048, // one 1 MiB window
                sink,
                name: "dump.img".to_string(),
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle");

    assert!(
        session.target.connection.is_busy(),
        "the job has the agent, and the connection says so"
    );
    assert!(session.job.is_some());
    assert!(
        session.start(Task::Info, 0.0, no_wake()).is_none(),
        "and nothing else can start on it while it does"
    );

    pollster::block_on(work.run());
    assert!(session.harvest());

    assert!(
        session.target.connection.is_idle(),
        "the agent came back, and the board is free again"
    );
    assert!(session.job.is_none());
    assert!(
        matches!(
            session.last,
            Some(Ok(Report::Dumped {
                bytes: 1_048_576,
                ..
            }))
        ),
        "a megabyte landed"
    );
    assert_eq!(lock(&landed).len(), 1024 * 1024);
}

/// The fill finding comes back with the dump's report.
///
/// `one_window(0xcc)` is a whole 1 MiB window of one byte, the read wall in
/// miniature. Every read is answered with a success status and a buffer of poison.
/// The report carries the finding, so the results screen can warn a person that the
/// dump is suspect.
#[test]
fn a_dump_that_reads_constant_fill_carries_the_finding_back() {
    let mut session = a_session(one_window(0xcc));
    let (sink, _landed) = a_sink();

    let work = session
        .start(
            Task::Dump {
                lba: 0,
                sectors: 2048, // one 1 MiB window, all 0xcc
                sink,
                name: "dump.img".to_string(),
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle");

    pollster::block_on(work.run());
    assert!(session.harvest());

    let Some(Ok(Report::Dumped { fill, .. })) = &session.last else {
        panic!("expected a successful dump report");
    };
    assert!(
        fill.has_suspicious(),
        "0xcc across a whole window is flagged"
    );
    let run = fill.suspicious().next().expect("one suspicious run");
    assert_eq!(run.byte(), 0xcc);
    assert_eq!(run.first_lba(), 0);
    assert_eq!(run.sectors(), 2048);
}

/// A sink that stops on the first window and waits to be let go.
///
/// A verb checks the cancellation token at each window boundary, and this sink
/// pauses the job exactly at one.
struct Pausing {
    landed: mpsc::Sender<()>,
    go: mpsc::Receiver<()>,
    written: Arc<Mutex<usize>>,
}

impl Write for Pausing {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        *lock(&self.written) += buf.len();
        let _ = self.landed.send(());
        let _ = self.go.recv();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A job canceled mid-flight stops at the next window boundary, and the agent comes
/// back.
///
/// Canceling is not a crash, and the board the job was talking to is still there.
///
/// The script holds one window and the job is asked for a hundred. A job that
/// ignored the token would run the transport off the end of its script and panic, so
/// the test can fail. The sink holds the job at the boundary. The first window lands
/// in it, the token is flipped while it waits, and the second window is never
/// *read*.
///
/// The job runs on a real thread, as it does in the window. The test therefore
/// compiles against the `Send` bounds a job needs.
#[test]
fn a_job_canceled_mid_flight_stops_at_the_next_window_and_gives_the_agent_back() {
    let (landed_tx, landed_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let written = Arc::new(Mutex::new(0usize));

    let mut session = a_session(one_window(0x5a));
    let sink = Pausing {
        landed: landed_tx,
        go: go_rx,
        written: Arc::clone(&written),
    };

    let work = session
        .start(
            Task::Dump {
                lba: 0,
                sectors: 100 * 2048, // a hundred windows, and one window of script
                sink: Box::new(SyncWriter::new(sink)),
                name: "dump.img".to_string(),
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle");

    let running = std::thread::spawn(move || pollster::block_on(work.run()));

    landed_rx.recv().expect("the first window reached the sink");
    session.job.as_ref().expect("a job is running").cancel();
    go_tx.send(()).expect("and now the sink lets it go");

    running.join().expect("the job ended rather than panicking");
    assert!(session.harvest());

    assert!(
        matches!(session.last, Some(Err(Error::Canceled))),
        "the job stopped because it was asked to"
    );
    assert!(
        session.target.connection.is_idle(),
        "and the board is still there, and still usable"
    );
    assert_eq!(
        *lock(&written),
        1024 * 1024,
        "one window landed, and a second was never read"
    );
}

/// A sink that panics the moment it is written to.
///
/// It stands in for any panic on a job thread: a verb, a progress sink, or a reader
/// that panics mid-window.
struct Exploding;

impl Write for Exploding {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        panic!("a sink/reader/verb blew up mid-job");
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A job whose thread panics does not wedge the connection forever.
///
/// The agents are dropped in the unwind and cannot come back, so there is nothing
/// to restore. The ending is a drop obligation, though. The frame loop therefore
/// still learns the job is over, moves the connection to `Desynchronized` (reopen
/// it), and reports a fault. Without the obligation, the shared cell stays empty and
/// `harvest` reads it as *still running*. The board then stays `Busy` for the life
/// of the process.
///
/// The job runs on a real thread and is allowed to panic there, as it would in the
/// window. The panic is expected, so the thread's join is an `Err`.
#[test]
fn a_job_whose_thread_panics_lands_the_connection_instead_of_wedging_it() {
    let mut session = a_session(one_window(0xaa));

    let work = session
        .start(
            Task::Dump {
                lba: 0,
                sectors: 2048,
                sink: Box::new(SyncWriter::new(Exploding)),
                name: "dump.img".to_string(),
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle");
    assert!(session.target.connection.is_busy(), "the job has the agent");

    // Its message lands in this test's output. The panic hook is the whole
    // process's, and quieting it here would quiet a failure in any test beside it.
    let died = std::thread::spawn(move || pollster::block_on(work.run())).join();
    assert!(
        died.is_err(),
        "the job thread panicked, as the sink made it"
    );

    assert!(
        session.harvest(),
        "the ending was published on the way out, even though the job died"
    );
    assert!(session.job.is_none(), "the job is cleared");
    assert!(
        session.target.connection.is_desynchronized(),
        "the connection is finished and asks to be reopened, not left Busy forever"
    );
    assert!(
        matches!(session.last, Some(Err(Error::Internal(_)))),
        "and the death is reported, not swallowed"
    );
}

/// A desynchronized agent is finished, and the connection reports it at once.
///
/// The connection reports it at the moment of desynchronization, not at the next
/// button press. A data phase that comes back short leaves the device holding bytes
/// the host cannot count, so the agent refuses every command after it. A CLI never
/// notices, because an error ends the process. A GUI holds the agent, and this test
/// pins what the GUI does with an agent that is finished.
#[test]
fn an_agent_that_falls_out_of_step_leaves_a_connection_that_has_to_be_reopened() {
    let mut session = a_session(vec![
        cbw(
            1,
            rockusb::FLASH_ID_LEN as u32,
            Direction::In,
            Opcode::ReadFlashId,
            0,
            0,
        ),
        Step::Reply(vec![0; 3]), // three of the five bytes it announced
    ]);

    run(&mut session, Task::Info);

    assert!(
        matches!(session.last, Some(Err(Error::Protocol(_)))),
        "the conversation broke"
    );
    assert!(
        session.target.connection.is_desynchronized(),
        "and the connection is finished, rather than idle and lying about it"
    );
    assert!(
        session.start(Task::Info, 0.0, no_wake()).is_none(),
        "so nothing can be started on it"
    );
    assert!(
        Error::Desynchronized.hint().is_some(),
        "and there is a way out, which the hint gives"
    );
}

/// The dry run asks the board what a write would touch.
///
/// The answer becomes a screen waiting for a person to agree to it. The dry run is
/// the same call as the write, ended one step early. The plan it shows therefore
/// describes the write that would run.
#[test]
fn planning_a_write_asks_the_board_and_leaves_a_plan_waiting_to_be_agreed_to() {
    // The survey, then the read of `uboot`'s start that says what it holds.
    let mut steps = scripted_plan_with_gpt(1, &a_boards_partitions());
    steps.extend(scripted_holdings(7, 16384, &partition_head(b"ANDROID!")).0);
    let mut session = a_session(steps);

    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Partition("uboot".to_string()),
            image_bytes: 4096,
            image: a_reader(vec![0x5a; 4096]),
            soc: None,
        },
    );

    let pending = session.pending.as_ref().expect("a plan is waiting");
    let Plan::Write(plan) = &pending.plan else {
        panic!("a write was planned");
    };

    assert_eq!(plan.lba, 16384, "the range came off the board's own table");
    assert_eq!(plan.image_bytes, 4096);
    assert_eq!(
        plan.chip_version, CHIP_VERSION,
        "and the loader's own account of itself is in the plan, raw"
    );
    assert_eq!(plan.flash.size_bytes, FLASH_SECTORS * 512);

    // The line the partition table exists for.
    let Touches::Partitions(overlaps) = &plan.touches else {
        panic!("the board has a table, so the plan says what the write lands in");
    };
    assert_eq!(overlaps.len(), 1);
    assert_eq!(overlaps[0].name, "uboot");
    assert_eq!(
        overlaps[0].holds.map(|holds| holds.describe()).as_deref(),
        Some("holds an Android boot image, header version 0"),
        "and what the write would destroy there"
    );

    assert!(
        session.target.connection.is_idle(),
        "and nothing was written: the board is idle and unchanged"
    );
}

/// A plan that named no SoC is refused on its screen, rather than asking for a
/// confirmation it would then discard.
///
/// Core is asked before any person is asked. `verbs::plan_refusal` gives the same
/// answer `verbs::flash` would give a moment later. Nobody therefore types a
/// coordinate for a write that was never going to happen. A discarded confirmation
/// teaches a person that the gate is theater.
#[test]
fn a_plan_that_named_no_soc_cannot_be_confirmed_at_all() {
    let mut session = a_session(scripted_plan(1));

    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Lba(0),
            image_bytes: 4096,
            image: a_reader(vec![0x5a; 4096]),
            soc: None,
        },
    );

    let pending = session.pending.as_mut().expect("a plan is waiting");
    assert!(
        pending.refused.is_some(),
        "no SoC was named, so the gate has nothing to compare, and the plan says so"
    );

    // Even typed exactly right.
    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    assert!(
        session
            .pending
            .as_ref()
            .unwrap()
            .confirmation
            .is_satisfied()
    );
    assert!(!session.pending.as_ref().unwrap().can_confirm());
    assert!(
        session.confirm().is_none(),
        "nothing is minted, because nothing would be written"
    );
    assert!(
        session.pending.is_some(),
        "and the plan stays on the screen rather than vanishing"
    );
}

/// The armed gate opens in the state machine.
///
/// The plan named the SoC the scripted loader answers as, so nothing refuses. The
/// typed coordinate is then the only step left before the plan mints a
/// `ConfirmedWrite`.
#[test]
fn a_plan_whose_named_soc_matches_the_loader_can_be_confirmed() {
    let mut session = a_session(scripted_plan(1));
    let soc = Soc::parse("rk3576").expect("pinned");

    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Lba(0),
            image_bytes: 4096,
            image: a_reader(vec![0x5a; 4096]),
            soc: Some(soc),
        },
    );

    let pending = session.pending.as_mut().expect("a plan is waiting");
    assert!(
        pending.refused.is_none(),
        "the loader answered as the named SoC: {:?}",
        pending.refused
    );

    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    assert!(
        session.confirm().is_some(),
        "typed exactly right, the plan mints the write"
    );
}

/// A board with a damaged primary GPT and an intact backup, scripted for a repair
/// plan.
///
/// The script answers the geometry and the loader, then the damaged primary and the
/// intact backup that follows it, and sector 0, which holds its protective MBR. Then
/// come the sectors the rebuilt primary would
/// overwrite, read as far as a probe reaches, which hold no bootloader, and the
/// disk's first two sectors, which carry no JH7110 boot ROM fix-up.
fn scripted_repair(entries: &[Vec<u8>]) -> Vec<Step> {
    let (mut primary, _) = gpt_table(entries);
    primary[0x28] ^= 0xff; // the primary's own header CRC no longer holds

    let backup_lba = FLASH_SECTORS - 1;
    let backup_array_lba = backup_lba - 1;
    let (backup_header, backup_array) = gpt_copy(entries, backup_lba, backup_array_lba);

    let mut steps = scripted_info(1); // geometry: tags 1, 2
    steps.extend(scripted_chip_version(3)); // the loader: tag 3
    steps.extend(scripted_storage_medium(4)); // the medium
    steps.extend(scripted_read(5, 1, primary)); // the damaged primary, at sector 1
    steps.extend(scripted_read(6, backup_lba, backup_header)); // the backup header
    steps.extend(scripted_read(7, backup_array_lba, sector(&backup_array))); // its array
    steps.extend(scripted_protective_mbr(8)); // sector 0 is as it should be
    let (scan, next) = scripted_holdings(9, 1, &partition_head(b"")); // from sector 1
    steps.extend(scan);
    steps.extend(scripted_read(next, 0, vec![0u8; 1024])); // the disk's front
    steps
}

/// Planning a repair reads both GPT copies and leaves a repair plan waiting to be
/// agreed to.
///
/// The repair goes through the same plan-then-confirm gate a write does. The loader
/// match is checked, and a typed coordinate is the only step left before the
/// rewrite. A repair carries its own bytes, so no image is picked. Confirming it
/// mints a `Confirmed::Table`, the form every table write takes.
#[test]
fn planning_a_repair_leaves_a_plan_waiting_to_be_agreed_to() {
    let mut session = a_session(scripted_repair(&a_boards_partitions()));
    let soc = Soc::parse("rk3576").expect("pinned");

    run(&mut session, Task::PlanRepairTable { soc: Some(soc) });

    let pending = session.pending.as_mut().expect("a plan is waiting");
    assert!(
        pending.refused.is_none(),
        "the loader answered as the named SoC: {:?}",
        pending.refused
    );
    let Plan::Table(plan) = &pending.plan else {
        panic!("a repair was planned");
    };
    assert_eq!(plan.segments.len(), 1, "a GPT repair is one segment");
    assert_eq!(
        plan.segments[0].lba, 1,
        "the primary GPT starts at sector 1"
    );
    assert_eq!(
        plan.partitions
            .iter()
            .map(|partition| partition.name.as_str())
            .collect::<Vec<_>>(),
        ["uboot", "trust", "boot"],
        "the plan names what the recovered table restores"
    );

    // The typed coordinate is the only thing left, exactly as for a write -- and a
    // repair needs no image beside it.
    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    assert!(
        matches!(session.confirm(), Some(Confirmed::Table(_))),
        "typed right, the plan mints the repair"
    );
    assert!(
        session.pending.is_none(),
        "and the plan is spent: one confirmation buys one repair"
    );
}

/// A repair with nothing to repair comes back as a failed job, not a plan waiting on
/// the screen.
///
/// Both copies are healthy and agree, so there is nothing to agree to.
#[test]
fn planning_a_repair_on_a_healthy_table_fails_rather_than_waiting() {
    // A whole, healthy GPT: the plan reads the geometry, the loader, the intact
    // primary, the agreeing backup behind it, and the protective MBR in sector 0.
    let entries = a_boards_partitions();
    let backup_lba = FLASH_SECTORS - 1;
    let backup_array_lba = backup_lba - 1;
    let (backup_header, backup_array) = gpt_copy(&entries, backup_lba, backup_array_lba);

    let mut steps = scripted_info(1);
    steps.extend(scripted_chip_version(3));
    steps.extend(scripted_storage_medium(4)); // the medium
    steps.extend(scripted_gpt(5, &entries));
    steps.extend(scripted_read(7, backup_lba, backup_header));
    steps.extend(scripted_read(8, backup_array_lba, sector(&backup_array)));
    steps.extend(scripted_protective_mbr(9));
    let mut session = a_session(steps);
    let soc = Soc::parse("rk3576").expect("pinned");

    run(&mut session, Task::PlanRepairTable { soc: Some(soc) });

    assert!(session.pending.is_none(), "there is nothing to agree to");
    assert!(
        matches!(session.last, Some(Err(Error::InvalidRequest(_)))),
        "a healthy table has nothing to repair, and that is a failed job not a plan"
    );
}

/// Authoring a GPT parses the layout on the job thread and leaves an author plan
/// waiting.
///
/// The picked layout text is carried into the job and parsed there, where the
/// device's own sector count is in reach. This test pins that the parse runs against
/// the board's geometry and produces a `TableAction::Author` plan, with no board and
/// no window. A `-` partition grows to the GPT's last usable sector, short of the
/// backup. Authoring then goes through the same gate a repair does.
#[test]
fn authoring_a_gpt_parses_the_layout_and_leaves_a_plan_waiting() {
    // `execute` reads the geometry to parse the layout, then `plan_author_gpt` reads
    // the geometry and the loader's two answers: info is two commands, chip_version
    // and the medium one each. It looks for the table the disk has now, and
    // reads the sectors its primary covers for a bootloader, and then the disk's
    // first two sectors for the JH7110 boot ROM's fix-up. The board is an RK3588,
    // whose loader serves reads at the end of the disk, where the backup goes.
    let mut steps = scripted_info(1); // execute's info: tags 1, 2
    steps.extend(scripted_info(3)); // the verb's info: tags 3, 4
    steps.extend(scripted_chip_version_of(5, &RK3588_CHIP_VERSION)); // the loader: tag 5
    steps.extend(scripted_storage_medium(6)); // the medium
    steps.extend(scripted_no_table(7)); // the table the disk has: none, tags 7-17
    let (scan, tag) = pyrographer_core::testing::scripted_holdings(
        18,
        0,
        &vec![0u8; pyrographer_core::codec::contents::PROBE_LEN],
    );
    steps.extend(scan); // the bootloader check: blank, so nothing is there
    steps.extend(scripted_read(tag, 0, vec![0u8; 1024])); // the disk's front

    let mut session = a_session(steps);
    let soc = Soc::parse("rk3588").expect("pinned");
    let source = LayoutSource::Native("data 2048 -\n".to_string());

    run(
        &mut session,
        Task::PlanAuthorGpt {
            source,
            soc: Some(soc),
        },
    );

    let pending = session.pending.as_ref().expect("a plan is waiting");
    assert!(
        pending.refused.is_none(),
        "the loader answered as the named SoC: {:?}",
        pending.refused
    );
    let Plan::Table(plan) = &pending.plan else {
        panic!("authoring produces a table plan");
    };
    assert_eq!(plan.format, TableFormat::Gpt);
    assert!(
        matches!(plan.action, TableAction::Author),
        "it authors rather than repairs: {:?}",
        plan.action
    );
    let data = plan
        .partitions
        .iter()
        .find(|part| part.name == "data")
        .expect("the layout's partition is in the planned table");
    assert_eq!(
        data.end_lba(),
        pyrographer_core::codec::gpt::grow_end(FLASH_SECTORS, 512).expect("room for a table"),
        "it grows to the last usable sector"
    );
}

/// A plan, with the wrong-loader refusal cleared.
///
/// The plan names no SoC, and a real board's plan that names no SoC is refused.
/// `a_plan_that_named_no_soc_cannot_be_confirmed_at_all` pins that refusal, and
/// `a_plan_whose_named_soc_matches_the_loader_can_be_confirmed` pins the armed gate
/// opening. This helper sets no refusal, so the tests that use it pin what follows
/// the gate: the comparison.
fn a_plan_awaiting_a_coordinate(destination: &DeviceInfo) -> Pending {
    Pending {
        plan: Plan::Write(WritePlan {
            lba: 0,
            image_bytes: 4096,
            padding_bytes: 0,
            pad_byte: 0,
            sectors: 8,
            flash: FlashInfo {
                size_bytes: FLASH_SECTORS * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: CHIP_VERSION.to_vec(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            route: None,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        }),
        confirmation: Confirmation::asked_of(
            ConfirmBy::Coordinate,
            &Chosen::Usb(destination.clone()),
        ),
        refused: None,
    }
}

/// A running write's panel takes its read-back sentence from the plan.
///
/// The sentence "Every window is read back as it is written" is false on a DFU
/// board. A download is one session per region, nothing can be read until it is
/// committed, and the check runs once the region is written. A panel that printed
/// that sentence for every destructive job would therefore be wrong for DFU. The
/// error is latent while the DFU write refuses at the gate, and stops being latent
/// once an Ingenic SoC is pinned. `ReadBack` words the fact, so the job carries
/// that wording rather than wording it a second time.
#[test]
fn a_jobs_read_back_comes_from_the_plan_it_was_confirmed_against() {
    let mut session = a_session(vec![]);
    session.pending = Some(a_plan_awaiting_a_coordinate(&a_device("003", 12)));
    if let Some(Plan::Write(plan)) = session.pending.as_mut().map(|p| &mut p.plan) {
        plan.read_back = ReadBack::AfterCommit;
    }
    if let Confirmation::Typed { expected, typed } =
        &mut session.pending.as_mut().expect("a plan").confirmation
    {
        *typed = expected.clone();
    }
    let Some(Confirmed::Write(confirmed)) = session.confirm() else {
        panic!("typed right, so a write is authorized");
    };

    let task = Task::Write {
        confirmed,
        image: Box::new(pyrographer_core::image::SyncReader::new(
            std::io::Cursor::new(Vec::new()),
        )),
        backup: None,
    };
    assert_eq!(
        task.read_back(),
        Some(ReadBack::AfterCommit),
        "the job carries the backend's own answer, not a rockusb-shaped assumption"
    );

    // And a task that overwrites nothing carries none, so its panel says nothing
    // about a read-back it is not doing.
    assert_eq!(Task::Info.read_back(), None);
}

/// A confirmation typed wrong mints nothing, and the plan stays on the screen.
///
/// A button press that authorizes nothing must not remove the plan a person was
/// reading.
#[test]
fn a_confirmation_typed_wrong_mints_nothing_and_leaves_the_plan_where_it_was() {
    let mut session = a_session(vec![]);
    session.pending = Some(a_plan_awaiting_a_coordinate(&a_device("003", 12)));

    let typed = |session: &mut Session<ScriptedTransport>, what: &str| {
        let pending = session.pending.as_mut().expect("a plan is waiting");
        let Confirmation::Typed { typed, .. } = &mut pending.confirmation else {
            panic!("the native window asks for the coordinate");
        };
        *typed = what.to_string();
    };

    // The other board on the bus. Both are real, and only one of them is the one
    // this plan would destroy.
    typed(&mut session, "003:14");
    assert!(!session.pending.as_ref().unwrap().can_confirm());
    assert!(session.confirm().is_none());
    assert!(session.pending.is_some(), "the plan is still on the screen");

    // Close is not close enough. A coordinate one character off names either no
    // board or the wrong one.
    typed(&mut session, "003:1");
    assert!(session.confirm().is_none());

    // A trailing space is not a different board, though.
    typed(&mut session, " 003:12 ");
    assert!(session.pending.as_ref().unwrap().can_confirm());

    assert!(
        matches!(session.confirm(), Some(Confirmed::Write(_))),
        "typed right, and exactly one write is authorized"
    );
    assert!(
        session.pending.is_none(),
        "and the plan is spent: one confirmation buys one write"
    );
    assert!(
        session.confirm().is_none(),
        "so it cannot be replayed into a second"
    );
}

/// A clone with its source and destination swapped asks for a different string.
///
/// This is the mistake the typed confirmation exists to catch. Careful reading does
/// not catch it, because both boards are real and both halves of the plan are true.
/// The string to be typed is the *destination's*. When the two boards are swapped,
/// the plan asks for a different string, so the string in a person's muscle memory
/// is refused.
#[test]
fn swapping_a_clones_source_and_destination_asks_for_a_different_string() {
    let kept = a_device("003", 12);
    let destroyed = a_device("003", 14);

    let asked_of = |device: &DeviceInfo| match Confirmation::asked_of(
        ConfirmBy::Coordinate,
        &Chosen::Usb(device.clone()),
    ) {
        Confirmation::Typed { expected, .. } => expected,
        Confirmation::Repicked { .. } => panic!("the native window asks for the coordinate"),
    };

    assert_eq!(asked_of(&destroyed), "003:14");
    assert_ne!(
        asked_of(&kept),
        asked_of(&destroyed),
        "two boards, two strings -- which is what a shared product ID could never give"
    );

    // The plan that would destroy `destroyed`, with the coordinate of the board
    // they meant to keep typed into it.
    let mut confirmation =
        Confirmation::asked_of(ConfirmBy::Coordinate, &Chosen::Usb(destroyed.clone()));
    if let Confirmation::Typed { typed, .. } = &mut confirmation {
        *typed = coordinate(&Chosen::Usb(kept.clone()));
    }
    assert!(
        !confirmation.is_satisfied(),
        "the swap is caught by the one thing that differs between the two boards"
    );
}

/// Changing the image discards the plan that was made against it.
///
/// A plan says how many bytes go where, and `verbs::flash` streams exactly that many
/// from whatever it is handed. A plan confirmed against one image and fed another
/// would write the wrong file, at the wrong length. It would write into sectors a
/// person approved for something else. The plan and the image are therefore agreed
/// to together.
#[test]
fn changing_the_image_throws_away_the_plan_that_was_made_against_it() {
    let mut session = a_session(vec![]);
    session.set_image(Some(an_image("u-boot.img", 4096)));
    session.pending = Some(a_plan_awaiting_a_coordinate(&a_device("003", 12)));

    session.set_image(Some(an_image("something-else.img", 8192)));
    assert!(
        session.pending.is_none(),
        "the plan described a write of the old image, and it is not that image any more"
    );

    // And taking the image away entirely does the same.
    session.pending = Some(a_plan_awaiting_a_coordinate(&a_device("003", 12)));
    session.set_image(None);
    assert!(session.pending.is_none());
}

/// A plan still being made when the image is chosen again is dropped when it comes
/// back, with a report that says why.
///
/// The plan read the earlier file on the job thread: its size, its first bytes, its
/// fit. Put on screen under the file chosen since, it would describe one file and
/// the write would stream the other.
#[test]
fn a_plan_that_comes_back_after_its_image_changed_is_dropped() {
    let mut session = a_session(scripted_plan(1));
    session.set_image(Some(an_image("first.img", 4096)));

    let work = session
        .start(
            Task::PlanWrite {
                aim: Aim::Lba(0),
                image_bytes: 4096,
                image: a_reader(vec![0x5a; 4096]),
                soc: None,
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle");
    assert!(
        session.is_planning_from_a_file(),
        "the rows that choose the file lock while the plan reads it"
    );

    // Chosen again while the plan runs.
    session.set_image(Some(an_image("second.img", 4096)));
    pollster::block_on(work.run());
    assert!(session.harvest());

    assert!(
        session.pending.is_none(),
        "the plan described the first image, so it is not put on screen"
    );
    let error = session
        .last
        .as_ref()
        .and_then(|last| last.as_ref().err())
        .expect("the dropped plan is reported");
    assert!(error.to_string().contains("chosen again"), "{error}");
    assert!(
        !session.is_planning_from_a_file(),
        "and the rows unlock once it ends"
    );

    // With nothing chosen in between, the same plan does land.
    let mut session = a_session(scripted_plan(1));
    session.set_image(Some(an_image("first.img", 4096)));
    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Lba(0),
            image_bytes: 4096,
            image: a_reader(vec![0x5a; 4096]),
            soc: None,
        },
    );
    assert!(session.pending.is_some());
}

/// A firmware file chosen or forgotten throws away the plan on screen, as the image
/// does.
#[test]
fn a_firmware_file_changing_throws_away_the_plan() {
    let mut session = a_session(vec![]);
    session.pending = Some(a_plan_awaiting_a_coordinate(&a_device("003", 12)));
    session.files_changed();
    assert!(session.pending.is_none());
}

/// A board whose agent is out on a job cannot be re-pointed at a different device.
///
/// The agent returns to the board it left, not to a board selected while it was out.
///
/// This is a cross-attach the typed-coordinate gate cannot catch on its own. A job
/// holds board A's agent on a thread, and board B is clicked mid-job. If the
/// selection went through, the ending's `restore` would install A's agent under B's
/// identity. The plan screen would name B while the write reached A. Both boards are
/// real, so careful reading of the coordinate would not reveal it. The session
/// therefore refuses to re-point a busy board at all, and the agent restores to A.
#[test]
fn a_busy_board_cannot_be_re_pointed_and_its_agent_comes_home_to_it() {
    // Board A (003:12) open, and a long dump running on it.
    let mut session = a_session(one_window(0xaa));
    let (sink, _landed) = a_sink();
    let work = session
        .start(
            Task::Dump {
                lba: 0,
                sectors: 2048, // one 1 MiB window
                sink,
                name: "dump.img".to_string(),
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle, so the dump can start");
    assert!(session.target.connection.is_busy(), "the job has the agent");

    // Mid-job, board B (003:14) is clicked. The session refuses: A's agent is out
    // on a thread and will come home, and it must come home to A.
    let selected = session.select_target(a_device("003", 14), a_device("003", 14));
    assert!(
        !selected,
        "a board whose agent is out on a job cannot be re-pointed"
    );
    assert_eq!(
        session.target.device.as_ref().map(coordinate),
        Some("003:12".to_string()),
        "the target is still board A, not the board that was clicked mid-job"
    );

    // The job ends, and A's agent comes home to A -- where the write would have
    // gone, and where the plan screen would have named it.
    pollster::block_on(work.run());
    assert!(session.harvest());
    assert!(session.target.connection.is_idle(), "the agent came back");
    assert_eq!(
        session.target.device.as_ref().map(coordinate),
        Some("003:12".to_string()),
        "and it is board A, not a board that was clicked while it was out"
    );
}

/// A clone borrows both boards and hands both back.
///
/// The dry run reads the source's geometry and surveys the destination. Both boards
/// are `Busy` for the length of the job and return `Idle`, and a clone plan is left
/// waiting. This is the two-agent lifecycle, which the single-board tests do not
/// cover.
#[test]
fn a_clone_plan_borrows_both_boards_and_hands_both_back() {
    // The target (destination) answers a full survey and the reads of each
    // partition's start, then the read of its front, where the clone begins
    // outside every partition. The source answers its geometry, its loader and its
    // medium, which is all `plan_clone` asks of the board being copied.
    let mut steps = scripted_plan_with_gpt(1, &a_boards_partitions());
    let mut tag = 7;
    for lba in [16384, 24576, 32768, 0] {
        let (reads, next) = scripted_holdings(tag, lba, &partition_head(b""));
        steps.extend(reads);
        tag = next;
    }
    let mut session = a_session(steps);
    session.select_source(a_device("003", 14), a_device("003", 14));
    session.source.opened(an_agent(
        [
            scripted_info(1),
            scripted_chip_version(3),
            scripted_storage_medium(4),
        ]
        .concat(),
    ));

    let work = session
        .start(Task::PlanClone { soc: None }, 0.0, no_wake())
        .expect("both boards are idle, so a clone plan can start");
    assert!(
        session.target.connection.is_busy() && session.source.connection.is_busy(),
        "both boards are lent to the clone for the length of the job"
    );

    pollster::block_on(work.run());
    assert!(session.harvest());

    assert!(
        session.target.connection.is_idle() && session.source.connection.is_idle(),
        "and both come home when it ends"
    );
    assert!(
        matches!(
            session.pending,
            Some(Pending {
                plan: Plan::Clone(_),
                ..
            })
        ),
        "a clone plan is waiting to be agreed to"
    );
}

/// A clone cannot start while the board it would copy is busy, and takes neither
/// board. The destination would otherwise be left `Busy` with no job to return it.
#[test]
fn a_clone_whose_source_is_busy_takes_neither_board() {
    let mut session = a_session(vec![]);
    session.select_source(a_device("003", 14), a_device("003", 14));
    // The source is held by something else.
    session.source.connection = Connection::Busy;

    assert!(
        session
            .start(Task::PlanClone { soc: None }, 0.0, no_wake())
            .is_none(),
        "a clone needs both boards, and one is busy"
    );
    assert!(
        session.target.connection.is_idle(),
        "so the target is left as it was, not stranded Busy"
    );
    assert!(session.job.is_none(), "and no job was left half-started");
}

/// Every way of pointing a slot at a device is refused while its agent is out on a
/// job, and leaves the slot as it was. A close is too.
#[test]
fn no_way_of_choosing_re_points_a_busy_slot() {
    use pyrographer_core::block::BlockDevice;
    let disk = || BlockDevice {
        node: "/dev/sdb".to_string(),
        name: "sdb".to_string(),
        bytes: 1 << 30,
        logical_block: 512,
        physical_block: 512,
        removable: true,
        read_only: false,
        bus: pyrographer_core::block::sysfs::Bus::Usb,
        model: None,
        serial: None,
        mounts: Vec::new(),
        carries_running_system: false,
        system_disks_unknown: false,
    };
    let mut session = a_session(vec![]);
    session.select_source(a_device("003", 14), a_device("003", 14));
    session.target.connection = Connection::Busy;
    session.source.connection = Connection::Busy;

    assert!(!session.select_target(a_device("003", 20), a_device("003", 20)));
    assert!(!session.select_source(a_device("003", 20), a_device("003", 20)));
    assert!(!session.select_target_disk(disk()));
    assert!(!session.select_source_disk(disk()));
    assert!(!session.select_target_ecnt("/dev/ttyUSB0".to_string(), "/dev/ttyUSB0".to_string()));
    session.target.close();

    let held = |board: &Board<ScriptedTransport>| {
        (
            board.connection.is_busy(),
            board.device.as_ref().map(coordinate),
        )
    };
    assert_eq!(held(&session.target), (true, Some("003:12".to_string())));
    assert_eq!(held(&session.source), (true, Some("003:14".to_string())));
}

/// A clone is confirmed against the board it overwrites. The string to type is the
/// target's, so a clone with its two ends swapped asks for another one.
#[test]
fn a_clone_asks_for_the_board_it_overwrites() {
    let mut session = a_session(vec![]);
    session.select_source(a_device("003", 14), a_device("003", 14));
    let Plan::Write(write) = a_plan_awaiting_a_coordinate(&a_device("003", 12)).plan else {
        panic!("a write plan");
    };
    let pending = session
        .awaiting(Plan::Clone(pyrographer_core::verbs::ClonePlan {
            source: write.flash.clone(),
            source_agent: AgentId::unattached(),
            source_medium: MediumAnswer::NotAsked,
            source_chip_version: CHIP_VERSION.to_vec(),
            destination: write,
        }))
        .expect("the target is chosen");
    let Confirmation::Typed { expected, .. } = &pending.confirmation else {
        panic!("a typed confirmation");
    };
    assert_eq!(expected, "003:12", "the target, not the board being copied");
}

/// In a tab the act is a second pick. Until it is made nothing confirms, and once it
/// is the plan does, and once only.
#[test]
fn a_re_pick_confirms_a_plan_in_a_tab() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Repick);
    session.select_target(a_device("003", 12), a_device("003", 12));
    let Plan::Write(write) = a_plan_awaiting_a_coordinate(&a_device("003", 12)).plan else {
        panic!("a write plan");
    };
    session.pending = session.awaiting(Plan::Write(write));
    let pending = session.pending.as_mut().expect("a plan is waiting");
    assert!(
        matches!(pending.confirmation, Confirmation::Repicked { done: false }),
        "there is nothing to type in a tab"
    );
    assert!(!pending.can_confirm());
    assert!(session.confirm().is_none(), "and nothing is agreed to yet");

    let pending = session.pending.as_mut().expect("the plan stayed");
    pending.confirmation = Confirmation::Repicked { done: true };
    assert!(session.confirm().is_some());
    assert!(session.confirm().is_none(), "one pick buys one write");
}

/// Choosing a different board discards the plan, because the plan named the board
/// that was chosen before.
#[test]
fn choosing_a_different_board_throws_away_the_plan() {
    let mut session = a_session(vec![]);
    session.pending = Some(a_plan_awaiting_a_coordinate(&a_device("003", 12)));

    session.select_target(a_device("003", 14), a_device("003", 14));
    assert!(session.pending.is_none());
    assert!(
        session.target.flash.is_none() && matches!(session.target.table, Table::Unknown),
        "and nothing the last board said is carried across to this one"
    );
}

/// What a board answers is kept where the next frame can find it.
///
/// Three jobs run one after another over one scripted conversation. The test
/// therefore pins what a board is *asked*, and not only what the session did with
/// the answers. `partitions` reads the geometry again before it looks for a table,
/// because the geometry says where to look. The script includes that read.
#[test]
fn what_a_board_answers_is_remembered() {
    let mut steps = scripted_info(1); // Info: tags 1, 2
    steps.extend(scripted_chip_version(3)); // ChipVersion: tag 3
    steps.extend(scripted_info(4)); // Partitions asks the geometry first: tags 4, 5
    steps.extend(scripted_gpt(6, &a_boards_partitions())); // and then the table: tags 6, 7
    let mut session = a_session(steps);

    run(&mut session, Task::Info);
    assert_eq!(
        session.target.flash.as_ref().map(|flash| flash.size_bytes),
        Some(FLASH_SECTORS * 512)
    );

    run(&mut session, Task::ChipVersion);
    assert_eq!(
        session.target.chip_version.as_deref(),
        Some(&CHIP_VERSION[..])
    );

    run(&mut session, Task::Partitions);
    let table = session.target.table.get().expect("the board has a GPT");
    assert_eq!(table.names(), ["uboot", "trust", "boot"]);
}

/// A DFU board's partitions load through the GUI from its alt-settings, with no
/// flash read.
///
/// The agent is a DFU one and the script is empty, so a probe read would panic. A
/// passing test therefore proves the table came from the descriptors the agent
/// already held. This is the whole GUI path (start, run, harvest, store) over the
/// DFU backend. The aim dropdown and a plan read the partitions from the table it
/// stores.
#[test]
fn a_dfu_boards_partitions_load_from_its_alt_settings_through_the_gui() {
    let alts = vec![
        AltSetting {
            index: 0,
            name: "uboot".to_string(),
            size: Some(256 * 1024),
        },
        AltSetting {
            index: 1,
            name: "rootfs".to_string(),
            size: None,
        },
    ];

    let mut session = Session::new(ConfirmBy::Coordinate);
    session.devices_seen(vec![a_device("003", 12)], 0.0);
    session.select_target(a_device("003", 12), a_device("003", 12));
    // Transfer size 512, so a sector is 512 bytes; the script is empty on purpose.
    session.target.opened(FlashAgent::Dfu(DfuAgent::new(
        ScriptedTransport::new(vec![]),
        0,
        pyrographer_core::testing::dfu_capable(512),
        alts,
    )));

    run(&mut session, Task::Partitions);
    let table = session
        .target
        .table
        .get()
        .expect("a DFU board's alt-settings are its partition table");
    assert_eq!(table.format, TableFormat::DfuAltInfo);
    assert_eq!(table.names(), ["uboot", "rootfs"]);

    // The caps the aim form and the clone button gray on: DFU reads (so it
    // verifies) but addresses no raw LBA.
    let caps = session.target.caps.as_ref().expect("caps cached at open");
    assert!(caps.can_verify);
    assert!(!caps.can_address_raw_lba);

    // And core's sentence for that, which the partition table tools gray on and
    // draw, cached with the caps so a job holding the agent does not blank it.
    assert!(
        session
            .target
            .raw_lba_reason
            .is_some_and(|why| why.contains("named region")),
        "{:?}",
        session.target.raw_lba_reason
    );
}

/// The mode a person chose is the subcode the board is sent, and the report names
/// that mode.
///
/// Without this test, the GUI's selector could be drawn, read and ignored, and every
/// mode would reboot.
#[test]
fn the_chosen_reset_mode_reaches_the_wire() {
    for mode in ResetMode::ALL {
        let mut session = a_session(vec![
            cbw_with_subcode(1, 0, Direction::Out, Opcode::Reset, mode as u8, 0, 0),
            Step::Disconnect,
        ]);

        run(&mut session, Task::Reset { mode });

        let Some(Ok(Report::Reset { mode: reported })) = session.last else {
            panic!("{} should have been reported", mode.name());
        };
        assert_eq!(reported, mode);
        assert!(matches!(
            session.target.connection,
            Connection::Disconnected
        ));
    }
}

/// The medium a person chose is the subcode the board is sent, the switch is
/// confirmed by asking again, and the board stays open with the old medium's
/// geometry and table dropped.
#[test]
fn a_storage_switch_reaches_the_wire_and_drops_the_old_mediums_facts() {
    let mut session = a_session(
        [
            pyrographer_core::testing::scripted_switch_storage(1, 2),
            pyrographer_core::testing::scripted_storage_medium_of(2, &[0x04, 0, 0, 0]),
        ]
        .concat(),
    );
    session.target.flash = Some(FlashInfo {
        size_bytes: 1024,
        sector_size: 512,
        chip_id: None,
    });
    session.target.table = Table::Absent;

    run(
        &mut session,
        Task::SwitchStorage {
            medium: rockusb::StorageMedium::Sd0,
        },
    );

    assert!(
        matches!(
            session.last,
            Some(Ok(Report::StorageSwitched(rockusb::StorageMedium::Sd0)))
        ),
        "{:?}",
        session.last.as_ref().map(|outcome| outcome.as_ref().err())
    );
    assert!(session.target.connection.is_idle(), "the board stays open");
    assert!(session.target.flash.is_none());
    assert!(matches!(session.target.table, Table::Unknown));
}

/// A board that is rebooting has gone, and everything it reported describes a board
/// that is no longer there.
#[test]
fn resetting_a_board_closes_it() {
    let mut session = a_session(vec![
        cbw(1, 0, Direction::Out, Opcode::Reset, 0, 0),
        Step::Disconnect,
    ]);
    session.target.flash = Some(FlashInfo {
        size_bytes: 1024,
        sector_size: 512,
        chip_id: None,
    });

    run(
        &mut session,
        Task::Reset {
            mode: ResetMode::Reset,
        },
    );

    assert!(matches!(
        session.last,
        Some(Ok(Report::Reset {
            mode: ResetMode::Reset
        }))
    ));
    assert!(matches!(
        session.target.connection,
        Connection::Disconnected
    ));
    assert!(
        session.target.flash.is_none(),
        "and what it told us went with it"
    );
}

/// The bus is polled at rest and **never during a job**.
///
/// A job needs the bus quiet, and a person watching one needs the list to hold
/// still. A device list that reshuffles during a running write can move the row a
/// person is watching.
#[test]
fn the_bus_is_not_rescanned_while_a_job_is_running() {
    let mut session = a_session(one_window(0));
    let (sink, _) = a_sink();

    assert!(
        session.wants_rescan(2.0),
        "a second has gone by, and nothing is running"
    );

    let work = session
        .start(
            Task::Dump {
                lba: 0,
                sectors: 2048,
                sink,
                name: "dump.img".to_string(),
            },
            0.0,
            no_wake(),
        )
        .expect("the board is idle");

    assert!(
        !session.wants_rescan(100.0),
        "however long it runs for, the list holds still"
    );

    pollster::block_on(work.run());
    session.harvest();
    assert!(session.wants_rescan(100.0), "and moves again when it ends");
}

/// A board that has left the bus and is not open is forgotten.
///
/// Its row would otherwise name a device that is not there. A board that is still
/// *open* is left alone, because the agent decides whether it still works.
#[test]
fn a_board_that_leaves_the_bus_is_forgotten_unless_it_is_open() {
    let mut session = Session::new(ConfirmBy::Coordinate);
    session.devices_seen(vec![a_device("003", 12)], 0.0);
    session.select_target(a_device("003", 12), a_device("003", 12));

    session.devices_seen(Vec::new(), 1.0);
    assert!(
        session.target.device.is_none(),
        "it is not on the bus, and it was not open"
    );

    // The same board, opened this time.
    session.devices_seen(vec![a_device("003", 12)], 2.0);
    session.select_target(a_device("003", 12), a_device("003", 12));
    session.target.opened(an_agent(vec![]));

    session.devices_seen(Vec::new(), 3.0);
    assert!(
        session.target.device.is_some(),
        "an open board is not forgotten because a scan blinked"
    );
}

/// The download-boot control-OUT steps that a faithful upload of `payload` to
/// `index` makes: 4096-byte chunks, and an empty terminator for an exact multiple.
fn expect_control(index: u16, payload: &[u8]) -> Vec<Step> {
    let mut steps: Vec<Step> = payload
        .chunks(CHUNK_SIZE)
        .map(|chunk| Step::ExpectControlOut {
            request_type: 0x40,
            request: 0x0c,
            value: 0,
            index,
            data: chunk.to_vec(),
        })
        .collect();
    if payload.len().is_multiple_of(CHUNK_SIZE) {
        steps.push(Step::ExpectControlOut {
            request_type: 0x40,
            request: 0x0c,
            value: 0,
            index,
            data: Vec::new(),
        });
    }
    steps
}

/// A maskrom bootstrap runs without an agent, and forgets its board.
///
/// The upload uses control transfers to a board that is not a `FlashAgent`. When the
/// upload ends, the board re-enumerates. The session therefore hands nothing back,
/// forgets the maskrom device, and reports it bootstrapped.
#[test]
fn a_maskrom_bootstrap_uploads_the_loader_and_forgets_the_board() {
    let data_471 = vec![0x11u8; 100];
    let data_472 = vec![0x22u8; 50];
    let loader = LoaderImage {
        chip: None,
        code_471: vec![CodeBlob {
            name: "UsbHead".to_string(),
            data: data_471.clone(),
            delay_ms: 0,
        }],
        code_472: vec![CodeBlob {
            name: "Loader".to_string(),
            data: data_472.clone(),
            delay_ms: 0,
        }],
        flash_stages: Vec::new(),
        rc4_disabled: true,
        sign_flag: None,
    };

    let mut steps = expect_control(0x0471, &rkboot::download_payload(&data_471));
    steps.extend(expect_control(0x0472, &rkboot::download_payload(&data_472)));

    // A maskrom board, selected as the target but never opened as an agent.
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let mut maskrom = a_device("003", 12);
    maskrom.mode = Mode::Maskrom;
    maskrom.bcd_usb = 0x0200; // even: the BootROM is running
    session.devices_seen(vec![maskrom.clone()], 0.0);
    session.select_target(maskrom.clone(), maskrom.clone());

    let work = session
        .start_bootstrap(
            ScriptedTransport::new(steps),
            loader,
            None,
            Some(maskrom.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running, so a bootstrap can start");
    assert!(session.bootstrap.is_some(), "the bootstrap is in flight");
    assert!(
        session
            .start_bootstrap(
                ScriptedTransport::new(vec![]),
                a_bare_loader(),
                None,
                Some(maskrom.clone()),
                0.0,
                no_wake()
            )
            .is_none(),
        "a second bootstrap cannot start while one runs"
    );

    pollster::block_on(work.run());
    assert!(
        session.harvest_bootstrap(),
        "the upload ended, so it was harvested"
    );

    assert!(session.bootstrap.is_none(), "the bootstrap is done");
    assert!(
        session.target.device.is_none(),
        "the maskrom board is forgotten -- it re-enumerates as a different device"
    );
    assert!(
        matches!(session.last, Some(Ok(Report::Bootstrapped { .. }))),
        "and it is reported bootstrapped"
    );
}

/// A bootstrap forgets the board it uploaded to, and only that board.
///
/// Nothing stops a person re-pointing the slot while an upload runs. A maskrom board
/// is not a `FlashAgent`, so the target's connection reads `Disconnected` throughout
/// and every `Use` button stays live. Resetting the slot unconditionally at the end
/// of the upload would replace the whole `Board`, whatever it held by then. That
/// would drop a second board's identity while its agent is still held. The agent
/// would hold an open interface, or a disk under `O_EXCL`, with no panel drawn and
/// no way to close it.
///
/// The handle is therefore compared. This test runs the same upload twice: once with
/// the slot left where it was, and once with it re-pointed at another board partway
/// through.
#[test]
fn a_bootstrap_forgets_the_board_it_uploaded_to_and_leaves_any_other_alone() {
    fn run(repoint_to: Option<DeviceInfo>) -> Session<ScriptedTransport> {
        let data_471 = vec![0xa5; 8];
        let loader = LoaderImage {
            code_471: vec![CodeBlob {
                name: "471".to_string(),
                data: data_471.clone(),
                delay_ms: 0,
            }],
            code_472: Vec::new(),
            chip: None,
            flash_stages: Vec::new(),
            rc4_disabled: true,
            sign_flag: None,
        };
        let steps = expect_control(0x0471, &rkboot::download_payload(&data_471));

        let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
        let mut maskrom = a_device("003", 12);
        maskrom.mode = Mode::Maskrom;
        session.devices_seen(vec![maskrom.clone()], 0.0);
        session.select_target(maskrom.clone(), maskrom.clone());

        let work = session
            .start_bootstrap(
                ScriptedTransport::new(steps),
                loader,
                None,
                Some(maskrom.clone()),
                0.0,
                no_wake(),
            )
            .expect("nothing else is running");

        // The window in which the mistake happens: the upload is in flight and
        // the slot can still be re-pointed.
        if let Some(other) = repoint_to {
            assert!(
                session.select_target(other.clone(), other),
                "the slot is re-pointed while the upload runs"
            );
        }

        pollster::block_on(work.run());
        assert!(session.harvest_bootstrap(), "the upload ended");
        session
    }

    let left_alone = run(None);
    assert!(
        left_alone.target.device.is_none(),
        "the board that was uploaded to is forgotten -- it re-enumerates as a different device"
    );

    let other = a_device("003", 14);
    let repointed = run(Some(other.clone()));
    assert_eq!(
        repointed
            .target
            .device
            .as_ref()
            .and_then(Chosen::usb)
            .map(|device| device.device_address),
        Some(14),
        "a slot somebody re-pointed mid-upload keeps the board they pointed it at"
    );
}

/// A bootstrap holds the flow, so no verb starts on another board while it runs.
///
/// `start_bootstrap` refuses while a job runs, and this test pins the other half.
/// Without that guard, a person could point the target at a second board
/// mid-upload, open it, and start a verb. The harvest would then put that board's
/// agent back on a slot the bootstrap had emptied.
#[test]
fn no_job_starts_while_a_bootstrap_holds_the_flow() {
    let mut session = a_session(Vec::new());
    let work = session
        .start_bootstrap(
            ScriptedTransport::new(Vec::new()),
            a_bare_loader(),
            None,
            None,
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");

    assert!(
        session.start(Task::Info, 0.0, no_wake()).is_none(),
        "a verb cannot start while a bootstrap holds the flow"
    );
    assert!(
        session.target.connection.is_idle(),
        "and the board it would have used was not taken"
    );

    drop(work);
}

/// An Ingenic boot-ROM bootstrap identifies, uploads, and forgets its board.
///
/// This is the Ingenic counterpart of the maskrom bootstrap test. The upload sends
/// `VR_*` control transfers and bulk chunks to a board that is not a `FlashAgent`,
/// and reads the SoC magic on the way. On the `PROGRAM_START2` jump the board
/// re-enumerates. The session therefore hands nothing back, forgets the boot-ROM
/// device, and reports the magic it read for a person to pin.
#[test]
fn an_ingenic_bootstrap_identifies_uploads_and_forgets_the_board() {
    use pyrographer_core::bootstrap::ingenic::{IngenicLoader, Stage};
    use pyrographer_core::codec::ingenic_boot;

    const MAGIC: [u8; 8] = *b"T31\0\0\0\0\0";

    let stage1 = Stage {
        name: "spl".to_string(),
        data: vec![0x11u8; 100],
        load_address: 0x8000_0000,
        entry_address: 0x8000_0000,
        settle_ms: 0, // no real sleep in a test
    };
    let stage2 = Stage {
        name: "uboot".to_string(),
        data: vec![0x22u8; 50],
        load_address: 0x8010_0000,
        entry_address: 0x8010_0000,
        settle_ms: 0,
    };
    let loader = IngenicLoader {
        stage1: stage1.clone(),
        stage2: Some(stage2.clone()),
    };

    // The conversation a faithful bootstrap makes, with a boot ROM that answers
    // every read: core's own script, so the two cannot drift apart.
    let identity = pyrographer_core::codec::ingenic_boot::BootRomIdentity {
        cpu: ingenic_boot::CpuInfo::parse(&MAGIC).unwrap(),
        soc_id: Some(0x0003_1000),
        efuse: Some(vec![0; ingenic_boot::EFUSE_WINDOW_LEN]),
    };
    let steps = pyrographer_core::testing::ingenic_bootstrap_steps(&loader, &identity);

    // A boot-ROM board, selected as the target but never opened as an agent.
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let mut bootrom = a_device("003", 12);
    bootrom.vendor = Vendor::Ingenic;
    bootrom.vendor_id = 0xa108;
    bootrom.product_id = 0xc309;
    bootrom.mode = Mode::BootRom;
    session.devices_seen(vec![bootrom.clone()], 0.0);
    session.select_target(bootrom.clone(), bootrom.clone());

    let work = session
        .start_ingenic_bootstrap(
            ScriptedTransport::new(steps),
            loader,
            Some(bootrom.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running, so a bootstrap can start");
    assert!(
        session.ingenic_bootstrap.is_some(),
        "the bootstrap is in flight"
    );

    pollster::block_on(work.run());
    assert!(
        session.harvest_ingenic_bootstrap(0.0),
        "the upload ended, so it was harvested"
    );

    assert!(session.ingenic_bootstrap.is_none(), "the bootstrap is done");
    assert!(
        session.target.device.is_none(),
        "the boot-ROM board is forgotten -- it re-enumerates as a DFU gadget"
    );
    let Some(Ok(Report::IngenicBootstrapped(reported))) = &session.last else {
        panic!("expected a bootstrapped report carrying the identity");
    };
    assert_eq!(
        reported.cpu.magic, MAGIC,
        "the SoC magic rode out on the report"
    );
    assert_eq!(reported, &identity, "and the rest of the identity with it");
}

/// What a bootstrap's boot ROM said goes to the DFU gadget that comes up on the
/// same port, and to nothing else. It lasts until that gadget leaves the bus.
#[test]
fn a_bootstrap_carries_its_identity_to_the_gadget_on_its_port() {
    use pyrographer_core::agent::DfuAgent;
    use pyrographer_core::bootstrap::ingenic::{IngenicLoader, Stage};
    use pyrographer_core::codec::ingenic_boot::{self, BootRomIdentity, CpuInfo};

    let loader = IngenicLoader {
        stage1: Stage {
            name: "spl".to_string(),
            data: vec![0x11u8; 64],
            load_address: 0x8000_1000,
            entry_address: 0x8000_1000,
            settle_ms: 0,
        },
        stage2: None,
    };
    let identity = BootRomIdentity {
        cpu: CpuInfo::parse(b"T31V\0\0\0\0").unwrap(),
        soc_id: Some(0x0003_1000),
        efuse: Some(vec![0; ingenic_boot::EFUSE_WINDOW_LEN]),
    };

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let mut bootrom = a_device("003", 12);
    bootrom.vendor = Vendor::Ingenic;
    bootrom.vendor_id = 0xa108;
    bootrom.product_id = 0xc309;
    bootrom.mode = Mode::BootRom;
    bootrom.port_chain = vec![1, 4];
    session.devices_seen(vec![bootrom.clone()], 0.0);

    let work = session
        .start_ingenic_bootstrap(
            ScriptedTransport::new(pyrographer_core::testing::ingenic_bootstrap_steps(
                &loader, &identity,
            )),
            loader,
            Some(bootrom.clone()),
            0.0,
            no_wake(),
        )
        .expect("a bootstrap can start");
    pollster::block_on(work.run());
    assert!(session.harvest_ingenic_bootstrap(10.0));
    assert!(
        session.carried.is_some(),
        "the identity is bound to the port"
    );

    // The gadget comes up on the same port, at a new address.
    let mut gadget = a_device("003", 13);
    gadget.vendor = Vendor::Ingenic;
    gadget.vendor_id = 0xa108;
    gadget.product_id = 0x4d44;
    gadget.mode = Mode::Dfu;
    gadget.port_chain = vec![1, 4];
    session.devices_seen(vec![gadget.clone()], 15.0);

    let dfu = || {
        FlashAgent::Dfu(DfuAgent::new(
            ScriptedTransport::new(vec![]),
            0,
            pyrographer_core::testing::dfu_capable(64),
            Vec::new(),
        ))
    };
    let mut agent = dfu();
    session.carry_into(&mut agent, Some(&gadget));
    let reply = pollster::block_on(agent.chip_version()).expect("no device read");
    assert_eq!(
        reply,
        identity.gate_bytes(),
        "the gadget carries what the ROM said"
    );

    // A gadget on another port gets nothing.
    let mut elsewhere = gadget.clone();
    elsewhere.port_chain = vec![2];
    let mut other = dfu();
    session.carry_into(&mut other, Some(&elsewhere));
    assert!(pollster::block_on(other.chip_version()).unwrap().is_empty());

    // A second board swapped onto the same port, while a job held off the scan,
    // comes up at another address. The port is right, and the gadget is not the one
    // the boot ROM was asked about.
    let mut swapped = gadget.clone();
    swapped.device_address += 1;
    let mut other = dfu();
    session.carry_into(&mut other, Some(&swapped));
    assert!(
        pollster::block_on(other.chip_version()).unwrap().is_empty(),
        "a board that took the gadget's port inherits nothing"
    );

    // Once the gadget has left the bus, the identity is gone with it.
    session.devices_seen(Vec::new(), 20.0);
    assert!(
        session.carried.is_none(),
        "the gadget left, and took the identity"
    );
}

/// A carried identity whose gadget never appears is dropped once it has had its
/// chance.
#[test]
fn a_carried_identity_with_no_gadget_is_dropped_in_time() {
    use pyrographer_core::bootstrap::ingenic::CarriedIdentity;
    use pyrographer_core::codec::ingenic_boot::{BootRomIdentity, CpuInfo};

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let mut bootrom = a_device("003", 12);
    bootrom.vendor = Vendor::Ingenic;
    bootrom.mode = Mode::BootRom;
    bootrom.port_chain = vec![1, 4];
    let identity = BootRomIdentity::from_cpu(CpuInfo::parse(b"T31V\0\0\0\0").unwrap());
    session.carried = Some(crate::state::Carried {
        identity: CarriedIdentity::bind(&bootrom, identity).unwrap(),
        since: 0.0,
        gadget: None,
        left: false,
    });

    session.devices_seen(Vec::new(), 30.0);
    assert!(session.carried.is_some(), "still waiting for the gadget");
    session.devices_seen(Vec::new(), crate::state::CARRY_WAIT_SECONDS + 1.0);
    assert!(session.carried.is_none(), "it never came");

    // A boot ROM on the port again, after the first had left, is the board resetting
    // or another board plugged in there. The identity is not known to be its own.
    let identity = BootRomIdentity::from_cpu(CpuInfo::parse(b"T31V\0\0\0\0").unwrap());
    session.carried = Some(crate::state::Carried {
        identity: CarriedIdentity::bind(&bootrom, identity).unwrap(),
        since: 0.0,
        gadget: None,
        left: false,
    });
    session.devices_seen(vec![bootrom.clone()], 1.0);
    assert!(session.carried.is_some(), "the one that was bootstrapped");
    session.devices_seen(Vec::new(), 2.0);
    session.devices_seen(vec![bootrom], 3.0);
    assert!(session.carried.is_none(), "another has come up since");
}

/// A loader with nothing to upload, for the second-start refusal in
/// `a_maskrom_bootstrap_uploads_the_loader_and_forgets_the_board`.
fn a_bare_loader() -> LoaderImage {
    LoaderImage {
        chip: None,
        code_471: vec![CodeBlob {
            name: "UsbHead".to_string(),
            data: vec![0u8; 8],
            delay_ms: 0,
        }],
        code_472: vec![],
        flash_stages: Vec::new(),
        rc4_disabled: true,
        sign_flag: None,
    }
}

/// A recovery file, as a person picks one.
fn a_blob(bytes: Vec<u8>) -> PickedBlob {
    PickedBlob {
        name: "blob.bin".to_string(),
        bytes,
    }
}

/// The recovery agent's main prompt, which an agent file carries and the agent
/// prints.
const AGENT_PROMPT: &[u8] = b"select the function to test: ";

/// A recovery agent as the plan checks one: headered, with its menu in it.
fn a_recovery_agent() -> Vec<u8> {
    let mut body = b"agent ".to_vec();
    body.extend_from_slice(AGENT_PROMPT);
    body.extend_from_slice(&[0xa9; 120]);
    splhdr::build(&body)
}

/// A U-Boot payload: a FIT, so it begins with the devicetree magic.
fn a_fit() -> Vec<u8> {
    let mut fit = vec![0xd0, 0x0d, 0xfe, 0xed];
    fit.extend((0..300u32).map(|i| (i * 13) as u8));
    fit
}

/// The steps a receiver plays for a clean XMODEM send of `data`: an `ACK` for
/// every 128-byte block and for the `EOT`.
///
/// It is the same conversation core's `recovery` tests script, so the bytes this
/// asserts are the bytes a real recovery sends.
fn acked(data: &[u8]) -> Vec<SerialStep> {
    let mut steps = Vec::new();
    for (i, chunk) in data.chunks(128).enumerate() {
        steps.push(SerialStep::ExpectTx(xmodem::block(
            xmodem::BlockSize::Small,
            (i + 1) as u8,
            chunk,
        )));
        steps.push(SerialStep::Rx(vec![xmodem::ACK]));
    }
    steps.push(SerialStep::ExpectTx(vec![xmodem::EOT]));
    steps.push(SerialStep::Rx(vec![xmodem::ACK]));
    steps
}

/// The BootROM asking for a file with a run of `C`s, and taking `image`.
fn rom_takes(image: &[u8]) -> Vec<SerialStep> {
    let mut steps = vec![SerialStep::Rx(b"(C)StarFive\r\nCCCCCCCCCCCC".to_vec())];
    steps.extend(acked(image));
    steps
}

/// The agent's menu, ending at its prompt.
fn agent_menu() -> SerialStep {
    let mut menu = b"\r\n0: update 2ndboot/SPL in flash\r\n5: exit\r\n".to_vec();
    menu.extend_from_slice(AGENT_PROMPT);
    SerialStep::Rx(menu)
}

/// The agent writing a U-Boot payload under menu entry 2, start to finish, and
/// halting.
fn agent_writes_uboot(uboot: &[u8]) -> Vec<SerialStep> {
    let mut steps = vec![
        agent_menu(),
        SerialStep::ExpectTx(b"\r".to_vec()),
        agent_menu(),
        SerialStep::ExpectTx(b"2\r".to_vec()),
        SerialStep::Rx(b"2\r\nsend file by xmodem\r\nCCCCCCCCCCCC".to_vec()),
    ];
    steps.extend(acked(uboot));
    steps.push(SerialStep::Rx(
        b"updata first section\r\n....\r\nupdata success\r\n".to_vec(),
    ));
    steps.push(agent_menu());
    steps.push(SerialStep::ExpectTx(b"\r".to_vec()));
    steps.push(agent_menu());
    steps.push(SerialStep::ExpectTx(b"5\r".to_vec()));
    steps.push(SerialStep::Rx(b"5\r\nEND OF SECONDBOOT\r\n".to_vec()));
    steps
}

/// Type `what` into a waiting recovery plan's port confirmation.
fn type_recovery_port(session: &mut Session<ScriptedTransport>, what: &str) {
    let pending = session
        .recovery
        .pending
        .as_mut()
        .expect("a recovery plan is waiting");
    let Confirmation::Typed { typed, .. } = &mut pending.confirmation else {
        panic!("the native window asks for the port");
    };
    *typed = what.to_string();
}

/// A confirmed recovery, minted through the whole gate (plan, type the port,
/// confirm), for a test that needs one to hand to `start_recovery`.
fn a_confirmed_recovery() -> RomTask {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_agent(Some(a_blob(a_recovery_agent())));
    session.set_recovery_uboot(Some(a_blob(a_fit())));
    session
        .plan_recovery("/dev/ttyUSB0".to_string())
        .expect("a plan");
    type_recovery_port(&mut session, "/dev/ttyUSB0");
    let (_, request, confirmed) = session.confirm_recovery().expect("the port was typed");
    RomTask::Recover { request, confirmed }
}

/// The StarFive recovery flow, end to end, with neither a board nor a window.
///
/// Files are picked, and a plan is made without touching a serial line. The port is
/// typed to confirm, and the recovery runs against a scripted serial that asserts
/// every byte. The agent goes to the ROM once it asks, U-Boot goes under menu
/// entry `2` once the agent asks, and the agent is halted with `5`. What the agent
/// printed is kept after the job, because its own words are the account of a write.
///
/// This test pins the state wiring (plan, confirm, start, harvest), and core's
/// `recovery` tests pin the conversation. Together they pin that the GUI sends
/// exactly the bytes a recovery requires.
#[test]
fn a_recovery_plans_confirms_and_runs_against_a_scripted_serial() {
    let agent = a_recovery_agent();
    let uboot = a_fit();

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_agent(Some(a_blob(agent.clone())));
    session.set_recovery_uboot(Some(a_blob(uboot.clone())));

    session
        .plan_recovery("/dev/ttyUSB0".to_string())
        .expect("a plan");

    {
        let pending = session
            .recovery
            .pending
            .as_ref()
            .expect("a plan is waiting");
        assert!(
            !pending.plan.verified,
            "a StarFive recovery is never verified"
        );
        assert_eq!(pending.port, "/dev/ttyUSB0");
        assert_eq!(pending.plan.stages.len(), 1);
        assert_eq!(pending.plan.stages[0].menu_option, 2);
        assert_eq!(pending.plan.stages[0].offset, 0x10_0000);
    }

    type_recovery_port(&mut session, "/dev/ttyUSB0");
    let (port, request, confirmed) = session.confirm_recovery().expect("the port was typed");
    assert_eq!(port, "/dev/ttyUSB0", "the port is handed back to open");

    let mut steps = rom_takes(&agent);
    steps.extend(agent_writes_uboot(&uboot));
    let serial = ScriptedSerial::new(steps);

    let work = session
        .start_recovery(
            serial,
            RomTask::Recover { request, confirmed },
            0.0,
            no_wake(),
        )
        .expect("nothing else is running, so a recovery can start");
    assert!(session.recovery.job.is_some(), "the recovery is in flight");

    assert!(
        session
            .start_recovery(
                ScriptedSerial::new(vec![]),
                a_confirmed_recovery(),
                0.0,
                no_wake(),
            )
            .is_none(),
        "a second StarFive job cannot start while one runs"
    );

    pollster::block_on(work.run());
    assert!(
        session.harvest_recovery(),
        "the recovery ended, so it was harvested"
    );
    assert!(session.recovery.job.is_none(), "the recovery is done");
    assert!(
        matches!(session.last, Some(Ok(Report::Recovered))),
        "and it is reported recovered"
    );
    assert!(
        session.recovery.transcript.contains("updata success"),
        "the agent's words are kept: {}",
        session.recovery.transcript
    );

    // The transfer is kept beside them, block for block as the script played it:
    // the agent to the ROM, then U-Boot to the agent, every block sent once and
    // accepted once.
    let mut expected = clean_transfer(&agent);
    expected.extend(clean_transfer(&uboot));
    assert_eq!(session.recovery.transfer, expected.join("\n"));
}

/// The transfer lines a clean XMODEM send of `data` shows, in 128-byte blocks.
///
/// They are written out here rather than built from core's events, so the test
/// pins the words the window shows.
fn clean_transfer(data: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    for (index, chunk) in data.chunks(128).enumerate() {
        let frame = format!("block {} ({} bytes)", index + 1, chunk.len());
        lines.push(format!("sent {frame}"));
        lines.push(format!("{frame} accepted"));
    }
    lines.push("sent the end of the file (EOT)".to_string());
    lines.push("the end of the file (EOT) accepted".to_string());
    lines
}

/// A recovery plan refuses what it can before a serial line is opened.
///
/// It refuses a plan with no agent, with nothing to write, with no port named, and
/// with an SPL whose backup copy would land in a U-Boot nobody is writing. Each is
/// a usage problem the plan catches, not a failure a board reports.
#[test]
fn planning_a_recovery_refuses_what_it_should() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);

    // No agent.
    assert!(matches!(
        session.plan_recovery("/dev/ttyUSB0".to_string()),
        Err(Error::InvalidRequest(_))
    ));

    // An agent, but nothing to write.
    session.set_recovery_agent(Some(a_blob(a_recovery_agent())));
    assert!(matches!(
        session.plan_recovery("/dev/ttyUSB0".to_string()),
        Err(Error::InvalidRequest(_))
    ));

    // An SPL alone, whose backup copy would break the U-Boot on the board.
    session.set_recovery_spl(Some(a_blob(vec![0x5a; 64])));
    assert!(matches!(
        session.plan_recovery("/dev/ttyUSB0".to_string()),
        Err(Error::InvalidRequest(_))
    ));

    // Something to write, but no port.
    session.set_recovery_uboot(Some(a_blob(a_fit())));
    assert!(matches!(
        session.plan_recovery("   ".to_string()),
        Err(Error::InvalidRequest(_))
    ));

    // All of it: a plan, and nothing was refused.
    session
        .plan_recovery("/dev/ttyUSB0".to_string())
        .expect("a plan");
    assert!(session.recovery.pending.is_some());
}

/// The serial flow has the same two guards as the USB write gate.
///
/// Changing any recovery input discards a plan made against the old files. A port
/// typed wrong confirms nothing and leaves the plan on the screen.
#[test]
fn a_recovery_plan_is_thrown_away_by_a_changed_file_and_confirms_nothing_on_a_wrong_port() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_agent(Some(a_blob(a_recovery_agent())));
    session.set_recovery_uboot(Some(a_blob(a_fit())));
    session
        .plan_recovery("/dev/ttyUSB0".to_string())
        .expect("a plan");

    // A port typed wrong confirms nothing, and the plan stays.
    type_recovery_port(&mut session, "/dev/ttyUSB1");
    assert!(session.confirm_recovery().is_none());
    assert!(
        session.recovery.pending.is_some(),
        "the plan is still on the screen"
    );

    // Changing any file throws the plan away: it described a write of the old ones.
    session.set_recovery_spl(Some(a_blob(vec![0x5au8; 16])));
    assert!(
        session.recovery.pending.is_none(),
        "the plan described a write of the old files, and these are not those files"
    );
}

/// The RAM boot, end to end, with neither a board nor a window.
///
/// It needs no plan screen and no confirmation, because it writes nothing. Its
/// files are checked when it is prepared, and it runs against a scripted serial
/// that prints what the ROM, the SPL and U-Boot print and asserts every byte sent:
/// the SPL to the ROM, U-Boot to the SPL by YMODEM, and the Ctrl-C that stops the
/// countdown. It is reported as booted, and U-Boot's text is kept.
#[test]
fn a_ram_boot_runs_against_a_scripted_serial_and_stops_at_the_prompt() {
    let spl = vec![0x5au8; 64];
    let uboot = a_fit();

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_spl(Some(a_blob(spl.clone())));
    session.set_recovery_uboot(Some(a_blob(uboot.clone())));
    let boot = session
        .prepare_ram_boot("/dev/ttyUSB0", "=> ")
        .expect("both files, and a port");

    let mut steps = rom_takes(&splhdr::build(&spl));
    steps.push(SerialStep::Rx(
        b"U-Boot SPL 2025.10\r\nTrying to boot from UART\r\nC".to_vec(),
    ));
    steps.push(SerialStep::ExpectTx(xmodem::ymodem_header(
        "u-boot.itb",
        uboot.len() as u64,
    )));
    steps.push(SerialStep::Rx(vec![xmodem::ACK, xmodem::CRC_REQUEST]));
    steps.push(SerialStep::ExpectTx(xmodem::block(
        xmodem::BlockSize::Large,
        1,
        &uboot,
    )));
    steps.push(SerialStep::Rx(vec![xmodem::ACK]));
    steps.push(SerialStep::ExpectTx(vec![xmodem::EOT]));
    steps.push(SerialStep::Rx(vec![
        xmodem::ACK,
        xmodem::ACK,
        xmodem::CRC_REQUEST,
    ]));
    steps.push(SerialStep::ExpectTx(xmodem::ymodem_end()));
    steps.push(SerialStep::Rx(vec![xmodem::ACK]));
    steps.push(SerialStep::Rx(
        b"U-Boot 2025.10\r\nHit any key to stop autoboot:  2 ".to_vec(),
    ));
    steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
    steps.push(SerialStep::Rx(b"\r\n=> ".to_vec()));
    let serial = ScriptedSerial::new(steps);

    let work = session
        .start_recovery(serial, RomTask::StarfiveRamBoot(boot), 0.0, no_wake())
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_recovery());
    assert!(
        matches!(session.last, Some(Ok(Report::UartBooted))),
        "it is reported booted"
    );
    assert!(
        session
            .recovery
            .transcript
            .contains("Trying to boot from UART"),
        "{}",
        session.recovery.transcript
    );

    // The YMODEM batch reads as one: the header, U-Boot's one block, its end, and
    // the block that ends the batch.
    let transfer = &session.recovery.transfer;
    for line in [
        "sent the header block",
        "the header block accepted",
        "block 1 (304 bytes) accepted",
        "the block that ends the batch accepted",
    ] {
        assert!(transfer.contains(line), "{line:?} in {transfer}");
    }
}

/// A RAM boot refuses before the port is opened: with no port, with a file
/// missing, and with the SPL and U-Boot given in each other's place.
#[test]
fn preparing_a_ram_boot_refuses_what_it_should() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_spl(Some(a_blob(vec![0x5a; 64])));
    assert!(
        session.prepare_ram_boot("/dev/ttyUSB0", "=> ").is_err(),
        "no U-Boot"
    );

    session.set_recovery_uboot(Some(a_blob(a_fit())));
    assert!(session.prepare_ram_boot(" ", "=> ").is_err(), "no port");
    session
        .prepare_ram_boot("/dev/ttyUSB0", "=> ")
        .expect("both files and a port");

    session.set_recovery_spl(Some(a_blob(a_fit())));
    session.set_recovery_uboot(Some(a_blob(vec![0x5a; 64])));
    assert!(
        matches!(
            session.prepare_ram_boot("/dev/ttyUSB0", "=> "),
            Err(Error::InvalidRequest(_))
        ),
        "the two files swapped"
    );
}

/// A MediaTek RAM boot, end to end, with neither a board nor a window.
///
/// Like the StarFive one, it needs no plan screen. Its files are checked when it is
/// prepared, and it runs against core's scripted MediaTek board, which asserts
/// every byte: the handshake, BL2 checked by the BootROM's checksum, the FIP in
/// packets, and the Ctrl-C that stops the countdown. It is reported booted with
/// what the BootROM said the chip is, and the transfer log reads step by step.
#[test]
fn a_mediatek_ram_boot_runs_against_a_scripted_serial_and_stops_at_the_prompt() {
    use pyrographer_core::bootstrap::mediatek::{self, testing};

    let chip = mediatek::Chip::parse("mt7986").unwrap();
    let (bl2, fip) = (testing::bl2(), testing::fip());
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_bl2(Some(a_blob(bl2.clone())));
    session.set_recovery_fip(Some(a_blob(fip.clone())));
    let boot = session
        .prepare_mediatek_boot(
            "/dev/ttyUSB0",
            chip,
            mediatek::Rates::default(),
            testing::PROMPT,
        )
        .expect("both files, and a port");

    let serial = ScriptedSerial::new(testing::whole_boot(&bl2, &fip, mediatek::Rates::default()));
    let work = session
        .start_recovery(serial, RomTask::MediatekRamBoot(boot), 0.0, no_wake())
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_recovery());

    let Some(Ok(Report::MediatekBooted {
        identity,
        console_baud,
    })) = &session.last
    else {
        panic!("it is reported booted: {:?}", session.last.is_some());
    };
    assert_eq!(identity.hw_code, 0x7986);
    assert_eq!(*console_baud, 115_200);
    assert!(
        session
            .recovery
            .transcript
            .contains("Starting UART download handshake"),
        "{}",
        session.recovery.transcript
    );

    let transfer = &session.recovery.transfer;
    for line in [
        "the BootROM answered the handshake",
        "the BootROM moved the line to 460800 baud",
        "BL2 moved the line to 921600 baud",
        "FIP packet 2 accepted",
        "the line is back at 115200 baud, the console's rate",
    ] {
        assert!(transfer.contains(line), "{line:?} in {transfer}");
    }
}

/// A MediaTek RAM boot refuses before the port is opened: with no port, with a
/// file missing, and with BL2 and the FIP given in each other's place.
#[test]
fn preparing_a_mediatek_boot_refuses_what_it_should() {
    use pyrographer_core::bootstrap::mediatek::{self, testing};

    let chip = mediatek::Chip::parse("mt7986").unwrap();
    let rates = mediatek::Rates::default();
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.set_recovery_bl2(Some(a_blob(testing::bl2())));
    assert!(
        session
            .prepare_mediatek_boot("/dev/ttyUSB0", chip, rates, "=> ")
            .is_err(),
        "no FIP"
    );

    session.set_recovery_fip(Some(a_blob(testing::fip())));
    assert!(
        session
            .prepare_mediatek_boot(" ", chip, rates, "=> ")
            .is_err(),
        "no port"
    );
    session
        .prepare_mediatek_boot("/dev/ttyUSB0", chip, rates, "=> ")
        .expect("both files and a port");

    session.set_recovery_bl2(Some(a_blob(testing::fip())));
    session.set_recovery_fip(Some(a_blob(testing::bl2())));
    assert!(
        matches!(
            session.prepare_mediatek_boot("/dev/ttyUSB0", chip, rates, "=> "),
            Err(Error::InvalidRequest(_))
        ),
        "the two files swapped"
    );
}

/// The serial line a console test runs over: the defaults, on a named port.
fn a_console_line() -> ConsoleLine {
    ConsoleLine {
        port: "/dev/ttyUSB0".to_string(),
        baud: 115_200,
        prompt: pyrographer_core::uboot::DEFAULT_PROMPT.to_string(),
        reads: 8,
        interrupt_at: InterruptAt::Start,
        interrupt_keys: InterruptKeys::default(),
    }
}

/// Run a console task to completion against a scripted serial, and harvest it.
fn run_console(
    session: &mut Session<ScriptedTransport>,
    steps: Vec<SerialStep>,
    task: ConsoleTask,
) {
    let work = session
        .start_console(
            ScriptedSerial::new(steps),
            &a_console_line(),
            task,
            0.0,
            no_wake(),
        )
        .expect("nothing else is running, so a session can start");
    pollster::block_on(work.run());
    assert!(
        session.harvest_console(),
        "the session ended, so it was harvested"
    );
}

/// What a console puts back once Enter follows the echo of a typed command: the
/// line end, the output, and the next prompt.
fn answered(output: &str) -> SerialStep {
    SerialStep::Rx(format!("\r\n{output}=> ").into_bytes())
}

/// The passive watch, end to end, with neither a board nor a window.
///
/// A node prints its verdict to the console and the host reads it. The watch needs
/// no prompt and no echo handling, and uses no login or credentials.
#[test]
fn a_console_watch_reports_what_appeared_and_keeps_the_transcript() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);

    run_console(
        &mut session,
        vec![
            SerialStep::Rx(b"[    0.00] booting\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Rx(b"selftest: PASS\r\n".to_vec()),
        ],
        ConsoleTask::Watch {
            expect: vec![b"PASS".to_vec()],
            fail: vec![b"FAIL".to_vec()],
        },
    );

    let Some(Ok(Report::Console(ConsoleReport::Watched(watched)))) = &session.last else {
        panic!(
            "a watch reports what appeared: {:?}",
            session.last.is_some()
        );
    };
    assert_eq!(watched.seen, pyrographer_core::console::Seen::Expected);
    assert_eq!(watched.pattern, b"PASS");

    // The transcript outlives the job that read it, because a console's answer is
    // what it printed.
    assert!(session.console.job.is_none());
    assert!(
        session.console.transcript.contains("selftest: PASS"),
        "{}",
        session.console.transcript
    );
}

/// A failure pattern is a **finding, not a fault**.
///
/// The board answered, and what it said is what the watch was looking for. The
/// failure comes back as a report rather than an error, and the front-end decides
/// what to make of it.
#[test]
fn a_watched_failure_is_reported_rather_than_raised() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);

    run_console(
        &mut session,
        vec![SerialStep::Rx(b"stage1: FAIL\r\nstage2: PASS\r\n".to_vec())],
        ConsoleTask::Watch {
            expect: vec![b"PASS".to_vec()],
            fail: vec![b"FAIL".to_vec()],
        },
    );

    let Some(Ok(Report::Console(ConsoleReport::Watched(watched)))) = &session.last else {
        panic!("the failure is a report");
    };
    assert_eq!(
        watched.seen,
        pyrographer_core::console::Seen::Failed,
        "the FAIL came first in the stream, so it is what is reported"
    );
}

/// The boot override through the whole gate, and the bytes it puts on the wire.
///
/// The plan is produced by *asking the board*, so it arrives as a job's result. It
/// becomes a screen, not an entry in `session.last`. Confirming it runs the override
/// over the line the plan was asked over. The scripted serial asserts every byte:
/// `setenv` and `boot`, and **no `saveenv`**.
#[test]
fn a_boot_override_plans_confirms_and_sets_the_order_without_saving_it() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);

    // The dry run: interrupt the autoboot, ask what it boots from now.
    run_console(
        &mut session,
        vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::ExpectTx(b"printenv boot_targets".to_vec()),
            SerialStep::Rx(b"printenv boot_targets".to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
            answered("boot_targets=mmc1 usb0\r\n"),
        ],
        ConsoleTask::PlanBoot("mmc0".to_string()),
    );

    let pending = session
        .console
        .pending
        .as_ref()
        .expect("the plan is a screen waiting to be agreed to");
    assert_eq!(pending.plan.current.as_deref(), Some("mmc1 usb0"));
    assert_eq!(pending.plan.targets, "mmc0");
    assert!(!pending.plan.persistent, "the environment stays in RAM");
    assert_eq!(pending.line.port, "/dev/ttyUSB0");
    assert!(
        session.last.is_none(),
        "a plan is a screen, not something that happened"
    );

    let (line, confirmed) = session.confirm_boot().expect("a plain yes");
    assert_eq!(
        line,
        a_console_line(),
        "the override runs over the line the plan was asked over, not over whatever a form says \
         now"
    );

    // The override: interrupt again (the board is at its prompt), set, boot. Every
    // written byte is asserted, so a `saveenv` slipped in here would fail.
    run_console(
        &mut session,
        vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::ExpectTx(b"setenv boot_targets mmc0".to_vec()),
            SerialStep::Rx(b"setenv boot_targets mmc0".to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
            answered(""),
            SerialStep::ExpectTx(b"boot".to_vec()),
            SerialStep::Rx(b"boot".to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::Rx(b"\r\nstarting USB...\r\n".to_vec()),
            // The drain that follows a `boot`, spent on a line that has gone quiet.
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ],
        ConsoleTask::Boot(confirmed),
    );

    assert!(
        matches!(
            &session.last,
            Some(Ok(Report::Console(ConsoleReport::Booted(targets)))) if targets == "mmc0"
        ),
        "the board is booting from the order that was set"
    );
    assert!(session.console.pending.is_none(), "the plan is spent");
}

/// A boot override nobody agreed to mints nothing, and a dismissed plan leaves
/// nothing behind.
///
/// The confirmation is a plain yes. There is no coordinate to type, because an
/// override has no second board and destroys nothing.
#[test]
fn a_boot_override_that_is_dismissed_mints_nothing() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    assert!(
        session.confirm_boot().is_none(),
        "there is no plan to say yes to"
    );

    run_console(
        &mut session,
        vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::ExpectTx(b"printenv boot_targets".to_vec()),
            SerialStep::Rx(b"printenv boot_targets".to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
            answered("boot_targets=mmc1 usb0\r\n"),
        ],
        ConsoleTask::PlanBoot("mmc0".to_string()),
    );
    assert!(session.console.pending.is_some());

    session.dismiss_boot_plan();
    assert!(session.console.pending.is_none());
    assert!(session.confirm_boot().is_none());
}

/// What the host sends for one SysRq key: a BREAK, the pause after it, and the key.
fn a_sysrq_key(key: u8) -> Vec<SerialStep> {
    vec![
        SerialStep::Break(pyrographer_core::terminal::BREAK_HOLD),
        SerialStep::Timeout,
        SerialStep::ExpectTx(vec![key]),
    ]
}

/// A reboot of the board's Linux through the whole gate, and the bytes it puts on
/// the wire.
///
/// The plan needs nothing from the board, so it is on screen before any port opens.
/// A plain yes mints the consent and hands back the line the plan was made for. The
/// session sends `s`, `u` and `b`, each after its own BREAK and only after the
/// kernel answered the key before, then stops the bootloader and ends at its
/// prompt. The scripted serial asserts every byte, so nothing follows the prompt.
#[test]
fn a_linux_reboot_is_agreed_to_before_the_port_opens_and_ends_at_the_prompt() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    assert!(
        session.confirm_reboot().is_none(),
        "there is no reboot to say yes to"
    );

    session.plan_reboot(a_console_line());
    assert!(
        session.console.is_active(),
        "a reboot waiting holds the section open"
    );
    assert!(session.console.job.is_none(), "and nothing has run");

    let (line, confirmed) = session.confirm_reboot().expect("a plain yes");
    assert_eq!(
        line,
        a_console_line(),
        "the reboot runs over the line it was planned for"
    );
    assert!(session.console.reboot.is_none(), "the plan is spent");

    let mut steps = a_sysrq_key(b's');
    steps.push(SerialStep::Rx(
        b"[ 812.40] sysrq: Emergency Sync\r\n[ 812.52] Emergency Sync complete\r\n".to_vec(),
    ));
    steps.extend(a_sysrq_key(b'u'));
    steps.push(SerialStep::Rx(
        b"[ 813.10] sysrq: Emergency Remount R/O\r\n[ 813.31] Emergency Remount complete\r\n"
            .to_vec(),
    ));
    steps.extend(a_sysrq_key(b'b'));
    steps.push(SerialStep::Rx(b"[ 813.90] sysrq: Resetting\r\n".to_vec()));
    steps.extend([
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"\r\nU-Boot 2026.10\r\nHit any key to stop autoboot:  2 ".to_vec()),
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"\r\n=> ".to_vec()),
    ]);
    run_console(&mut session, steps, ConsoleTask::RebootLinux(confirmed));

    let Some(Ok(Report::Console(ConsoleReport::Rebooted(rebooted)))) = &session.last else {
        panic!("the reboot reports what the kernel answered");
    };
    assert_eq!(
        rebooted.describe(),
        "The kernel synced its disks. The kernel remounted its disks read-only. It is \
         resetting the board."
    );
    assert!(
        session.console.transcript.contains("Resetting"),
        "{}",
        session.console.transcript
    );
}

/// A reboot nobody agreed to mints nothing, and a dismissed one leaves nothing
/// behind.
#[test]
fn a_linux_reboot_that_is_dismissed_mints_nothing() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.plan_reboot(a_console_line());
    session.dismiss_reboot();
    assert!(session.console.reboot.is_none());
    assert!(!session.console.is_active());
    assert!(session.confirm_reboot().is_none());
}

/// A kernel that prints nothing for `s` gets nothing more, and the session says
/// so. The `s` alone, with no Enter, is the most that reaches a shell.
#[test]
fn a_linux_reboot_the_kernel_does_not_answer_stops_after_one_key() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    session.plan_reboot(a_console_line());
    let (_, confirmed) = session.confirm_reboot().expect("a plain yes");

    let mut steps = a_sysrq_key(b's');
    steps.extend([
        SerialStep::Rx(b"s".to_vec()),
        SerialStep::Timeout,
        SerialStep::Timeout,
        SerialStep::Timeout,
    ]);
    run_console(&mut session, steps, ConsoleTask::RebootLinux(confirmed));

    assert!(
        matches!(
            &session.last,
            Some(Err(Error::SysrqUnanswered { key: 's', .. }))
        ),
        "no answer to the first key is an error that names it"
    );
}

/// A gadget that keeps the console is a successful start.
///
/// The signal is the wait for a prompt running out, because a running gadget never
/// gives the prompt back. The report carries the exact line that was typed.
#[test]
fn starting_the_gadget_reports_the_line_it_typed() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);

    run_console(
        &mut session,
        vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::ExpectTx(b"rockusb 0 mmc 0".to_vec()),
            SerialStep::Rx(b"rockusb 0 mmc 0".to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::Rx(b"\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ],
        ConsoleTask::Gadget(Gadget::Rockusb, GadgetDevice::default()),
    );

    assert!(
        matches!(
            &session.last,
            Some(Ok(Report::Console(ConsoleReport::GadgetStarted {
                gadget: Gadget::Rockusb,
                command,
            }))) if command == "rockusb 0 mmc 0"
        ),
        "the gadget is running and the report says what was typed"
    );
}

/// Mass storage runs through the same job, and its report names the gadget.
///
/// The board's flash then appears among the disks, not among the boards.
#[test]
fn starting_mass_storage_reports_which_gadget_it_was() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);

    run_console(
        &mut session,
        vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::ExpectTx(b"ums 0 mmc 0".to_vec()),
            SerialStep::Rx(b"ums 0 mmc 0".to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::Rx(b"\r\nUMS: LUN 0, dev mmc 0, hwpart 0\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ],
        ConsoleTask::Gadget(Gadget::Ums, GadgetDevice::default()),
    );

    assert!(
        matches!(
            &session.last,
            Some(Ok(Report::Console(ConsoleReport::GadgetStarted {
                gadget: Gadget::Ums,
                command,
            }))) if command == "ums 0 mmc 0"
        ),
        "the report names mass storage and the line that was typed"
    );
}

/// Keys named on the line answer the countdown, and the line they leave is
/// cleared before the command is typed.
///
/// The Ctrl-C sent at once stays Ctrl-C alone. The named keys go out when the
/// banner appears, and one Ctrl-C at the prompt clears what they left.
#[test]
fn named_interrupt_keys_reach_the_countdown_through_a_session() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let line = ConsoleLine {
        interrupt_keys: InterruptKeys::parse("ctrl-c,z,h").unwrap(),
        ..a_console_line()
    };
    let steps = vec![
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"Hit any key to stop autoboot:  3 ".to_vec()),
        SerialStep::ExpectTx(vec![0x03, b'z', b'h']),
        SerialStep::Rx(b"\x08\x08\x08 0 \r\n=> zh".to_vec()),
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
        SerialStep::ExpectTx(b"ums 0 mmc 0".to_vec()),
        SerialStep::Rx(b"ums 0 mmc 0".to_vec()),
        SerialStep::ExpectTx(b"\r".to_vec()),
        SerialStep::Rx(b"\r\nUMS: LUN 0, dev mmc 0, hwpart 0\r\n".to_vec()),
        SerialStep::Timeout,
        SerialStep::Timeout,
        SerialStep::Timeout,
    ];
    let work = session
        .start_console(
            ScriptedSerial::new(steps),
            &line,
            ConsoleTask::Gadget(Gadget::Ums, GadgetDevice::default()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running, so a session can start");
    pollster::block_on(work.run());
    assert!(session.harvest_console(), "the session ended");

    assert!(
        matches!(
            &session.last,
            Some(Ok(Report::Console(ConsoleReport::GadgetStarted {
                gadget: Gadget::Ums,
                ..
            })))
        ),
        "the keys reached the prompt and the gadget started"
    );
}

/// One session at a time runs on one line, and a second start takes nothing.
///
/// The transport the second start was handed is dropped, which closes the port it
/// would have used.
#[test]
fn a_second_console_session_cannot_start_while_one_runs() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let line = a_console_line();

    let work = session
        .start_console(
            ScriptedSerial::new(vec![SerialStep::Rx(b"PASS".to_vec())]),
            &line,
            ConsoleTask::Watch {
                expect: vec![b"PASS".to_vec()],
                fail: vec![],
            },
            0.0,
            no_wake(),
        )
        .expect("the first one starts");

    assert!(
        session
            .start_console(
                ScriptedSerial::new(vec![]),
                &line,
                ConsoleTask::Watch {
                    expect: vec![b"PASS".to_vec()],
                    fail: vec![],
                },
                0.0,
                no_wake(),
            )
            .is_none(),
        "a second session cannot start while one runs"
    );

    pollster::block_on(work.run());
    assert!(session.harvest_console());
}

// ---------------------------------------------------------------------------
// A disk in the slot.
//
// The Block backend is the first target the operating system also owns, and in
// the window it is not a flow of its own: it goes in the same slot a board goes
// in and every verb is drawn once. What that costs is that a handful of things
// which were always about a board now have to answer for two kinds of device,
// and these are those things.
//
// The agent under them is the real one, over an ordinary file -- so the range
// checks, the bounce buffer and the read-back are core's own code, and no test
// here needs a disk or a privilege. What a file cannot stand in for -- `O_EXCL`,
// `O_DIRECT`, the kernel's refusals, real geometry -- is the bench's, and
// `bench/README.md` is where.
// ---------------------------------------------------------------------------

/// A scratch file standing in for a disk, and a session with it in the target
/// slot.
///
/// The file is named for the test that asked for it, so a failure leaves
/// something identifiable behind rather than a number.
#[cfg(target_os = "linux")]
fn a_disk_session(what: &str, sectors: u64) -> (std::path::PathBuf, Session<ScriptedTransport>) {
    let path =
        std::env::temp_dir().join(format!("pyrographer-gui-{what}-{}.img", std::process::id()));
    std::fs::write(&path, vec![0u8; (sectors * 512) as usize]).expect("a scratch file");
    let agent = pyrographer_core::block::agent_over_file(
        &path,
        sectors * 512,
        512,
        pyrographer_core::block::Access::Write,
    )
    .expect("an agent");
    let disk = agent.device().clone();

    let mut session = Session::new(ConfirmBy::Coordinate);
    assert!(session.select_target_disk(disk));
    session.target.opened(FlashAgent::Block(agent));
    (path, session)
}

/// A disk is confirmed by its node path.
///
/// A node path is a place in the same sense a bus coordinate is. It is what the
/// list prints and what `--device` takes. It also differs between two card readers
/// that report the identical model.
#[test]
#[cfg(target_os = "linux")]
fn a_disk_is_confirmed_by_typing_its_node_path() {
    let (path, session) = a_disk_session("node-path", 64);
    let chosen = session.target.device.as_ref().expect("a disk is chosen");

    assert_eq!(coordinate(chosen), path.display().to_string());
    assert!(
        matches!(
            Confirmation::asked_of(ConfirmBy::Coordinate, chosen),
            Confirmation::Typed { expected, .. } if expected == path.display().to_string()
        ),
        "the act asked for is the node path, the same act the serial flow asks for a port"
    );

    let _ = std::fs::remove_file(&path);
}

/// A disk's write plan names no SoC and is not refused for it.
///
/// The confirmation it asks for is the disk's node path, not a board's coordinate.
///
/// This is the counterpart of `a_plan_that_named_no_soc_cannot_be_confirmed_at_all`.
/// On a board, an unnamed SoC is enough to refuse the plan. A disk runs no loader,
/// so the wrong-loader gate does not apply. Both verdicts come from
/// `verbs::plan_refusal`, through the same `Pending::refused`. What the window shows
/// and what the write does therefore cannot drift apart on either kind of device.
#[test]
#[cfg(target_os = "linux")]
fn a_disks_plan_is_not_refused_for_naming_no_soc() {
    let (path, mut session) = a_disk_session("plan-no-soc", 64);

    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Lba(0),
            image_bytes: 4096,
            image: a_reader(vec![0x5a; 4096]),
            soc: None,
        },
    );

    let pending = session.pending.as_mut().expect("a plan is waiting");
    assert!(
        pending.refused.is_none(),
        "a disk runs no loader, so the wrong-loader gate has nothing to be about: {:?}",
        pending.refused
    );

    match &mut pending.confirmation {
        Confirmation::Typed { expected, typed } => {
            assert_eq!(expected, &path.display().to_string());
            *typed = expected.clone();
        }
        Confirmation::Repicked { .. } => panic!("the native window asks for the node path"),
    }
    assert!(
        session.confirm().is_some(),
        "typed exactly right, the plan mints the write"
    );

    let _ = std::fs::remove_file(&path);
}

/// **A bare ID block aimed at sector 0 of a disk is said on its plan, and one
/// aimed at sector 64 is not.** The plan job already reads the image's first bytes
/// for the refusal, and the same bytes name the bootloader.
#[test]
#[cfg(target_os = "linux")]
fn a_bootloader_image_aimed_off_its_sector_is_noted_on_the_plan() {
    let (path, mut session) = a_disk_session("plan-misplaced", 256);
    let mut image = vec![0u8; 4096];
    image[..4].copy_from_slice(b"RKNS");

    for (lba, noted) in [(0, true), (64, false)] {
        run(
            &mut session,
            Task::PlanWrite {
                aim: Aim::Lba(lba),
                image_bytes: image.len() as u64,
                image: a_reader(image.clone()),
                soc: None,
            },
        );
        let pending = session.pending.as_ref().expect("a plan is waiting");
        let Plan::Write(plan) = &pending.plan else {
            panic!("a write is planned");
        };
        assert_eq!(plan.misplaced.is_some(), noted, "from sector {lba}");
        if let Some(misplaced) = &plan.misplaced {
            assert!(
                misplaced
                    .describe()
                    .contains("reads an ID block from sector 64"),
                "{}",
                misplaced.describe()
            );
        }
        assert!(pending.refused.is_none(), "it is a caution, not a refusal");
        session.pending = None;
    }

    let _ = std::fs::remove_file(&path);
}

/// A write to a disk runs the same loop, with its read-back, and the bytes are on
/// the device afterwards.
///
/// There is one write path for both kinds of device. `flash` over a disk runs the
/// same windowed write-then-read-back loop it runs over a board. The loop consumes a
/// `FlashAgent::Block` instead of a rockusb agent.
#[test]
#[cfg(target_os = "linux")]
fn a_disk_write_lands_and_reads_back() {
    let (path, mut session) = a_disk_session("write", 64);
    let bytes: Vec<u8> = (0..2048usize).map(|i| (i % 251) as u8).collect();

    session.set_image(Some(an_image("an-image.bin", bytes.len() as u64)));
    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Lba(0),
            image_bytes: bytes.len() as u64,
            image: a_reader(bytes.clone()),
            soc: None,
        },
    );

    let pending = session.pending.as_mut().expect("a plan is waiting");
    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    let Some(Confirmed::Write(confirmed)) = session.confirm() else {
        panic!("the plan mints a write");
    };

    run(
        &mut session,
        Task::Write {
            confirmed,
            image: Box::new(pyrographer_core::image::SyncReader::new(
                std::io::Cursor::new(bytes.clone()),
            )),
            backup: None,
        },
    );

    assert!(
        matches!(session.last, Some(Ok(Report::Wrote { .. }))),
        "the write finished, and did not report an error"
    );
    let landed = std::fs::read(&path).expect("the file is readable");
    assert_eq!(
        &landed[..bytes.len()],
        &bytes[..],
        "the bytes are on the device"
    );

    let _ = std::fs::remove_file(&path);
}

/// A bus rescan does not forget a chosen disk.
///
/// A board that has left the bus is forgotten, because its row would name a device
/// that is not there. A disk is not on the bus at all, so a scan says nothing about
/// it either way. The slot also holds the node path a person is about to type into
/// the write gate.
#[test]
#[cfg(target_os = "linux")]
fn a_chosen_disk_survives_a_bus_rescan() {
    let (path, mut session) = a_disk_session("rescan", 64);
    session.target.close();

    session.devices_seen(vec![a_device("003", 12)], 1.0);
    assert!(
        session.target.device.is_some(),
        "a scan of the bus says nothing about a disk"
    );
    session.devices_seen(Vec::new(), 2.0);
    assert!(
        session.target.device.is_some(),
        "and an empty bus says nothing about one either"
    );

    let _ = std::fs::remove_file(&path);
}

/// A disk listing that failed is reported as a sentence, not as an empty list.
///
/// An empty list says *this machine has no disks*, which is false on every machine.
/// It would send a person looking for the card reader they can see, rather than
/// telling them the backend is not built for this platform.
#[test]
fn a_disk_listing_that_failed_says_so_rather_than_showing_nothing() {
    let mut disks = Disks::default();
    disks.seen(Ok(vec![]));
    assert!(disks.asked);
    assert!(disks.problem.is_none(), "an empty machine is an empty list");

    disks.seen(Err(Error::NotImplemented(
        "the Block backend is built for Linux only",
    )));
    assert!(
        disks
            .problem
            .as_deref()
            .is_some_and(|why| why.contains("Linux only")),
        "the reason is kept whole: {:?}",
        disks.problem
    );
    assert!(disks.listed.is_empty());
}

/// The capability query a firmware plan asks after the chip version, answered with
/// `reply`: `NEW_IDB` is byte 1, bit 0.
fn scripted_capability(tag: u32, reply: [u8; 8]) -> Vec<Step> {
    vec![
        pyrographer_core::testing::cbw(tag, 8, Direction::In, Opcode::ReadCapability, 0, 0),
        Step::Reply(reply.to_vec()),
        pyrographer_core::testing::csw_passed(tag),
    ]
}

/// Planning a firmware package reads the whole package on the job thread, plans it
/// against the board, and leaves one plan waiting: every partition image, both GPT
/// copies, and the ID block, under one gate. Confirming it mints a
/// `Confirmed::Firmware`.
#[test]
fn planning_a_firmware_package_leaves_one_plan_waiting() {
    // An RK3576 of exactly 65536 sectors, so the backup GPT in its last sectors
    // lies inside the reach of its loader's reads.
    let mut steps = scripted_info_of(1, 65536);
    steps.extend(scripted_chip_version(3));
    steps.extend(scripted_storage_medium(4)); // the medium
    steps.extend(scripted_capability(5, [0, 0x01, 0, 0, 0, 0, 0, 0]));
    steps.extend(scripted_firmware_reads_of_a_blank_board(6));
    let mut session = a_session(steps);
    let package = pyrographer_core::testing::firmware_package_for_a_small_disk();
    let soc = Soc::parse("rk3576").expect("pinned");

    run(
        &mut session,
        Task::PlanFirmware {
            package_bytes: package.len() as u64,
            package: a_reader(package),
            soc: Some(soc),
        },
    );

    let pending = session.pending.as_mut().expect("a plan is waiting");
    assert!(pending.refused.is_none(), "{:?}", pending.refused);
    let Plan::Firmware(plan) = &pending.plan else {
        panic!("a firmware write was planned");
    };
    let runs: Vec<u64> = plan.runs.iter().map(|run| run.lba).collect();
    assert_eq!(
        runs,
        [0x800, 0xc00, 65536 - 33, 0, 64],
        "the images, the backup GPT and then the primary, and the ID block last"
    );

    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    assert!(matches!(session.confirm(), Some(Confirmed::Firmware(_))));
}

/// The reads a firmware plan makes of a blank board of 65536 sectors after the loader's capability,
/// from `first_tag`: the table it has now, which is none, the sectors under the
/// primary GPT, read for a bootloader, and the disk's front, read for the JH7110
/// fix-up. With no table, no partition's start is read.
fn scripted_firmware_reads_of_a_blank_board(first_tag: u32) -> Vec<Step> {
    let mut steps = pyrographer_core::testing::scripted_no_table_of(first_tag, 65536);
    // Sector 1, the parameter's locations, and the last sector.
    let tag = first_tag + 2 + pyrographer_core::codec::rkparam::LOCATIONS.len() as u32;
    let probe = pyrographer_core::codec::contents::PROBE_LEN;
    let (under, next) =
        pyrographer_core::testing::scripted_transfer(tag, 0, &vec![0; probe], false);
    steps.extend(under);
    let front = splhdr::DiskFixup::SPAN.div_ceil(512) * 512;
    steps.extend(pyrographer_core::testing::scripted_read(
        next,
        0,
        vec![0; front],
    ));
    steps
}

/// A loader that does not claim `NEW_IDB` gets its plan screen, refused, and no
/// confirmation can unlock it.
#[test]
fn a_firmware_plan_through_a_loader_without_new_idb_is_refused_on_its_screen() {
    // 65536 sectors, so the plan's runs lie inside the reach of the RK3576
    // loader's reads, and the refusal shown is the capability's.
    let mut steps = scripted_info_of(1, 65536);
    steps.extend(scripted_chip_version(3));
    steps.extend(scripted_storage_medium(4)); // the medium
    steps.extend(scripted_capability(5, [0; 8]));
    steps.extend(scripted_firmware_reads_of_a_blank_board(6));
    let mut session = a_session(steps);
    let package = pyrographer_core::testing::firmware_package_for_a_small_disk();

    run(
        &mut session,
        Task::PlanFirmware {
            package_bytes: package.len() as u64,
            package: a_reader(package),
            soc: Some(Soc::parse("rk3576").expect("pinned")),
        },
    );

    let pending = session.pending.as_ref().expect("the plan is still shown");
    let refused = pending.refused.as_deref().expect("and refused");
    assert!(refused.contains("NEW_IDB"), "{refused}");
    assert!(!pending.can_confirm());
}

/// A firmware package picked for a plain write is refused by its first bytes,
/// before the board is asked anything. The empty script proves it: one command to
/// the board would find nothing scripted.
#[test]
fn a_package_picked_for_a_plain_write_is_refused_before_the_board_is_asked() {
    let mut session = a_session(Vec::new());
    let package = pyrographer_core::testing::firmware_package_for_a_board();

    run(
        &mut session,
        Task::PlanWrite {
            aim: Aim::Lba(0),
            image_bytes: package.len() as u64,
            image: a_reader(package),
            soc: None,
        },
    );

    assert!(session.pending.is_none(), "no plan for a container");
    let Some(Err(error)) = &session.last else {
        panic!("the plan failed");
    };
    assert!(error.to_string().contains("firmware package"), "{error}");
}

/// A whole package written to a disk through the window lands and reads back: the
/// ID block at sector 64 checks against its own header, and each image sits in its
/// partition.
#[test]
#[cfg(target_os = "linux")]
fn a_firmware_package_lands_on_a_disk_through_the_window() {
    let (path, mut session) = a_disk_session("firmware", 0x2000);
    let package = pyrographer_core::testing::firmware_package_for_a_small_disk();

    run(
        &mut session,
        Task::PlanFirmware {
            package_bytes: package.len() as u64,
            package: a_reader(package.clone()),
            soc: None,
        },
    );
    let pending = session.pending.as_mut().expect("a plan is waiting");
    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    let Some(Confirmed::Firmware(confirmed)) = session.confirm() else {
        panic!("the plan mints a firmware write");
    };

    run(
        &mut session,
        Task::WriteFirmware {
            confirmed,
            package: Some(a_reader(package)),
        },
    );
    assert!(
        matches!(
            session.last,
            Some(Ok(Report::FirmwareWritten {
                id_block_only: false,
                runs: 5,
                ..
            }))
        ),
        "the write landed"
    );

    let disk = std::fs::read(&path).expect("the disk");
    pyrographer_core::codec::idb::check(&disk[64 * 512..80 * 512])
        .expect("the ID block checks against its own header");
    assert!(
        disk[0x800 * 512..0x800 * 512 + 5000]
            .iter()
            .all(|&b| b == 0x55)
    );
    assert!(
        disk[0xc00 * 512..0xc00 * 512 + 3000]
            .iter()
            .all(|&b| b == 0x66)
    );
    let _ = std::fs::remove_file(&path);
}

/// An ID block alone needs no package at the write, and lands at sector 64.
#[test]
#[cfg(target_os = "linux")]
fn an_id_block_lands_on_a_disk_through_the_window() {
    let (path, mut session) = a_disk_session("id-block", 256);
    let loader = pyrographer_core::testing::loader_container();

    run(
        &mut session,
        Task::PlanIdBlock {
            loader_bytes: loader.len() as u64,
            loader: a_reader(loader),
            soc: None,
        },
    );
    let pending = session.pending.as_mut().expect("a plan is waiting");
    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    let Some(Confirmed::Firmware(confirmed)) = session.confirm() else {
        panic!("the plan mints a firmware write");
    };
    run(
        &mut session,
        Task::WriteFirmware {
            confirmed,
            package: None,
        },
    );
    assert!(matches!(
        session.last,
        Some(Ok(Report::FirmwareWritten {
            id_block_only: true,
            ..
        }))
    ));
    let disk = std::fs::read(&path).expect("the disk");
    pyrographer_core::codec::idb::check(&disk[64 * 512..80 * 512]).expect("an ID block at 64");
    let _ = std::fs::remove_file(&path);
}

/// A phone in fastboot, as the bus reports one.
fn a_phone(address: u8) -> DeviceInfo {
    DeviceInfo {
        vendor: Vendor::Android,
        vendor_id: 0x18d1,
        product_id: 0x4ee0,
        bcd_usb: 0x0200,
        mode: Mode::Fastboot,
        bus_id: "003".to_string(),
        device_address: address,
        port_chain: Vec::new(),
        serial: None,
    }
}

/// Reading a phone's variables keeps the phone in the slot and reports what it
/// listed. Nothing else can start while the action runs.
#[test]
fn an_android_action_reports_and_keeps_a_phone_that_stays() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let phone = a_phone(21);
    session.devices_seen(vec![phone.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    let work = session
        .start_android(
            ScriptedTransport::new(vec![
                Step::ExpectWrite(b"getvar:all".to_vec()),
                Step::Reply(b"INFOproduct: hammerhead".to_vec()),
                Step::Reply(b"OKAY".to_vec()),
            ]),
            AndroidTask::Variables,
            Some(phone.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    assert!(session.anything_running());
    assert!(!session.wants_rescan(10.0), "the bus stays still meanwhile");
    assert!(
        session
            .start_android(
                ScriptedTransport::new(vec![]),
                AndroidTask::Variables,
                Some(phone.clone()),
                0.0,
                no_wake()
            )
            .is_none(),
        "a second action cannot start while one runs"
    );

    pollster::block_on(work.run());
    assert!(session.harvest_android());
    assert!(session.android.is_none());
    assert!(
        session.target.device.is_some(),
        "a phone that was only read stays in the slot"
    );
    match &session.last {
        Some(Ok(Report::Android(AndroidReport::Variables(variables)))) => {
            assert_eq!(variables.product(), Some("hammerhead"));
        }
        _ => panic!("expected the variables to be reported"),
    }
}

/// A phone that reboots leaves the bus, so the slot that held it is forgotten
/// and the bus is rescanned for what comes back.
#[test]
fn a_rebooted_phone_is_forgotten_and_the_bus_rescanned() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let phone = a_phone(21);
    session.devices_seen(vec![phone.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    let work = session
        .start_android(
            ScriptedTransport::new(vec![
                Step::ExpectWrite(b"reboot-recovery".to_vec()),
                Step::Reply(b"OKAY".to_vec()),
            ]),
            AndroidTask::Reboot(pyrographer_core::fastboot::RebootTarget::Recovery),
            Some(phone.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_android());
    assert!(
        session.target.device.is_none(),
        "the phone left the bus as it rebooted"
    );
    assert!(session.wants_rescan(0.0), "and the bus is scanned again");
}

/// Plan an unlock against `phone` with the device answering `unlocked`, and
/// harvest it.
fn an_unlock_planned(session: &mut Session<ScriptedTransport>, phone: &DeviceInfo, unlocked: &str) {
    let work = session
        .start_android(
            ScriptedTransport::new(fastboot_plan_variables(&[&format!("unlocked: {unlocked}")])),
            AndroidTask::PlanUnlock(pyrographer_core::fastboot::UnlockVia::Oem),
            Some(phone.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_android());
}

/// An unlock plan becomes the gate, not a report, and nothing confirms it but
/// the phone's coordinate typed back.
#[test]
fn an_unlock_plan_is_a_gate_confirmed_by_the_phones_coordinate() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let phone = a_phone(21);
    session.devices_seen(vec![phone.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    an_unlock_planned(&mut session, &phone, "no");
    assert!(session.last.is_none(), "a plan is a screen, not a report");
    let pending = session.android_pending.as_ref().expect("the gate is up");
    assert!(pending.refused.is_none());
    assert!(!pending.can_confirm(), "nothing is typed yet");
    assert!(session.confirm_android().is_none());

    if let Some(pending) = session.android_pending.as_mut()
        && let Confirmation::Typed { typed, .. } = &mut pending.confirmation
    {
        *typed = "003:14".to_string();
    }
    assert!(
        session.confirm_android().is_none(),
        "another device's coordinate does not confirm"
    );

    if let Some(pending) = session.android_pending.as_mut()
        && let Confirmation::Typed { typed, .. } = &mut pending.confirmation
    {
        *typed = "003:21".to_string();
    }
    let (handle, confirmed) = session.confirm_android().expect("the coordinate confirms");
    assert!(platform::same_board(&handle, &phone));
    assert!(matches!(confirmed, AndroidConfirmed::Unlock(_)));
    assert!(session.android_pending.is_none(), "the gate is spent");
}

/// A phone's plan goes when its phone does, when another board is chosen, and when the
/// file it was read from is. Whatever comes up at the phone's address next is another
/// device, and the act opens the phone afresh.
#[test]
fn a_phones_plan_is_dropped_with_its_phone_its_slot_and_its_file() {
    let phone = a_phone(21);
    let other = a_phone(22);
    let with_a_plan = || {
        let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
        session.devices_seen(vec![phone.clone(), other.clone()], 0.0);
        session.select_target(phone.clone(), phone.clone());
        an_unlock_planned(&mut session, &phone, "no");
        assert!(session.android_pending.is_some());
        session
    };

    let mut session = with_a_plan();
    session.devices_seen(vec![phone.clone(), other.clone()], 1.0);
    assert!(session.android_pending.is_some(), "still there");
    session.devices_seen(vec![other.clone()], 2.0);
    assert!(session.android_pending.is_none(), "the phone left");
    assert!(
        matches!(&session.last, Some(Err(Error::InvalidRequest(why))) if why.contains("left the bus")),
        "and the person is told"
    );

    let mut session = with_a_plan();
    session.select_target(other.clone(), other.clone());
    assert!(session.android_pending.is_none(), "another phone is chosen");

    let mut session = with_a_plan();
    session.set_image(None);
    assert!(session.android_pending.is_none(), "the file was set aside");
}

/// A phone that reports itself unlocked gets the gate with the refusal on it,
/// and no way to say yes.
#[test]
fn an_unlocked_phone_gets_a_refused_gate() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let phone = a_phone(21);
    session.devices_seen(vec![phone.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    an_unlock_planned(&mut session, &phone, "yes");
    let pending = session.android_pending.as_mut().expect("the gate is up");
    assert!(pending.refused.is_some());
    if let Confirmation::Typed { typed, .. } = &mut pending.confirmation {
        *typed = "003:21".to_string();
    }
    assert!(!pending.can_confirm());
    assert!(session.confirm_android().is_none());
}

/// A plan read while the slot was pointed elsewhere is dropped with a sentence,
/// rather than shown against the wrong phone.
#[test]
fn a_plan_for_a_phone_no_longer_in_the_slot_is_dropped() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let phone = a_phone(21);
    let other = a_phone(22);
    session.devices_seen(vec![phone.clone(), other.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    let work = session
        .start_android(
            ScriptedTransport::new(fastboot_plan_variables(&[])),
            AndroidTask::PlanUnlock(pyrographer_core::fastboot::UnlockVia::Flashing),
            Some(phone.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    session.select_target(other.clone(), other);
    pollster::block_on(work.run());
    assert!(session.harvest_android());
    assert!(session.android_pending.is_none());
    assert!(matches!(session.last, Some(Err(Error::InvalidRequest(_)))));
}

/// A sideload plan becomes the gate, and the coordinate typed back confirms a
/// sideload of it.
#[test]
fn a_sideload_plan_is_a_gate_confirmed_by_the_phones_coordinate() {
    use pyrographer_core::codec::adb::{A_CNXN, HOST_BANNER, HOST_MAX_PAYLOAD, VERSION, header};
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let mut phone = a_phone(23);
    phone.mode = Mode::Adb;
    session.devices_seen(vec![phone.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    let banner = b"sideload::ro.product.device=dumpling;";
    let mut package = b"PK\x03\x04".to_vec();
    package.extend_from_slice(&[0; 8]);
    package.extend_from_slice(b"PK\x05\x06");
    package.extend_from_slice(&[0; 18]);
    let work = session
        .start_android(
            ScriptedTransport::new(vec![
                Step::ExpectWrite(header(
                    A_CNXN,
                    VERSION,
                    HOST_MAX_PAYLOAD,
                    HOST_BANNER.as_bytes(),
                )),
                Step::ExpectWrite(HOST_BANNER.as_bytes().to_vec()),
                Step::Reply(header(A_CNXN, VERSION, 4096, banner)),
                Step::Reply(banner.to_vec()),
            ]),
            AndroidTask::PlanSideload {
                image: Box::new(package),
            },
            Some(phone.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_android());
    let pending = session.android_pending.as_mut().expect("the gate is up");
    assert!(pending.refused.is_none(), "{:?}", pending.refused);
    if let Confirmation::Typed { typed, .. } = &mut pending.confirmation {
        *typed = "003:23".to_string();
    }
    let (_, confirmed) = session.confirm_android().expect("the coordinate confirms");
    assert!(matches!(confirmed, AndroidConfirmed::Sideload(_)));
}

/// A flash plan becomes the gate, and the coordinate typed back confirms a flash
/// of it.
#[test]
fn a_flash_plan_is_a_gate_confirmed_by_the_phones_coordinate() {
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let phone = a_phone(25);
    session.devices_seen(vec![phone.clone()], 0.0);
    session.select_target(phone.clone(), phone.clone());

    let work = session
        .start_android(
            ScriptedTransport::new(fastboot_plan_variables(&[
                "partition-size:recovery: 0x2000",
                "has-slot:recovery: no",
                "is-logical:recovery: no",
            ])),
            AndroidTask::PlanFlash {
                image: Box::new(b"ANDROID!".to_vec()),
                partition: "recovery".to_string(),
                slot: pyrographer_core::fastboot::SlotChoice::Active,
                product: None,
            },
            Some(phone.clone()),
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_android());
    let pending = session.android_pending.as_mut().expect("the gate is up");
    assert!(pending.refused.is_none(), "{:?}", pending.refused);
    if let Confirmation::Typed { typed, .. } = &mut pending.confirmation {
        *typed = "003:25".to_string();
    }
    let (_, confirmed) = session.confirm_android().expect("the coordinate confirms");
    assert!(matches!(confirmed, AndroidConfirmed::Flash(_)));
}

/// After a maskrom upload, a tab asks the browser for its boards once a second
/// for ten seconds, and not before the board has had a second to leave.
#[test]
fn a_loader_watch_asks_once_a_second_for_ten_seconds() {
    let mut watch = LoaderWatch::start(5.0, &[]);
    assert!(!watch.due(5.5), "the board is still on its way off the bus");
    assert!(watch.due(6.0));
    assert!(!watch.due(6.5), "once per interval");
    assert!(watch.due(7.0));
    assert_eq!(watch.next_at(), 8.0);
    assert!(!watch.expired(14.9));
    assert!(watch.expired(15.0));
    assert!(
        !watch.due(15.0),
        "and not at all once it has run its course"
    );
}

/// The watch ends early once a Rockchip loader is listed, and not for the
/// maskrom board that was uploaded to.
#[test]
fn a_loader_watch_is_satisfied_by_a_listed_loader() {
    let mut maskrom = a_device("", 0);
    maskrom.mode = Mode::Maskrom;
    let alone = LoaderWatch::start(0.0, std::slice::from_ref(&maskrom));
    assert!(!alone.satisfied_by(std::slice::from_ref(&maskrom)));
    assert!(!alone.satisfied_by(&[]));
    assert!(alone.satisfied_by(&[maskrom.clone(), a_device("", 0)]));

    // A second board was in loader mode all along, and does not end the watch for
    // the one that was uploaded to.
    let beside = [maskrom, a_device("", 0)];
    let watch = LoaderWatch::start(0.0, &beside);
    assert!(!watch.satisfied_by(&beside));
    assert!(watch.satisfied_by(&[a_device("", 0), a_device("", 1)]));
}

/// The vendor flash opens through the window's own open, from a power-on, and its
/// boot log reaches the sink as it arrives.
fn open_unit(board: &EcntBoard, log: &mut Vec<u8>) -> FlashAgent<ScriptedTransport> {
    pollster::block_on(open_ecnt::<ScriptedTransport>(
        ScriptedSerial::far_end(board.clone()),
        None,
        &mut |bytes: &[u8]| log.extend_from_slice(bytes),
        &pyrographer_core::progress::Cancel::new(),
    ))
    .expect("the board opens")
}

/// The vendor flash goes into the target slot like a board or a disk, and a dump
/// runs over it as a job, its block read back over the console.
#[test]
fn a_vendor_flash_opens_into_the_slot_and_dumps_through_a_job() {
    let board = EcntBoard::unit1().with_flash(0x60_0000, &[0x42; 16]);
    let mut log = Vec::new();
    let agent = open_unit(&board, &mut log);
    assert!(
        String::from_utf8_lossy(&log).contains("Detected SPI NAND Flash"),
        "the boot log streamed out"
    );

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    assert!(session.select_target_ecnt("/dev/ttyUSB0".to_string(), "/dev/ttyUSB0".to_string()));
    session.target.opened(agent);
    assert_eq!(
        session.target.caps.as_ref().map(|caps| caps.has_partitions),
        Some(false)
    );
    assert_eq!(
        coordinate(session.target.device.as_ref().expect("chosen")),
        "ecnt@/dev/ttyUSB0"
    );

    let (sink, landed) = a_sink();
    run(
        &mut session,
        Task::Dump {
            lba: 24,
            sectors: 1,
            sink,
            name: "block.bin".to_string(),
        },
    );
    assert!(
        matches!(session.last, Some(Ok(Report::Dumped { bytes, .. })) if bytes == BLOCK),
        "a block was dumped"
    );
    let landed = lock(&landed);
    assert_eq!(&landed[..16], &[0x42; 16]);
    assert!(landed[16..].iter().all(|&byte| byte == 0xff));
    assert!(session.target.connection.is_idle(), "the agent came back");
}

/// A route over the network is proved at the open, and the plan names it.
#[test]
fn a_vendor_flash_opened_over_the_network_names_its_route() {
    let board = EcntBoard::unit1();
    let agent = pollster::block_on(open_ecnt::<ScriptedTransport>(
        ScriptedSerial::far_end(board.clone()),
        Some((
            ScriptedNetwork::far_end(board.network()),
            PullRoute::default(),
        )),
        &mut |_| {},
        &pyrographer_core::progress::Cancel::new(),
    ))
    .expect("the route is proved");
    let route = agent.route().expect("a vendor flash names its route");
    assert!(route.contains("by its own tftpboot"), "{route}");
    assert!(
        board
            .commands()
            .iter()
            .any(|command| command == "tftpboot 0x81840000 pyrographer-probe.bin")
    );
}

/// A network route that cannot be proved fails the open, rather than leaving a
/// console route nobody chose.
#[test]
fn a_network_route_that_does_not_answer_fails_the_open() {
    let board = EcntBoard::unit1().with_faults(Faults {
        unasked_pulls: 1,
        ..Faults::default()
    });
    let opened = pollster::block_on(open_ecnt::<ScriptedTransport>(
        ScriptedSerial::far_end(board.clone()),
        Some((
            ScriptedNetwork::far_end(board.network()),
            PullRoute::default(),
        )),
        &mut |_| {},
        &pyrographer_core::progress::Cancel::new(),
    ));
    assert!(
        matches!(opened, Err(Error::NoRequest { .. })),
        "{:?}",
        opened.err()
    );
}

/// A capture reads RAM into its file, reports the SHA-256 of what it wrote, and
/// puts none of the bytes in the transcript.
#[test]
fn a_capture_reads_ram_into_its_file_and_shows_none_of_it() {
    let ram: Vec<u8> = (0..0x300u32).map(|i| (i * 13 + 7) as u8).collect();
    let board = EcntBoard::unit1()
        .booting(Boot::AtPrompt)
        .with_ram(LOADADDR, &ram);
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let line = ConsoleLine {
        prompt: "ECNT> ".to_string(),
        ..a_console_line()
    };
    let (sink, landed) = a_sink();

    let work = session
        .start_console(
            ScriptedSerial::far_end(board.clone()),
            &line,
            ConsoleTask::Capture {
                address: LOADADDR,
                length: 0x300,
                sink,
                name: "ram.bin".to_string(),
                held: Resume::default(),
                hasher: Sha256::new(),
                at_baud: None,
            },
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_console());

    assert_eq!(*lock(&landed), ram);
    let Some(Ok(Report::Console(ConsoleReport::Captured {
        name,
        captured,
        sha256,
        left_at,
    }))) = &session.last
    else {
        panic!("a capture reports what it read");
    };
    assert_eq!(name, "ram.bin");
    assert_eq!(captured.bytes, 0x300);
    assert_eq!(*left_at, None, "the console never left its own rate");
    let mut hasher = Sha256::new();
    hasher.update(&ram);
    assert_eq!(*sha256, hasher.finish());
    assert!(
        !session.console.transcript.contains("81800000:"),
        "md.b's rows are not shown: {}",
        session.console.transcript
    );
    assert!(
        board
            .commands()
            .iter()
            .any(|command| command.starts_with("md.b"))
    );
}

/// How a session's last job ended, in a form a failed assertion can print.
fn ending(session: &Session<ScriptedTransport>) -> Option<Result<&'static str, String>> {
    session.last.as_ref().map(|outcome| match outcome {
        Ok(_) => Ok("a report"),
        Err(error) => Err(error.to_string()),
    })
}

/// **A capture that stopped is continued, once the board vouches for what is
/// held.** The sink holds the first chunk, so the board is asked for its `crc32` of
/// that chunk before any `md.b`, only the rest is read and written, and the SHA-256
/// reported is the whole file's.
#[test]
fn a_capture_continues_from_what_its_file_holds() {
    let chunk = CAPTURE_CHUNK as usize;
    let ram: Vec<u8> = (0..chunk + 0x300)
        .map(|i| (i * 13 + i / 251 + 7) as u8)
        .collect();
    let board = EcntBoard::unit1()
        .booting(Boot::AtPrompt)
        .with_ram(LOADADDR, &ram);
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let line = ConsoleLine {
        prompt: "ECNT> ".to_string(),
        ..a_console_line()
    };
    let (sink, landed) = a_sink();
    let mut hasher = Sha256::new();
    hasher.update(&ram[..chunk]);

    let work = session
        .start_console(
            ScriptedSerial::far_end(board.clone()),
            &line,
            ConsoleTask::Capture {
                address: LOADADDR,
                length: ram.len() as u64,
                sink,
                name: "ram.bin".to_string(),
                held: Resume {
                    held: CAPTURE_CHUNK,
                    crc32: pyrographer_core::codec::crc::crc32(&ram[..chunk]),
                },
                hasher,
                at_baud: None,
            },
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_console());

    assert_eq!(
        *lock(&landed),
        ram[chunk..],
        "only what was not held is written"
    );
    let Some(Ok(Report::Console(ConsoleReport::Captured {
        captured, sha256, ..
    }))) = &session.last
    else {
        panic!("a capture reports what it read: {:?}", ending(&session));
    };
    assert_eq!(captured.held, CAPTURE_CHUNK);
    assert_eq!(captured.bytes, ram.len() as u64);
    let mut whole = Sha256::new();
    whole.update(&ram);
    assert_eq!(*sha256, whole.finish(), "the digest is the whole file's");

    let commands = board.commands();
    let vouch = commands
        .iter()
        .position(|command| command == &format!("crc32 {LOADADDR:#x} {CAPTURE_CHUNK:#x}"))
        .expect("the board is asked to vouch for the held chunk");
    let first_read = commands
        .iter()
        .position(|command| command.starts_with("md.b"))
        .expect("the rest is read");
    assert!(vouch < first_read, "{commands:?}");
    assert_eq!(
        commands[first_read],
        format!("md.b {:#x} 0x300", LOADADDR + CAPTURE_CHUNK)
    );
}

/// A held chunk the board does not vouch for reads nothing more, and writes
/// nothing to the file.
#[test]
fn a_capture_the_board_does_not_vouch_for_reads_nothing() {
    let chunk = CAPTURE_CHUNK as usize;
    let ram = vec![0x5au8; chunk + 0x100];
    let board = EcntBoard::unit1()
        .booting(Boot::AtPrompt)
        .with_ram(LOADADDR, &ram);
    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let line = ConsoleLine {
        prompt: "ECNT> ".to_string(),
        ..a_console_line()
    };
    let (sink, landed) = a_sink();

    let work = session
        .start_console(
            ScriptedSerial::far_end(board.clone()),
            &line,
            ConsoleTask::Capture {
                address: LOADADDR,
                length: ram.len() as u64,
                sink,
                name: "ram.bin".to_string(),
                held: Resume {
                    held: CAPTURE_CHUNK,
                    crc32: 0x1234_5678,
                },
                hasher: Sha256::new(),
                at_baud: None,
            },
            0.0,
            no_wake(),
        )
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_console());

    assert!(
        matches!(session.last, Some(Err(Error::ResumeMismatch { .. }))),
        "{:?}",
        ending(&session)
    );
    assert!(lock(&landed).is_empty(), "nothing was written");
    assert!(
        !board
            .commands()
            .iter()
            .any(|command| command.starts_with("md.b")),
        "nothing was read"
    );
}

/// What U-Boot prints for `md.b` of `bytes` at `address`, sixteen bytes a line.
fn md_lines(address: u64, bytes: &[u8]) -> String {
    let mut out = String::new();
    for (index, line) in bytes.chunks(16).enumerate() {
        out.push_str(&format!("{:08x}:", address + index as u64 * 16));
        for byte in line {
            out.push_str(&format!(" {byte:02x}"));
        }
        out.push_str(&" ".repeat((16 - line.len()) * 3 + 4));
        out.push_str(&".".repeat(line.len()));
        out.push_str("\r\n");
    }
    out
}

/// The exchange that switches the console to `baud`: the command, U-Boot's banner
/// at the old rate, the quiet spell, the switch here, and the prompt at the new
/// rate.
fn a_rate_switch(baud: u32) -> Vec<SerialStep> {
    let mut steps = typed_line(&format!("setenv baudrate {baud}"));
    steps.extend([
        SerialStep::Rx(
            format!("\r\n## Switch baudrate to {baud} bps and press ENTER ...\r\n").into_bytes(),
        ),
        SerialStep::Timeout,
        SerialStep::SetBaud(baud),
        SerialStep::ExpectTx(b"\r".to_vec()),
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"=> <INTERRUPT>\r\n=> ".to_vec()),
    ]);
    steps
}

/// A capture task over 16 bytes at `0x1000`, with the console at 115200 for it.
fn a_fast_capture(sink: BoxedWriter) -> ConsoleTask {
    ConsoleTask::Capture {
        address: 0x1000,
        length: 0x10,
        sink,
        name: "ram.bin".to_string(),
        held: Resume::default(),
        hasher: Sha256::new(),
        at_baud: Some(115_200),
    }
}

/// Run a capture at a faster rate against `steps`, over a line at 38400 baud.
fn run_fast_capture(session: &mut Session<ScriptedTransport>, steps: Vec<SerialStep>) -> Vec<u8> {
    let line = ConsoleLine {
        baud: 38_400,
        ..a_console_line()
    };
    let (sink, landed) = a_sink();
    let serial = ScriptedSerial::new(steps);
    let work = session
        .start_console(serial, &line, a_fast_capture(sink), 0.0, no_wake())
        .expect("nothing else is running");
    pollster::block_on(work.run());
    assert!(session.harvest_console());
    lock(&landed).clone()
}

/// **A capture at a faster rate puts the line's own rate back.** The scripted
/// serial asserts every byte and both rate changes: the switch up, the capture,
/// one Ctrl-C, and the switch back. No `saveenv` is in it.
#[test]
fn a_capture_at_a_faster_rate_puts_the_rate_back() {
    let ram: Vec<u8> = (0..16u8).map(|i| i * 3 + 1).collect();
    let mut steps = vec![
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
    ];
    steps.extend(a_rate_switch(115_200));
    steps.extend(typed_line("md.b 0x1000 0x10"));
    steps.push(answered(&md_lines(0x1000, &ram)));
    steps.extend(typed_line("crc32 0x1000 0x10"));
    steps.push(answered(&format!(
        "crc32 for 00001000 ... 0000100f ==> {:08x}\r\n",
        pyrographer_core::codec::crc::crc32(&ram)
    )));
    // The way back: one Ctrl-C at the prompt, then the switch.
    steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
    steps.push(SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()));
    steps.extend(a_rate_switch(38_400));

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let landed = run_fast_capture(&mut session, steps);

    assert_eq!(landed, ram);
    let Some(Ok(Report::Console(ConsoleReport::Captured { left_at, .. }))) = &session.last else {
        panic!("a capture reports what it read: {:?}", ending(&session));
    };
    assert_eq!(*left_at, None, "the rate went back");
    let said = &session.console.transcript;
    assert!(said.contains("Switch baudrate to 115200"), "{said}");
    assert!(said.contains("Switch baudrate to 38400"), "{said}");
    assert!(
        !said.contains("00001000:"),
        "md.b's rows are not shown: {said}"
    );
}

/// **A capture that fails still puts the rate back, and keeps its own error.** The
/// board's `crc32` never agrees, so the capture gives up on the chunk. The rate
/// goes back all the same.
#[test]
fn a_capture_that_fails_at_a_faster_rate_still_puts_the_rate_back() {
    let ram = [0x42u8; 16];
    let mut steps = vec![
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
    ];
    steps.extend(a_rate_switch(115_200));
    for _ in 0..=pyrographer_core::uboot::CAPTURE_RETRIES {
        steps.extend(typed_line("md.b 0x1000 0x10"));
        steps.push(answered(&md_lines(0x1000, &ram)));
        steps.extend(typed_line("crc32 0x1000 0x10"));
        steps.push(answered("crc32 for 00001000 ... 0000100f ==> 00000000\r\n"));
    }
    steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
    steps.push(SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()));
    steps.extend(a_rate_switch(38_400));

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let landed = run_fast_capture(&mut session, steps);

    assert!(
        landed.is_empty(),
        "a chunk that never agreed is not written"
    );
    assert!(
        matches!(&session.last, Some(Err(Error::Protocol(why))) if why.contains("did not read back")),
        "{:?}",
        ending(&session)
    );
    assert!(
        session
            .console
            .transcript
            .contains("Switch baudrate to 38400"),
        "{}",
        session.console.transcript
    );
}

/// A console that does not go back is said twice: on the report of a capture that
/// did finish, and in the transcript, which outlasts either ending.
#[test]
fn a_console_that_does_not_go_back_is_named_with_the_rate_it_is_at() {
    let ram: Vec<u8> = (0..16u8).collect();
    let mut steps = vec![
        SerialStep::ExpectTx(INTERRUPT.to_vec()),
        SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
    ];
    steps.extend(a_rate_switch(115_200));
    steps.extend(typed_line("md.b 0x1000 0x10"));
    steps.push(answered(&md_lines(0x1000, &ram)));
    steps.extend(typed_line("crc32 0x1000 0x10"));
    steps.push(answered(&format!(
        "crc32 for 00001000 ... 0000100f ==> {:08x}\r\n",
        pyrographer_core::codec::crc::crc32(&ram)
    )));
    // The board refuses the way back, and stays at its prompt.
    steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
    steps.push(SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()));
    steps.extend(typed_line("setenv baudrate 38400"));
    steps.push(answered("## Baudrate 38400 bps not supported\r\n"));

    let mut session: Session<ScriptedTransport> = Session::new(ConfirmBy::Coordinate);
    let landed = run_fast_capture(&mut session, steps);

    assert_eq!(landed, ram, "the capture itself finished");
    let Some(Ok(Report::Console(ConsoleReport::Captured { left_at, .. }))) = &session.last else {
        panic!("a capture reports what it read: {:?}", ending(&session));
    };
    assert_eq!(*left_at, Some(115_200));
    let said = &session.console.transcript;
    assert!(
        said.contains("The console did not go back from 115200 to 38400 baud"),
        "{said}"
    );
    assert!(said.contains("power cycle"), "{said}");
}

/// **A capture lands under `.partial`, and is renamed once whole.** A capture that
/// stops leaves the file's own name alone and keeps what it wrote. Asking again
/// without the option refuses, and asking with it reads on from the chunk held.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_capture_file_lands_once_whole_and_is_continued_only_when_asked() {
    use crate::platform::open_capture;

    let dir = std::env::temp_dir().join(format!("pyrographer-gui-capture-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let path = dir.join("ram.bin");
    let partial = dir.join("ram.bin.partial");
    let chunk = CAPTURE_CHUNK as usize;
    let bytes: Vec<u8> = (0..chunk + 0x40).map(|i| (i * 5 + i / 253) as u8).collect();
    let len = bytes.len() as u64;

    // A capture whose port never opened: nothing was written, so no empty file is
    // left to refuse the next one.
    drop(open_capture(&path, len, false).expect("a capture that never started"));
    assert!(!partial.exists(), "an untouched partial file is taken away");

    // A capture that stops after its first chunk: dropped without a flush.
    let mut first = open_capture(&path, len, false).expect("a fresh capture");
    assert_eq!(first.name, "ram.bin");
    assert_eq!(first.held, Resume::default());
    pollster::block_on(first.writer.write_all(&bytes[..chunk])).expect("the first chunk");
    drop(first);
    assert!(
        !path.exists(),
        "a capture that stopped has no file of its own name"
    );
    assert_eq!(
        std::fs::read(&partial).expect("the partial file"),
        bytes[..chunk]
    );

    // Asked again without the option: refused, and the chunk is still there.
    let Err(Error::InvalidRequest(why)) = open_capture(&path, len, false).map(|_| ()) else {
        panic!("a partial file is not replaced unasked");
    };
    assert!(why.contains("Continue a capture that stopped"), "{why}");
    assert_eq!(
        std::fs::read(&partial).expect("the partial file").len(),
        chunk
    );

    // Asked with it: the chunk is held, and the rest lands the file.
    let mut second = open_capture(&path, len, true).expect("a capture to continue");
    assert_eq!(second.held.held, CAPTURE_CHUNK);
    assert_eq!(
        second.held.crc32,
        pyrographer_core::codec::crc::crc32(&bytes[..chunk])
    );
    pollster::block_on(second.writer.write_all(&bytes[chunk..])).expect("the rest");
    pollster::block_on(second.writer.flush()).expect("the file lands");
    pollster::block_on(second.writer.flush()).expect("a second flush finds it landed");
    assert!(!partial.exists(), "the partial file became the file");
    assert_eq!(std::fs::read(&path).expect("the file"), bytes);

    std::fs::remove_dir_all(&dir).ok();
}

/// Plan a write of `bytes` at `lba` on the session's disk, and confirm it.
#[cfg(target_os = "linux")]
fn a_confirmed_disk_write(
    session: &mut Session<ScriptedTransport>,
    lba: u64,
    bytes: &[u8],
) -> pyrographer_core::verbs::ConfirmedWrite {
    session.set_image(Some(an_image("an-image.bin", bytes.len() as u64)));
    run(
        session,
        Task::PlanWrite {
            aim: Aim::Lba(lba),
            image_bytes: bytes.len() as u64,
            image: a_reader(bytes.to_vec()),
            soc: None,
        },
    );
    let pending = session.pending.as_mut().expect("a plan is waiting");
    if let Confirmation::Typed { expected, typed } = &mut pending.confirmation {
        *typed = expected.clone();
    }
    let Some(Confirmed::Write(confirmed)) = session.confirm() else {
        panic!("the plan mints a write");
    };
    confirmed
}

/// **A write that was asked for a copy makes it first, of exactly what it
/// overwrites.** The copy holds the range's old bytes, the padding's sector
/// included, the report carries its SHA-256, and the write then lands.
#[test]
#[cfg(target_os = "linux")]
fn a_write_copies_what_it_overwrites_before_it_starts() {
    let (path, mut session) = a_disk_session("backup", 64);
    let before: Vec<u8> = (0..64 * 512usize).map(|i| (i % 7 + 100) as u8).collect();
    std::fs::write(&path, &before).expect("what the disk holds");
    // 1000 bytes: two sectors, the second padded.
    let bytes: Vec<u8> = (0..1000usize).map(|i| (i % 251) as u8).collect();
    let confirmed = a_confirmed_disk_write(&mut session, 8, &bytes);
    let (writer, copy) = a_sink();

    run(
        &mut session,
        Task::Write {
            confirmed,
            image: a_reader(bytes.clone()),
            backup: Some(Backup {
                name: "before.img".to_string(),
                writer,
            }),
        },
    );

    let Some(Ok(Report::Wrote { backup, .. })) = &session.last else {
        panic!("the write finished: {:?}", ending(&session));
    };
    let backup = backup.as_ref().expect("the copy is reported");
    assert_eq!(backup.name, "before.img");
    assert_eq!((backup.lba, backup.sectors), (8, 2));
    assert_eq!(*lock(&copy), before[8 * 512..10 * 512]);
    let mut hasher = Sha256::new();
    hasher.update(&before[8 * 512..10 * 512]);
    assert_eq!(backup.sha256, hasher.finish());

    let landed = std::fs::read(&path).expect("the disk");
    assert_eq!(&landed[8 * 512..8 * 512 + bytes.len()], &bytes[..]);
    let _ = std::fs::remove_file(&path);
}

/// A writer that fails, for a copy that cannot be written out.
#[cfg(target_os = "linux")]
struct Refusing;

#[cfg(target_os = "linux")]
impl pyrographer_core::image::ImageWriter for Refusing {
    fn write_all<'a>(
        &'a mut self,
        _buf: &'a [u8],
    ) -> pyrographer_core::image::BoxFuture<'a, pyrographer_core::Result<()>> {
        Box::pin(async { Err(Error::Io("the disk is full".to_string())) })
    }

    fn flush(&mut self) -> pyrographer_core::image::BoxFuture<'_, pyrographer_core::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// **A copy that does not finish stops the write before it starts.** The error
/// says nothing was written, and the disk holds what it held.
#[test]
#[cfg(target_os = "linux")]
fn a_copy_that_fails_writes_nothing_to_the_flash() {
    let (path, mut session) = a_disk_session("backup-fails", 64);
    let before: Vec<u8> = (0..64 * 512usize).map(|i| (i % 5 + 50) as u8).collect();
    std::fs::write(&path, &before).expect("what the disk holds");
    let bytes = vec![0xa5u8; 1024];
    let confirmed = a_confirmed_disk_write(&mut session, 8, &bytes);

    run(
        &mut session,
        Task::Write {
            confirmed,
            image: a_reader(bytes),
            backup: Some(Backup {
                name: "before.img".to_string(),
                writer: Box::new(Refusing),
            }),
        },
    );

    let Some(Err(error)) = &session.last else {
        panic!("a copy that fails is an error");
    };
    assert!(matches!(error, Error::BackupFailed(_)), "{error:?}");
    let said = error.to_string();
    assert!(
        said.contains("so nothing was written to the flash"),
        "{said}"
    );
    assert!(said.contains("the disk is full"), "{said}");
    assert_eq!(std::fs::read(&path).expect("the disk"), before);
    let _ = std::fs::remove_file(&path);
}

/// **A backup never overwrites a file**, lands under `.partial`, and takes the
/// file's own name only once it is whole.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_backup_file_never_replaces_one_and_lands_once_whole() {
    use crate::platform::open_backup;

    let dir = std::env::temp_dir().join(format!("pyrographer-gui-backup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let path = dir.join("before.img");
    let partial = dir.join("before.img.partial");

    // A file picked for a plan that was then dismissed: nothing was written, so
    // nothing is left behind to refuse the same name next time.
    drop(open_backup(&path).expect("a backup nobody used"));
    assert!(!partial.exists(), "an untouched partial file is taken away");

    let mut sink = open_backup(&path).expect("a fresh backup");
    assert_eq!(sink.name, "before.img");
    pollster::block_on(sink.writer.write_all(b"what was there")).expect("the copy");
    assert!(
        !path.exists(),
        "the name is taken only once the copy is whole"
    );

    // A second backup of the same name is refused while the first is under way.
    let Err(Error::InvalidRequest(why)) = open_backup(&path).map(|_| ()) else {
        panic!("a partial backup is not replaced");
    };
    assert!(why.contains("a backup never overwrites a file"), "{why}");

    pollster::block_on(sink.writer.flush()).expect("the copy lands");
    assert!(!partial.exists());
    assert_eq!(std::fs::read(&path).expect("the copy"), b"what was there");

    // And once it has landed, it is not replaced either.
    assert!(matches!(
        open_backup(&path).map(|_| ()),
        Err(Error::InvalidRequest(_))
    ));
    assert_eq!(std::fs::read(&path).expect("the copy"), b"what was there");
    std::fs::remove_dir_all(&dir).ok();
}
