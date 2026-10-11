//! The Android commands: fastboot, and recovery's ADB sideload.
//!
//! An Android device has no flash agent, because fastboot reads no partition back
//! and ADB reaches no flash. So these commands are a group of their own rather
//! than forms of the block verbs, as `recover` is for a StarFive board.

use pyrographer_core::codec::fastboot::Variables;
use pyrographer_core::discovery::{DeviceInfo, Mode, Vendor};
use pyrographer_core::fastboot::{Fastboot, RebootTarget};
use pyrographer_core::transport::UsbTransport;
use pyrographer_core::{Error, verbs};

use super::{
    CliError, DeviceSelector, Run, connected, device_option, human_bytes, no_more, tapped,
    wire_log_option,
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
        Some(other) => Err(CliError::Usage(format!(
            "unknown fastboot action '{other}'. The actions are info, getvar and reboot"
        ))),
        None => Err(CliError::Usage(
            "fastboot needs an action: info, getvar or reboot".to_string(),
        )),
    }
}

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

/// What a device's variables say, laid out for a person deciding what to do with
/// the device.
///
/// The summary comes first, in the order a plan reads it, and says "not reported"
/// for what the device left out rather than guessing. The partitions follow, then
/// every variable as the device listed it, because the full list is what pins a
/// bootloader's answers.
fn render_variables(device: &DeviceInfo, variables: &Variables) -> String {
    let said = |value: Option<&str>| value.unwrap_or("not reported").to_string();
    let yes_no = |value: Option<bool>| match value {
        Some(true) => "yes".to_string(),
        Some(false) => "no".to_string(),
        None => "not reported".to_string(),
    };

    let mut out = format!(
        "Device:       {:04x}:{:04x}  {}:{} ({})\n",
        device.vendor_id,
        device.product_id,
        device.bus_id,
        device.device_address,
        device.mode.name()
    );
    out.push_str(&format!(
        "Answered by:  {}\n",
        match variables.is_userspace() {
            Some(true) => "fastbootd, in Android's userspace",
            Some(false) => "the bootloader",
            None => "not reported",
        }
    ));
    out.push_str(&format!("Product:      {}\n", said(variables.product())));
    out.push_str(&format!("Serial:       {}\n", said(variables.serial())));
    out.push_str(&format!(
        "Bootloader:   {}\n",
        said(variables.bootloader_version())
    ));
    out.push_str(&format!("Unlocked:     {}\n", yes_no(variables.unlocked())));
    out.push_str(&format!("Secure:       {}\n", yes_no(variables.secure())));
    out.push_str(&format!(
        "Slots:        {}\n",
        match (variables.slot_count(), variables.current_slot()) {
            (Some(count), Some(slot)) if count > 1 => format!("{count}, active {slot}"),
            (Some(count), None) if count > 1 => format!("{count}"),
            (Some(_), _) => "none".to_string(),
            (None, Some(slot)) => format!("active {slot}"),
            (None, None) => "not reported".to_string(),
        }
    ));
    out.push_str(&format!(
        "Download:     {}\n",
        match variables.max_download_size() {
            Some(bytes) => format!("up to {} at a time", human_bytes(bytes)),
            None => "not reported".to_string(),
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
}
