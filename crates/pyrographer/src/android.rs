//! The Android commands: fastboot, and recovery's ADB sideload.
//!
//! An Android device has no flash agent, because fastboot reads no partition back
//! and ADB reaches no flash. So these commands are a group of their own rather
//! than forms of the block verbs, as `recover` is for a StarFive board.

use std::io::{IsTerminal, Write};

use pyrographer_core::adb::{self, Adb, PackageDevices, SideloadPlan};
use pyrographer_core::codec::android_image::{self, IDENTIFY_LEN};
use pyrographer_core::codec::fastboot::Variables;
use pyrographer_core::discovery::{DeviceInfo, Mode, Vendor};
use pyrographer_core::fastboot::{
    self, Fastboot, FlashPlan, RebootTarget, SlotChoice, UnlockPlan, UnlockVia,
};
use pyrographer_core::image::{FileAt, ReadAt};
use pyrographer_core::progress::{Cancel, Progress};
use pyrographer_core::transport::UsbTransport;
use pyrographer_core::{Error, verbs};

use super::{
    CliError, DeviceSelector, ProgressRenderer, Run, confirmed_that, connected, device_option,
    human_bytes, no_more, tapped, wire_log_option,
};

/// Run a `fastboot` action.
pub(super) fn cmd_fastboot(mut args: pico_args::Arguments) -> Run {
    let action: Option<String> = args
        .subcommand()
        .map_err(|e| CliError::Usage(format!("fastboot needs an action: {e}")))?;
    match action.as_deref() {
        Some("info") => fastboot_info(args),
        Some("getvar") => fastboot_getvar(args),
        Some("reboot") => fastboot_reboot(args),
        Some("boot") => fastboot_boot(args),
        Some("unlock") => fastboot_unlock(args),
        Some("set-active") => fastboot_set_active(args),
        Some("cmd") => fastboot_cmd(args),
        Some("flash") => fastboot_flash(args),
        Some(other) => Err(CliError::Usage(format!(
            "unknown fastboot action '{other}'. The actions are {FASTBOOT_ACTIONS}"
        ))),
        None => Err(CliError::Usage(format!(
            "fastboot needs an action: {FASTBOOT_ACTIONS}"
        ))),
    }
}

/// Every `fastboot` action, for a usage message.
const FASTBOOT_ACTIONS: &str = "info, getvar, reboot, boot, flash, unlock, set-active and cmd";

/// The Android device in `mode` to act on: the one named, or the only one there
/// is.
///
/// Only Android devices in `mode` count toward "the only one". A Rockchip board on
/// the bench beside a phone does not make `fastboot info` ask which device was
/// meant. A device named with `--device` that is in another mode is refused with
/// the mode it is in.
fn choose_android(
    selector: Option<&DeviceSelector>,
    mode: Mode,
) -> std::result::Result<DeviceInfo, CliError> {
    let devices = verbs::list()?;

    if let Some(selector) = selector {
        let found = devices
            .iter()
            .find(|device| selector.names(device))
            .cloned()
            .ok_or_else(|| {
                CliError::Usage(if devices.is_empty() {
                    format!("no connected device is {selector}, and no device is connected")
                } else {
                    format!(
                        "no connected device is {selector}. These are connected:\n{}",
                        connected(&devices)
                    )
                })
            })?;
        if found.vendor != Vendor::Android || found.mode != mode {
            return Err(Error::WrongMode {
                found: found.mode.name(),
                needed: mode.name(),
            }
            .into());
        }
        return Ok(found);
    }

    let mut matching: Vec<DeviceInfo> = devices
        .iter()
        .filter(|device| device.vendor == Vendor::Android && device.mode == mode)
        .cloned()
        .collect();
    match matching.len() {
        1 => Ok(matching.remove(0)),
        0 if devices.is_empty() => Err(Error::DeviceNotFound.into()),
        0 => Err(CliError::Usage(format!(
            "no Android device in {} is connected. These are:\n{}",
            mode.name(),
            connected(&devices)
        ))),
        n => Err(CliError::Usage(format!(
            "{n} Android devices in {} are connected and none was named. Pass --device to say \
             which:\n{}",
            mode.name(),
            connected(&matching)
        ))),
    }
}

/// `fastboot info`: every variable the device lists, laid out.
fn fastboot_info(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    no_more(args)?;

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    let variables = tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        Ok(pollster::block_on(fastboot.variables())?)
    })?;

    print!("{}", render_variables(&device, &variables));
    Ok(())
}

/// `fastboot getvar <name>`: one variable, or a finding that the device does not
/// know it.
fn fastboot_getvar(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let name: String = args.free_from_str().map_err(|_| {
        CliError::Usage("fastboot getvar needs the variable's name, as in `getvar product`".into())
    })?;
    no_more(args)?;

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    let value = tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        Ok(pollster::block_on(fastboot.getvar(&name))?)
    })?;
    match value {
        Some(value) => {
            println!("{value}");
            Ok(())
        }
        None => Err(CliError::Finding(format!(
            "the device does not report a variable named {name}"
        ))),
    }
}

/// `fastboot reboot [<target>]`: reboot to the system, the bootloader, fastbootd
/// or recovery.
fn fastboot_reboot(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let target: Option<String> = args
        .opt_free_from_str()
        .map_err(|e| CliError::Usage(format!("fastboot reboot takes one target: {e}")))?;
    no_more(args)?;
    let target = match target.as_deref() {
        None => RebootTarget::System,
        Some(name) => RebootTarget::parse(name).ok_or_else(|| {
            CliError::Usage(format!(
                "'{name}' is not a reboot target. The targets are system, bootloader, fastboot \
                 and recovery"
            ))
        })?,
    };

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        Ok(pollster::block_on(fastboot.reboot(target))?)
    })?;
    println!("Rebooting to {}.", target.name());
    Ok(())
}

/// `fastboot boot <image>`: stage a boot image and boot it from RAM, writing
/// nothing.
///
/// It takes no confirmation, as `db` takes none, because nothing on the phone is
/// changed. The file must be a boot image that fits one download, and that is
/// checked before a byte is sent.
fn fastboot_boot(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let path: String = args.free_from_str().map_err(|_| {
        CliError::Usage("fastboot boot needs the image to boot, as in `boot recovery.img`".into())
    })?;
    no_more(args)?;

    let mut image = FileAt::open(&path)?;
    let size = image.size();
    let kind = android_image::identify(&first_bytes(&mut image)?);

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        let variables = pollster::block_on(fastboot.variables())?;
        if let Some(why) = fastboot::boot_refusal(kind, size, &variables) {
            return Err(Error::InvalidRequest(why).into());
        }
        println!(
            "Booting {path} ({}) from RAM. Nothing is written to flash.",
            human_bytes(size)
        );
        let mut progress = ProgressRenderer::new("Sending", "Sent");
        progress.render(Progress::Started { total_bytes: size });
        let mut done = 0;
        pollster::block_on(fastboot.boot(
            &mut image,
            &mut |n| {
                done += n;
                progress.render(Progress::Advanced {
                    done_bytes: done,
                    total_bytes: size,
                });
            },
            &Cancel::new(),
        ))?;
        progress.render(Progress::Finished { done_bytes: done });
        Ok(())
    })?;
    println!("The device is booting the image.");
    Ok(())
}

/// The first bytes of an image, for what kind of file it is.
fn first_bytes(image: &mut FileAt) -> std::result::Result<Vec<u8>, CliError> {
    let mut first = vec![0u8; image.size().min(IDENTIFY_LEN as u64) as usize];
    pollster::block_on(image.read_at(0, &mut first))?;
    Ok(first)
}

/// `fastboot unlock --via flashing|oem`: unlock the bootloader, which erases the
/// phone.
///
/// The plan is printed first: the exact command, what the phone says about its
/// lock now, and the warning. Then the device's coordinate is typed back. A
/// keystroke agrees to whatever is on the screen, and typing the coordinate agrees
/// to one phone. `--yes` answers the question only with `--device` beside it,
/// which names the phone by another route.
fn fastboot_unlock(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let via: Option<String> = args
        .opt_value_from_str("--via")
        .map_err(|e| CliError::Usage(format!("--via takes flashing or oem: {e}")))?;
    no_more(args)?;
    let via = match via.as_deref() {
        Some(name) => UnlockVia::parse(name).ok_or_else(|| {
            CliError::Usage(format!(
                "--via takes flashing or oem, and '{name}' is neither"
            ))
        })?,
        None => {
            return Err(CliError::Usage(
                "fastboot unlock needs --via flashing or --via oem. Phones differ in which they \
                 take, and pyrographer never tries one after the other, because a second command \
                 after a refusal is a second destructive act"
                    .to_string(),
            ));
        }
    };
    if yes && selector.is_none() {
        return Err(CliError::Usage(
            "--yes answers an unlock only with --device naming the phone".to_string(),
        ));
    }

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        let plan = pollster::block_on(fastboot.plan_unlock(via))?;
        print!("{}", render_unlock_plan(&device, &plan));
        if let Some(why) = fastboot::unlock_refusal(&plan) {
            return Err(Error::InvalidRequest(why).into());
        }
        if dry_run {
            return Ok(());
        }
        if !typed_coordinate(yes, &coordinate(&device))? {
            println!("Nothing was sent.");
            return Ok(());
        }
        println!(
            "Sending `{}`. Answer the phone's own question on its screen.",
            plan.command()
        );
        let end =
            pollster::block_on(fastboot.unlock(plan.confirm(), &mut |line| println!("{line}")))?;
        println!("{}", end.describe());
        Ok(())
    })
}

/// The plan an unlock prints before it asks for agreement.
fn render_unlock_plan(device: &DeviceInfo, plan: &UnlockPlan) -> String {
    let unlocked = match plan.variables.unlocked() {
        Some(true) => "yes",
        Some(false) => "no",
        None => fastboot::NOT_REPORTED,
    };
    let mut out = format!(
        "Device:       {:04x}:{:04x}  {} ({})\n",
        device.vendor_id,
        device.product_id,
        coordinate(device),
        device.mode.name()
    );
    out.push_str(&format!(
        "Product:      {}\n",
        plan.variables.product().unwrap_or(fastboot::NOT_REPORTED)
    ));
    out.push_str(&format!(
        "Serial:       {}\n",
        plan.variables.serial().unwrap_or(fastboot::NOT_REPORTED)
    ));
    out.push_str(&format!("Unlocked now: {unlocked}\n"));
    out.push_str(&format!(
        "Secure:       {}\n",
        match plan.variables.secure() {
            Some(true) => "yes",
            Some(false) => "no",
            None => fastboot::NOT_REPORTED,
        }
    ));
    out.push_str(&format!("Sends:        {}\n", plan.command()));
    out.push_str(&format!("\n{}\n\n", fastboot::UNLOCK_WARNING));
    out
}

/// A device's coordinate, as `--device` takes it and as a confirmation is typed.
fn coordinate(device: &DeviceInfo) -> String {
    format!("{}:{}", device.bus_id, device.device_address)
}

/// Ask for `expected` to be typed back, unless `yes` already answered.
fn typed_coordinate(yes: bool, expected: &str) -> std::result::Result<bool, CliError> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliError::Usage(
            "an unlock erases the phone and needs confirmation, but no terminal is attached. \
             Pass --device and --yes to confirm it, or --dry-run to print the plan only"
                .to_string(),
        ));
    }
    eprint!("Type the device ({expected}) to unlock it, or anything else to stop: ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| Error::Io(format!("cannot read the answer: {e}")))?;
    Ok(answer.trim() == expected)
}

/// `fastboot flash <partition> <image>`: write an image to a named partition.
///
/// The plan comes first, and says what a fastboot write cannot promise: nothing
/// is read back. It names the partition the image lands in, with its slot, what
/// the file is, what it lays down against what the partition holds, and how many
/// downloads it takes. A refusal is printed in place of the question.
fn fastboot_flash(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let slot: Option<String> = args
        .opt_value_from_str("--slot")
        .map_err(|e| CliError::Usage(format!("--slot takes active, other, or a letter: {e}")))?;
    let product: Option<String> = args
        .opt_value_from_str("--product")
        .map_err(|e| CliError::Usage(format!("--product takes the device's codename: {e}")))?;
    let partition: String = args.free_from_str().map_err(|_| {
        CliError::Usage(
            "fastboot flash needs a partition and an image, as in `flash recovery twrp.img`".into(),
        )
    })?;
    let path: String = args.free_from_str().map_err(|_| {
        CliError::Usage(format!(
            "fastboot flash needs the image to write to `{partition}`"
        ))
    })?;
    no_more(args)?;
    let slot = match slot.as_deref() {
        None => SlotChoice::Active,
        Some(name) => SlotChoice::parse(name).ok_or_else(|| {
            CliError::Usage(format!(
                "--slot takes active, other, or a slot's letter, and '{name}' is none of them"
            ))
        })?,
    };

    let mut image = FileAt::open(&path)?;
    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        let plan = pollster::block_on(fastboot.plan_flash(&mut image, &partition, slot, product))?;
        print!("{}", render_flash_plan(&device, &path, &plan));
        if let Some(why) = fastboot::flash_refusal(&plan) {
            return Err(Error::InvalidRequest(why).into());
        }
        if dry_run {
            return Ok(());
        }
        if !super::confirmed(yes)? {
            println!("Nothing was written.");
            return Ok(());
        }

        let total = plan.image_size;
        let target = plan.target.clone();
        let mut progress = ProgressRenderer::new("Sending", "Sent");
        progress.render(Progress::Started { total_bytes: total });
        let mut done = 0u64;
        pollster::block_on(fastboot.flash(
            plan.confirm(),
            &mut image,
            &mut |line| eprintln!("  {line}"),
            &mut |n| {
                done += n;
                progress.render(Progress::Advanced {
                    done_bytes: done.min(total),
                    total_bytes: total,
                });
            },
            &Cancel::new(),
        ))?;
        progress.render(Progress::Finished { done_bytes: done });
        println!("Wrote `{target}`. {}", fastboot::NOT_READ_BACK);
        Ok(())
    })
}

/// The plan a fastboot flash prints before it asks for agreement.
fn render_flash_plan(device: &DeviceInfo, path: &str, plan: &FlashPlan) -> String {
    let mut out = format!(
        "Device:       {:04x}:{:04x}  {} ({})\n",
        device.vendor_id,
        device.product_id,
        coordinate(device),
        device.mode.name()
    );
    out.push_str(&format!(
        "Product:      {}{}\n",
        plan.product.as_deref().unwrap_or(fastboot::NOT_REPORTED),
        match &plan.named_product {
            Some(named) => format!(" (named: {named})"),
            None => String::new(),
        }
    ));
    out.push_str(&format!(
        "Unlocked:     {}\n",
        match plan.unlocked {
            Some(true) => "yes",
            Some(false) => "no. A locked bootloader refuses a flash",
            None => fastboot::NOT_REPORTED,
        }
    ));
    out.push_str(&format!(
        "Partition:    {}{}\n",
        plan.target,
        match &plan.slot {
            Some(slot) => format!(" (slot {slot})"),
            None => String::new(),
        }
    ));
    out.push_str(&format!(
        "Holds:        {}\n",
        plan.partition_size
            .map(human_bytes)
            .unwrap_or_else(|| fastboot::NOT_REPORTED.to_string())
    ));
    out.push_str(&format!(
        "Image:        {path} ({}), {}\n",
        human_bytes(plan.image_size),
        plan.kind.name()
    ));
    if plan.written_size != plan.image_size {
        out.push_str(&format!(
            "Lays down:    {}\n",
            human_bytes(plan.written_size)
        ));
    }
    out.push_str(&format!(
        "Sends:        {}\n",
        match (plan.splits().len(), plan.max_download) {
            (1, _) => "one download".to_string(),
            (n, Some(limit)) => format!(
                "{n} downloads of up to {} each, as sparse images",
                human_bytes(limit)
            ),
            (n, None) => format!("{n} downloads"),
        }
    ));
    out.push_str(&format!("Read back:    no. {}\n", fastboot::NOT_READ_BACK));
    if let Some(caution) = fastboot::flash_caution(plan) {
        out.push_str(&format!("\nWarning: {caution}\n"));
    }
    out.push('\n');
    out
}

/// `fastboot set-active <slot>`: make a slot the one the device boots.
fn fastboot_set_active(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let slot: String = args.free_from_str().map_err(|_| {
        CliError::Usage("fastboot set-active needs a slot, as in `set-active b`".into())
    })?;
    no_more(args)?;

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        Ok(pollster::block_on(fastboot.set_active(&slot))?)
    })?;
    println!("Slot {slot} is active.");
    Ok(())
}

/// `fastboot cmd <text>`: one command, sent as it is, with no plan and no gate.
///
/// It reaches every command the planned actions gate or refuse, and the help
/// says so. The device's lines are printed as they arrive, and then the answer.
fn fastboot_cmd(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let text: String = args.free_from_str().map_err(|_| {
        CliError::Usage(
            "fastboot cmd needs the command, quoted, as in `cmd \"oem device-info\"`".into(),
        )
    })?;
    no_more(args)?;

    let device = choose_android(selector.as_ref(), Mode::Fastboot)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    let answer = tapped(transport, wire.as_deref(), |line| {
        let mut fastboot = Fastboot::new(line);
        Ok(pollster::block_on(fastboot.run(
            &text,
            fastboot::SLOW_REPLY,
            &mut |line| println!("{line}"),
        ))?)
    })?;
    if !answer.is_empty() {
        println!("{answer}");
    }
    Ok(())
}

/// `sideload <package>`: send an update package to recovery's sideload.
///
/// The phone has to be in recovery, at *Apply update*, *Apply from ADB*. The plan
/// is printed first: the state the phone connected in, the device it says it is,
/// and the device the package names. A mismatch is a warning on the plan. Recovery
/// checks the package's signature and its device itself before it installs, and the
/// phone's screen is where it says whether the install worked.
pub(super) fn cmd_sideload(mut args: pico_args::Arguments) -> Run {
    let selector = device_option(&mut args)?;
    let wire = wire_log_option(&mut args)?;
    let yes = args.contains("--yes");
    let dry_run = args.contains("--dry-run");
    let path: String = args.free_from_str().map_err(|_| {
        CliError::Usage("sideload needs the update package, as in `sideload lineage.zip`".into())
    })?;
    no_more(args)?;

    let mut package = FileAt::open(&path)?;
    let device = choose_android(selector.as_ref(), Mode::Adb)?;
    let transport = pollster::block_on(UsbTransport::open_android(&device))?;
    tapped(transport, wire.as_deref(), |line| {
        let mut adb = pollster::block_on(Adb::connect(line))?;
        let plan = pollster::block_on(adb::plan_sideload(&adb, &mut package))?;
        print!("{}", render_sideload_plan(&device, &path, &plan));
        if let Some(why) = adb::sideload_refusal(&plan) {
            return Err(Error::InvalidRequest(why).into());
        }
        if dry_run {
            return Ok(());
        }
        if !confirmed_that(yes, NO_TERMINAL_FOR_SIDELOAD)? {
            println!("Nothing was sent.");
            return Ok(());
        }

        // Recovery reads the package to verify it and again to install it, so the
        // bar is measured against twice its size.
        let total = plan.size * 2;
        let mut progress = ProgressRenderer::new("Sending", "Sent");
        progress.render(Progress::Started { total_bytes: total });
        let mut done = 0u64;
        pollster::block_on(adb.sideload(
            plan.confirm(),
            &mut package,
            &mut |n| {
                done += n;
                progress.render(Progress::Advanced {
                    done_bytes: done.min(total),
                    total_bytes: total,
                });
            },
            &Cancel::new(),
        ))?;
        progress.render(Progress::Finished { done_bytes: done });
        println!("{}", adb::SIDELOAD_RESULT);
        Ok(())
    })
}

/// What a non-interactive sideload is told.
const NO_TERMINAL_FOR_SIDELOAD: &str = "this command installs an update package on the phone and \
     needs confirmation, but no terminal is attached. Pass --yes to confirm it, or --dry-run to \
     print the plan only.";

/// The plan a sideload prints before it asks for agreement.
fn render_sideload_plan(device: &DeviceInfo, path: &str, plan: &SideloadPlan) -> String {
    let mut out = format!(
        "Device:       {:04x}:{:04x}  {} ({})\n",
        device.vendor_id,
        device.product_id,
        coordinate(device),
        device.mode.name()
    );
    out.push_str(&format!(
        "State:        {}\n",
        if plan.banner.state.is_empty() {
            "not reported"
        } else {
            &plan.banner.state
        }
    ));
    out.push_str(&format!(
        "Phone says:   {}\n",
        plan.banner.device().unwrap_or(fastboot::NOT_REPORTED)
    ));
    out.push_str(&format!(
        "Serial:       {}\n",
        plan.serial.as_deref().unwrap_or(fastboot::NOT_REPORTED)
    ));
    out.push_str(&format!(
        "Package:      {path} ({})\n",
        human_bytes(plan.size)
    ));
    out.push_str(&format!(
        "Package for:  {}\n",
        match &plan.package {
            PackageDevices::Named(devices) => devices.join(", "),
            PackageDevices::NoneNamed => "no device named".to_string(),
            PackageDevices::Unreadable(why) => format!("not read: {why}"),
        }
    ));
    if let Some(caution) = adb::sideload_caution(plan) {
        out.push_str(&format!("\nWarning: {caution}\n"));
    }
    out.push_str(
        "\nRecovery checks the package's signature before it installs it, and asks on its own \
         screen about one it cannot check.\n\n",
    );
    out
}

/// What a device's variables say, laid out for a person deciding what to do with
/// the device.
///
/// The summary comes first, in the order a plan reads it, and says "not reported"
/// for what the device left out rather than guessing. The partitions follow, then
/// every variable as the device listed it, because the full list is what pins a
/// bootloader's answers.
fn render_variables(device: &DeviceInfo, variables: &Variables) -> String {
    let mut out = format!(
        "Device:       {:04x}:{:04x}  {}:{} ({})\n",
        device.vendor_id,
        device.product_id,
        device.bus_id,
        device.device_address,
        device.mode.name()
    );
    for (label, value) in fastboot::summary(variables) {
        out.push_str(&format!("{:<14}{value}\n", format!("{label}:")));
    }
    out.push_str(&format!(
        "Download:     {}\n",
        match variables.max_download_size() {
            Some(bytes) => format!("up to {} at a time", human_bytes(bytes)),
            None => fastboot::NOT_REPORTED.to_string(),
        }
    ));

    let partitions = variables.partitions();
    if partitions.is_empty() {
        out.push_str("\nThe device names no partitions.\n");
    } else {
        out.push_str("\nPartitions:\n");
        let width = partitions
            .iter()
            .map(|partition| partition.name.len())
            .max()
            .unwrap_or(0);
        for partition in &partitions {
            let size = partition
                .size
                .map(human_bytes)
                .unwrap_or_else(|| "size not reported".to_string());
            let line = format!(
                "  {:<width$}  {:>12}  {}",
                partition.name,
                size,
                partition.kind.as_deref().unwrap_or("")
            );
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }

    if !variables.is_empty() {
        out.push_str("\nEvery variable, as the device listed it:\n");
        for (name, value) in variables.entries() {
            out.push_str(&format!("  {name}: {value}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> DeviceInfo {
        DeviceInfo {
            vendor: Vendor::Android,
            vendor_id: 0x18d1,
            product_id: 0x4ee0,
            bcd_usb: 0x0200,
            mode: Mode::Fastboot,
            bus_id: "003".to_string(),
            device_address: 21,
            port_chain: Vec::new(),
            serial: None,
        }
    }

    /// The summary says what the device reported, and says so where it reported
    /// nothing.
    #[test]
    fn the_variables_are_laid_out_with_what_was_not_reported_said() {
        let variables = Variables::from_lines([
            "version-bootloader: HHZ20h",
            "product: hammerhead",
            "secure: yes",
            "unlocked: no",
            "max-download-size: 0x40000000",
            "partition-size:boot: 0x0000000001680000",
            "partition-type:boot: raw",
            "partition-size:recovery: 0x0000000001680000",
        ]);
        let shown = render_variables(&phone(), &variables);
        assert!(
            shown.contains("Device:       18d1:4ee0  003:21 (fastboot)"),
            "{shown}"
        );
        assert!(shown.contains("Product:      hammerhead"), "{shown}");
        assert!(shown.contains("Serial:       not reported"), "{shown}");
        assert!(shown.contains("Answered by:  not reported"), "{shown}");
        assert!(shown.contains("Unlocked:     no"), "{shown}");
        assert!(shown.contains("Slots:        not reported"), "{shown}");
        assert!(
            shown.contains("Download:     up to 1.00 GiB at a time"),
            "{shown}"
        );
        assert!(shown.contains("  boot         22.50 MiB  raw"), "{shown}");
        assert!(shown.contains("  recovery     22.50 MiB\n"), "{shown}");
        assert!(shown.contains("  partition-type:boot: raw"), "{shown}");
    }

    #[test]
    fn slots_read_as_a_count_and_the_active_one() {
        let variables =
            Variables::from_lines(["slot-count: 2", "current-slot: b", "is-userspace: yes"]);
        let shown = render_variables(&phone(), &variables);
        assert!(shown.contains("Slots:        2, active b"), "{shown}");
        assert!(
            shown.contains("Answered by:  fastbootd, in Android's userspace"),
            "{shown}"
        );
        assert!(shown.contains("The device names no partitions."), "{shown}");

        let single = Variables::from_lines(["slot-count: 0"]);
        assert!(render_variables(&phone(), &single).contains("Slots:        none"));
    }

    /// The unlock plan names the command, the lock state found, and the warning.
    #[test]
    fn the_unlock_plan_says_what_it_sends_and_what_it_erases() {
        let plan = UnlockPlan {
            via: UnlockVia::Oem,
            variables: Variables::from_lines(["product: dumpling", "unlocked: no"]),
        };
        let shown = render_unlock_plan(&phone(), &plan);
        assert!(
            shown.contains("Device:       18d1:4ee0  003:21 (fastboot)"),
            "{shown}"
        );
        assert!(shown.contains("Product:      dumpling"), "{shown}");
        assert!(shown.contains("Serial:       not reported"), "{shown}");
        assert!(shown.contains("Unlocked now: no"), "{shown}");
        assert!(shown.contains("Sends:        oem unlock"), "{shown}");
        assert!(shown.contains(fastboot::UNLOCK_WARNING), "{shown}");
    }

    /// The sideload plan names the state, both ends' devices, and the package.
    #[test]
    fn the_sideload_plan_names_both_ends() {
        let mut adb_phone = phone();
        adb_phone.mode = Mode::Adb;
        let plan = SideloadPlan {
            size: 1 << 30,
            serial: Some("A5010-1".to_string()),
            banner: pyrographer_core::codec::adb::Banner::parse(
                b"sideload::ro.product.device=dumpling;",
            ),
            package: PackageDevices::Named(vec!["dumpling".to_string()]),
        };
        let shown = render_sideload_plan(&adb_phone, "lineage.zip", &plan);
        assert!(
            shown.contains("Device:       18d1:4ee0  003:21 (ADB)"),
            "{shown}"
        );
        assert!(shown.contains("State:        sideload"), "{shown}");
        assert!(shown.contains("Phone says:   dumpling"), "{shown}");
        assert!(shown.contains("Serial:       A5010-1"), "{shown}");
        assert!(
            shown.contains("Package:      lineage.zip (1.00 GiB)"),
            "{shown}"
        );
        assert!(shown.contains("Package for:  dumpling"), "{shown}");

        let unread = SideloadPlan {
            package: PackageDevices::Unreadable("it is compressed".to_string()),
            ..plan
        };
        assert!(
            render_sideload_plan(&adb_phone, "x.zip", &unread)
                .contains("Package for:  not read: it is compressed")
        );
    }

    /// The flash plan names the partition, the image, the downloads, and that
    /// nothing is read back.
    #[test]
    fn the_flash_plan_says_what_lands_where_and_that_it_is_not_read_back() {
        let mut image = b"ANDROID!kernel".to_vec();
        let mut device = Fastboot::new(
            pyrographer_core::transport::testing::ScriptedTransport::new(
                pyrographer_core::testing::fastboot_plan_variables(&[
                    "product: hammerhead",
                    "unlocked: yes",
                    "partition-size:recovery: 0x1680000",
                    "has-slot:recovery: no",
                    "is-logical:recovery: no",
                ]),
            ),
        );
        let plan =
            pollster::block_on(device.plan_flash(&mut image, "recovery", SlotChoice::Active, None))
                .unwrap();
        let shown = render_flash_plan(&phone(), "lineage-recovery.img", &plan);
        assert!(shown.contains("Product:      hammerhead"), "{shown}");
        assert!(shown.contains("Partition:    recovery\n"), "{shown}");
        assert!(shown.contains("Holds:        22.50 MiB"), "{shown}");
        assert!(
            shown.contains("Image:        lineage-recovery.img (14 B), a boot image"),
            "{shown}"
        );
        assert!(shown.contains("Sends:        one download"), "{shown}");
        assert!(shown.contains("Read back:    no."), "{shown}");
        assert!(!shown.contains("Warning"), "{shown}");
    }

    /// A device that counts its slots and does not answer `has-slot` gets the bare
    /// name, and the plan says the bootloader decides which slot that is.
    #[test]
    fn the_flash_plan_warns_where_the_slot_is_unanswered() {
        let mut image = b"ANDROID!kernel".to_vec();
        let mut steps = pyrographer_core::testing::fastboot_plan_variables(&[
            "product: hammerhead",
            "unlocked: yes",
            "slot-count: 2",
            "current-slot: a",
            "partition-size:recovery: 0x1680000",
            "is-logical:recovery: no",
        ]);
        steps.extend([
            pyrographer_core::transport::testing::Step::ExpectWrite(
                b"getvar:has-slot:recovery".to_vec(),
            ),
            pyrographer_core::transport::testing::Step::Reply(b"FAILunknown variable".to_vec()),
        ]);
        let mut device =
            Fastboot::new(pyrographer_core::transport::testing::ScriptedTransport::new(steps));
        let plan =
            pollster::block_on(device.plan_flash(&mut image, "recovery", SlotChoice::Active, None))
                .unwrap();
        let shown = render_flash_plan(&phone(), "lineage-recovery.img", &plan);
        assert!(shown.contains("Partition:    recovery\n"), "{shown}");
        assert!(
            shown.contains("Warning: The device has slots, and does not say whether `recovery`"),
            "{shown}"
        );
    }
}
