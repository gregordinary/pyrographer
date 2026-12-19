//! What the operating system says about its own block devices, as a sans-I/O
//! codec.
//!
//! The Block backend is the first target the host also owns. That raises three
//! questions: which disk carries the running system, what else holds a device, and
//! how big it is. On Linux, text read from `/sys` and `/proc` answers them. This
//! module parses that text as a wire format. Its functions take strings and a
//! topology and return answers, and open nothing.
//!
//! The parsing is pure so that the guard can be tested. The central function is
//! [`physical_disks_under`], the transitive walk that decides which disks a write
//! must refuse. An error in it destroys the machine the tool runs on. Because it is
//! pure, it is tested exhaustively against topologies a test describes. A test
//! machine cannot be relied on to have the LVM-over-LUKS arrangement the walk
//! exists for.
//!
//! The thin readers that fetch this text from a real `/sys` are in the parent
//! module. Everything here is pure.

/// Where a block device sits: the transport it is attached through, as far as its
/// position in the sysfs tree reveals.
///
/// No sysfs attribute names the bus. A device's resolved path runs through the
/// controller it is attached to, so the path components identify it.
/// [`Unknown`](Bus::Unknown) is an answer, not a failure: the device is on a bus
/// this code does not recognize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bus {
    /// A USB-attached device. The common case for removable media, and for a
    /// board presenting itself as mass storage.
    Usb,
    /// An NVMe device.
    Nvme,
    /// SATA or PATA, through the ATA layer.
    Ata,
    /// SCSI, including most USB bridges' inner layer.
    Scsi,
    /// An SD or eMMC host controller, where the card did not say which it is.
    Mmc,
    /// An eMMC on an SD/MMC host controller: a card whose `device/type` reads
    /// `MMC`. A board running Linux from an SD card or USB drive sees its own eMMC
    /// this way.
    Emmc,
    /// An SD card in an SD/MMC host controller: a card whose `device/type` reads
    /// `SD`.
    Sd,
    /// A virtio device, as a virtual machine sees its disks.
    Virtio,
    /// No hardware behind it: a loop device, a device-mapper target, zram.
    Virtual,
    /// A bus this does not recognize.
    Unknown,
}

impl Bus {
    /// The name a report prints.
    pub fn name(&self) -> &'static str {
        match self {
            Bus::Usb => "usb",
            Bus::Nvme => "nvme",
            Bus::Ata => "ata",
            Bus::Scsi => "scsi",
            Bus::Mmc => "mmc",
            Bus::Emmc => "emmc",
            Bus::Sd => "sd",
            Bus::Virtio => "virtio",
            Bus::Virtual => "virtual",
            Bus::Unknown => "unknown",
        }
    }
}

/// Read the bus out of a device's resolved sysfs path.
///
/// It checks the most specific bus first. A USB disk's path runs through a SCSI
/// host and target too, because a USB mass-storage bridge presents a SCSI device.
/// What a report needs about such a disk is that it is removable and on a cable,
/// so it reads as [`Usb`](Bus::Usb). A SATA disk's path runs through `ataN`
/// before its SCSI host, and reads as [`Ata`](Bus::Ata). What is left with a
/// SCSI host and target in its path (SAS, a SCSI card, iSCSI) is
/// [`Scsi`](Bus::Scsi).
pub fn bus_from_path(path: &str) -> Bus {
    for (needle, bus) in [
        ("/usb", Bus::Usb),
        ("/nvme", Bus::Nvme),
        ("/virtio", Bus::Virtio),
        ("/mmc_host", Bus::Mmc),
        ("/ata", Bus::Ata),
    ] {
        if path.contains(needle) {
            return bus;
        }
    }
    if has_scsi_target(path) {
        return Bus::Scsi;
    }
    if path.contains("/virtual/") {
        return Bus::Virtual;
    }
    Bus::Unknown
}

/// Whether a sysfs path runs through a SCSI host and, below it, one of its
/// targets: `.../host2/target2:0:0/...`, which is how the kernel places every
/// SCSI disk. A SAS disk has its port and end device between the two.
fn has_scsi_target(path: &str) -> bool {
    let mut components = path.split('/');
    components.any(|component| {
        component
            .strip_prefix("host")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }) && components.any(|component| component.starts_with("target"))
}

/// An SD/MMC device's bus, from its card's `device/type` attribute.
///
/// The kernel's MMC core names an eMMC `MMC` and an SD card `SD`, and a card
/// with an I/O function `SDIO` or `SDcombo` **\[DOC\]**. `bus_from_path` sees
/// only the host controller, which an eMMC and an SD card share, so the card's own
/// word decides. Anything else, or no attribute, leaves [`Mmc`](Bus::Mmc).
pub fn mmc_bus(card_type: Option<&str>) -> Bus {
    match card_type.map(str::trim) {
        Some("MMC") => Bus::Emmc,
        Some("SD") => Bus::Sd,
        _ => Bus::Mmc,
    }
}

/// Text a device supplied, as text safe to print, or `None` when nothing is left.
///
/// A USB device's serial string and a SCSI device's model come from the device's
/// own descriptors, so a device can put any character in them. A control character
/// printed to a terminal can move its cursor or change what it shows. Each one is
/// replaced by `U+FFFD`, as [`Label`](crate::codec::contents::Label) does for a
/// header's name. Surrounding whitespace is trimmed first.
pub fn printable(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| crate::codec::printable(text))
}

/// The first fact that differs between a device as it was listed and as it is
/// listed now, as a sentence. `None` when every one agrees.
///
/// Each fact is a name and a value, in the same order on both sides.
pub fn changed(listed: &[(&str, String)], now: &[(&str, String)]) -> Option<String> {
    listed
        .iter()
        .zip(now)
        .find(|((_, before), (_, after))| before != after)
        .map(|((name, before), (_, after))| {
            format!("Its {name} is now {after}, and the listing said {before}.")
        })
}

/// The unit `/sys/block/<disk>/size` counts in, which is always 512 bytes,
/// whatever the device's logical block size.
///
/// A disk reporting 4096-byte logical blocks still reports its size here in
/// 512-byte units. Reading it as logical blocks would overstate such a disk eight
/// times over. A plan built on that figure would promise to write past the end of
/// the device.
pub const SYSFS_SECTOR: u64 = 512;

/// One line of `/proc/self/mountinfo`, as far as the guard reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The filesystem's device number, `major:minor`.
    ///
    /// A filesystem with no single block device has an anonymous number, major
    /// `0`. It names no device in `/sys/dev/block`. btrfs, ZFS, bcachefs, overlay,
    /// NFS and every virtual filesystem have one.
    pub number: String,
    /// Where it is mounted, with the kernel's octal escapes undone.
    pub point: String,
    /// The filesystem type, such as `ext4` or `btrfs`.
    pub fs_type: String,
    /// What it was mounted from, as the filesystem names it: a device path, a
    /// dataset name, or a word such as `proc`. Octal escapes undone.
    pub source: String,
}

impl Mount {
    /// Whether the device number is anonymous, so the device has to be found
    /// another way. See [`number`](Self::number).
    pub fn is_anonymous(&self) -> bool {
        self.number.starts_with("0:")
    }
}

/// Every mounted filesystem, in the order `/proc/self/mountinfo` lists them.
///
/// A mount is matched to a device **by number** where the number names one. The
/// source path can be a symlink, a bind mount, or absent entirely. A device
/// mounted at several places appears once for each.
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // Fields are 1-indexed in the kernel's documentation: 3 is the device
        // number and 5 is the mount point. Optional fields follow, up to a lone
        // `-`, and then the filesystem type and the source.
        if fields.len() < 5 {
            continue;
        }
        let (fs_type, source) = match fields.iter().position(|field| *field == "-") {
            Some(dash) => (
                fields.get(dash + 1).copied().unwrap_or_default(),
                fields.get(dash + 2).copied().unwrap_or_default(),
            ),
            None => ("", ""),
        };
        mounts.push(Mount {
            number: fields[2].to_string(),
            point: unescape_octal(fields[4]),
            fs_type: fs_type.to_string(),
            source: unescape_octal(source),
        });
    }
    mounts
}

/// Undo the kernel's escapes in a mountinfo field: a space as `\040`, a tab as
/// `\011`, a newline as `\012` and a backslash as `\134`.
pub fn unescape_octal(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let digits = bytes.get(at + 1..at + 4);
        match digits {
            Some(digits)
                if bytes[at] == b'\\' && digits.iter().all(|d| (b'0'..=b'7').contains(d)) =>
            {
                let value = digits
                    .iter()
                    .fold(0u32, |value, d| value * 8 + u32::from(d - b'0'));
                match u8::try_from(value) {
                    Ok(byte) => out.push(byte),
                    Err(_) => out.extend_from_slice(&bytes[at..at + 4]),
                }
                at += 4;
            }
            _ => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mount `/` is mounted from.
///
/// On any ordinary desktop its device is **not a disk**: it is routinely a
/// device-mapper target, built through several layers on a disk.
/// [`physical_disks_under`] turns its device into the disks a write guard
/// refuses.
pub fn root_mount(mounts: &[Mount]) -> Option<&Mount> {
    mounts.iter().find(|mount| mount.point == "/")
}

/// The devices of the btrfs filesystem that holds `name`, given the listing of
/// `/sys/fs/btrfs`: each filesystem's UUID with the kernel names in its
/// `devices/` directory.
///
/// A btrfs filesystem can span several devices, and its mount names only one of
/// them as its source. Every device of it holds the filesystem. `None` when no
/// listed filesystem holds `name`.
pub fn btrfs_members(filesystems: &[(String, Vec<String>)], name: &str) -> Option<Vec<String>> {
    filesystems
        .iter()
        .find(|(_, devices)| devices.iter().any(|device| device == name))
        .map(|(_, devices)| devices.clone())
}

/// Whether a mount point belongs to the running system, rather than to media
/// somebody plugged in and a desktop mounted for them.
///
/// The distinction decides which of two different refusals a device gets. A mount
/// under `/media`, `/run/media` or `/mnt` is somebody's media. Every other mount
/// point, such as `/`, `/boot` or `/var`, is taken to be the system's.
///
/// The rule costs no safety. A mounted device is one the kernel holds, so `O_EXCL`
/// refuses it at the open, whatever this function answers. The answer changes only
/// which refusal a person sees, and whether it offers a remedy. Media gets "unmount
/// it first", which is true and actionable. The system's own disks keep the refusal
/// with no override, because writing one destroys the machine. Writing an
/// automounted SD card does not.
pub fn is_system_mount(point: &str) -> bool {
    const MEDIA: [&str; 3] = ["/media", "/run/media", "/mnt"];
    !MEDIA
        .iter()
        .any(|root| point == *root || point.starts_with(&format!("{root}/")))
}

/// Every device in use as swap, by kernel name.
///
/// Swap holds a device as firmly as a mount does, and appears in no mount table.
/// A check that consulted only mounts would call an active swap device free.
/// `O_EXCL` refuses an active swap device (measured).
pub fn parse_swaps(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|path| path.strip_prefix("/dev/"))
        .map(|name| name.to_string())
        .collect()
}

/// How block devices are stacked, to the extent the guard asks.
///
/// It is a seam, so that [`physical_disks_under`] can be tested against topologies
/// a test describes. The real implementation reads `/sys`, and the tests supply a
/// map. Both answer the same questions, which are the only ones the walk
/// asks.
pub trait Topology {
    /// What this device is built on: the contents of its `slaves/` directory.
    ///
    /// Empty for anything that is not a mapped or composed device.
    fn slaves(&self, name: &str) -> Vec<String>;

    /// Whether this device is a partition of some disk.
    ///
    /// It is asked separately from
    /// [`partition_parent`](Topology::partition_parent), so that "not a partition"
    /// and "a partition whose disk could not be determined" are different answers.
    /// Collapsing them would let the second be reported as a disk in its own right.
    /// A caller would then refuse `sda1` and leave `sda` writable.
    fn is_partition(&self, name: &str) -> bool;

    /// The whole disk a partition belongs to.
    fn partition_parent(&self, name: &str) -> Option<String>;

    /// Whether this device exists at all, so a walk over a stale name stops
    /// rather than inventing a disk.
    fn exists(&self, name: &str) -> bool;

    /// The card an eMMC hardware partition belongs to, named by the card's user
    /// area: `mmcblk0` for `mmcblk0boot0`.
    ///
    /// The default reads the kernel's own name, as [`emmc_hardware_parent`] does.
    /// The kernel names these devices one way on every machine, so there is nothing
    /// for an implementation to look up.
    fn hardware_parent(&self, name: &str) -> Option<String> {
        emmc_hardware_parent(name).map(|(card, _)| card)
    }
}

/// The card an eMMC hardware partition belongs to, and which area of it the
/// device is. `None` for every other device.
///
/// An eMMC has more than the user area that a partition table divides. Its two
/// boot partitions, its general-purpose partitions and its replay-protected block
/// are separate areas of the same card. Linux gives each one a disk of its own:
/// `mmcblk0boot0`, `mmcblk0boot1`, `mmcblk0gp1` and `mmcblk0rpmb` beside
/// `mmcblk0`. **\[DOC\]** Linux's `mmc-dev-parts` documentation.
///
/// None of them is a partition of `mmcblk0` in the kernel's sense, and none has a
/// `slaves/` directory. Only the name ties them to the card. The answer is the
/// user area's name, `mmcblk0`, and the area's own name.
pub fn emmc_hardware_parent(name: &str) -> Option<(String, &str)> {
    let rest = name.strip_prefix("mmcblk")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let (number, area) = rest.split_at(digits);
    let numbered = |prefix: &str| {
        area.strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    if area == "rpmb" || numbered("boot") || numbered("gp") {
        Some((format!("mmcblk{number}"), area))
    } else {
        None
    }
}

/// What a walk down a device stack reached.
///
/// There are two lists, because "no disks" and "no disks, and the walk broke" are
/// different facts. Only the first can be read as permission. A caller deciding
/// what a write may touch treats a non-empty [`unresolved`](Reached::unresolved) as
/// a refusal of everything. The topology could not be established, so nothing in
/// it can be shown to be safe.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reached {
    /// The physical disks the stack rests on.
    pub disks: Vec<String>,
    /// Devices the walk could not resolve: a name the kernel does not know, or
    /// a partition whose disk could not be determined.
    pub unresolved: Vec<String>,
}

impl Reached {
    /// Whether the topology was established completely.
    ///
    /// `false` means a caller must refuse rather than trust
    /// [`disks`](Reached::disks), which is necessarily incomplete. A walk that
    /// reached no disk at all is incomplete too. Every block device rests on at
    /// least one disk, so an empty answer is a tree this walk could not follow,
    /// such as a cycle.
    pub fn is_complete(&self) -> bool {
        self.unresolved.is_empty() && !self.disks.is_empty()
    }
}

/// Every **physical disk** a given block device ultimately rests on.
///
/// This is the module's central guard, and Windows's answer does not transfer to
/// Linux. On Windows, `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` names the disks of the
/// system volume in one call. On Linux, `/` is routinely mounted from a
/// device-mapper target built on another device-mapper target, built on a partition
/// of a disk. LVM over LUKS is the ordinary desktop arrangement, and each layer is
/// its own entry in `/sys/block` with its own name.
///
/// **A guard that refused only the device `/` is mounted from would refuse the
/// outermost layer and leave the physical disk writable.** Writing that disk
/// destroys the machine just as surely. The walk is therefore transitive. `slaves/`
/// names what a composed device is built on, and a partition resolves to its disk.
/// The recursion ends at devices with neither.
///
/// Cycles cannot happen in a well-formed device tree, and the walk stops them
/// anyway. It runs against whatever the kernel reports, so a malformed tree must
/// not be able to hang it.
///
/// A device met again below itself is a cycle. The branch it ends cannot be
/// followed, so the device is recorded as unresolved. The walk is then incomplete
/// even where another branch reached a disk. A device met again beside itself is
/// not a cycle. Two partitions of one disk under one LVM volume reach that disk
/// twice, and the second visit adds nothing.
pub fn physical_disks_under<T: Topology + ?Sized>(tree: &T, device: &str) -> Reached {
    /// The devices the walk is inside, from the first down, and the devices whose
    /// branches it has finished.
    #[derive(Default)]
    struct Visited {
        path: Vec<String>,
        done: Vec<String>,
    }

    fn walk<T: Topology + ?Sized>(tree: &T, name: &str, out: &mut Reached, seen: &mut Visited) {
        if seen.path.iter().any(|s| s == name) {
            push_unique(&mut out.unresolved, name);
            return;
        }
        if seen.done.iter().any(|s| s == name) {
            return;
        }
        seen.path.push(name.to_string());
        visit(tree, name, out, seen);
        seen.path.pop();
        seen.done.push(name.to_string());
    }

    fn visit<T: Topology + ?Sized>(tree: &T, name: &str, out: &mut Reached, seen: &mut Visited) {
        // A name the kernel does not know. The walk cannot complete, and saying
        // so is the point: an empty answer must never read as "nothing to
        // refuse".
        if !tree.exists(name) {
            push_unique(&mut out.unresolved, name);
            return;
        }

        // A composed device names what it is built on. Recurse before anything
        // else, because these stack: only the bottom of the stack is a disk.
        let slaves = tree.slaves(name);
        if !slaves.is_empty() {
            for slave in slaves {
                walk(tree, &slave, out, seen);
            }
            return;
        }

        // An eMMC hardware partition is an area of the card its user area names,
        // and the walk goes on from there. To the block layer `mmcblk0boot0` is a
        // disk of its own. Ending the walk at it would leave the boot partition of
        // this machine's own eMMC writable while the user area beside it is
        // refused, and that boot partition holds the bootloader the machine starts
        // from. A card that does not exist leaves the walk unresolved, as any stale
        // name does.
        if let Some(card) = tree.hardware_parent(name) {
            walk(tree, &card, out, seen);
            return;
        }

        // A partition resolves to the device that carries it, and the walk goes
        // on from there. That device can be composed itself: a partitioned RAID
        // array (`md126p2`, as every Intel IMSM array is), or a partitioned
        // bcache device. Ending at it would name the array as the disk and leave
        // its members unrefused. If the parent cannot be determined, that is
        // recorded rather than papered over.
        if tree.is_partition(name) {
            match tree.partition_parent(name) {
                Some(disk) => walk(tree, &disk, out, seen),
                None => push_unique(&mut out.unresolved, name),
            }
            return;
        }

        // Whatever is left is as far down as this goes.
        push_unique(&mut out.disks, name);
    }

    let mut out = Reached::default();
    walk(tree, device, &mut out, &mut Visited::default());
    out
}

/// Append `name` to `list`, unless the list already holds it.
fn push_unique(list: &mut Vec<String>, name: &str) {
    if !list.iter().any(|n| n == name) {
        list.push(name.to_string());
    }
}

/// Whether writing `device` would damage anything the given disks carry.
///
/// It is the refusal rule. It refuses any device that rests on one of the given
/// disks, not only the disks themselves, so it catches every layer of the stack.
/// Writing the LVM volume that holds `/` destroys the root filesystem as surely as
/// writing the NVMe disk it is built on. Writing the partition the LUKS container
/// is built on destroys the container. Each is its own entry in `/sys/block` with
/// its own name, and each resolves to the same disk.
///
/// It also catches devices outside the root's own stack that share its hardware.
/// A swap volume on another partition of the system disk is one, and an EFI system
/// partition is another. The boot partitions of a system eMMC are a third, and the
/// walk reaches them through [`Topology::hardware_parent`]. A raw write to any of
/// them lands on a disk the machine needs.
///
/// **An incomplete walk answers `true`.** A topology that could not be established
/// is one in which nothing can be shown to be safe. The rule's only failure mode is
/// refusing something harmless.
pub fn rests_on_any<T: Topology + ?Sized>(tree: &T, device: &str, disks: &[String]) -> bool {
    let reached = physical_disks_under(tree, device);
    if !reached.is_complete() {
        return true;
    }
    reached.disks.iter().any(|d| disks.iter().any(|s| s == d))
}

/// The block devices a mount rests on, as far as they can be named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountDevices {
    /// Every device the mount rests on.
    All(Vec<String>),
    /// These devices, and others the mount rests on that could not be named. A
    /// btrfs filesystem whose members `/sys/fs/btrfs` does not list names only the
    /// device its mount gives as the source.
    Partly(Vec<String>),
    /// No block device: a virtual filesystem, an overlay, a network share.
    NoDevice,
}

impl MountDevices {
    /// The devices that were named, or `None` for a mount on no block device.
    pub fn named(&self) -> Option<&[String]> {
        match self {
            MountDevices::All(names) | MountDevices::Partly(names) => Some(names),
            MountDevices::NoDevice => None,
        }
    }
}

/// The kernel names of the devices a mount's source names, given `resolve`, which
/// turns a device node into its kernel name.
///
/// A source that is not a device node names nothing. A multi-device filesystem
/// such as bcachefs joins its members with `:`, as in `/dev/sda:/dev/sdb`. A source
/// that does not resolve whole is split there. A member that does not resolve
/// leaves the devices [`Partly`](MountDevices::Partly) named. A source that
/// resolves whole is taken whole, because a name under `/dev/disk/by-path/` can
/// hold a `:` of its own.
pub fn source_devices(source: &str, resolve: impl Fn(&str) -> Option<String>) -> MountDevices {
    if !source.starts_with("/dev/") {
        return MountDevices::NoDevice;
    }
    if let Some(name) = resolve(source) {
        return MountDevices::All(vec![name]);
    }
    if !source.contains(':') {
        return MountDevices::NoDevice;
    }
    let members: Vec<&str> = source.split(':').collect();
    let named: Vec<String> = members
        .iter()
        .filter(|member| member.starts_with("/dev/"))
        .filter_map(|member| resolve(member))
        .collect();
    if named.len() == members.len() {
        MountDevices::All(named)
    } else {
        MountDevices::Partly(named)
    }
}

/// Every physical disk carrying one of `mounts`, given a way to name a mount's
/// devices.
///
/// Only the booted disk is refused with no override. A disk carrying any mount is
/// in use, and a plan that names one says so.
///
/// A mount on no block device is skipped. A virtual filesystem has none, and
/// `O_EXCL` still refuses a device a mount holds. A mount whose devices could not
/// all be named is `None`. So is a walk that cannot be completed from a device that
/// was named. A list with a gap in it would read as permission for what is
/// missing.
pub fn disks_with_mounts<T: Topology + ?Sized>(
    tree: &T,
    mounts: &[&Mount],
    names_of: impl Fn(&Mount) -> MountDevices,
) -> Option<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    for mount in mounts {
        let names = match names_of(mount) {
            MountDevices::All(names) => names,
            MountDevices::Partly(_) => return None,
            MountDevices::NoDevice => continue,
        };
        for name in names {
            let reached = physical_disks_under(tree, &name);
            if !reached.is_complete() {
                return None;
            }
            for disk in reached.disks {
                push_unique(&mut found, &disk);
            }
        }
    }
    found.sort();
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A serial or a model is printed as the device gave it, less what could
    /// drive a terminal, and a blank one is no serial at all.
    #[test]
    fn device_text_is_printable_and_a_blank_one_is_none() {
        assert_eq!(printable("0x1a2b3c4d\n").as_deref(), Some("0x1a2b3c4d"));
        assert_eq!(
            printable("SN\x1b[2J01").as_deref(),
            Some("SN\u{fffd}[2J01"),
            "an escape cannot clear the screen it is printed on"
        );
        assert_eq!(printable("   "), None);
        assert_eq!(printable(""), None);
    }

    /// The refusal names the one fact that changed, before and after.
    #[test]
    fn the_first_changed_fact_is_named_with_both_values() {
        let listed = [
            ("capacity", "31914983424 bytes".to_string()),
            ("serial number", "0x1a2b3c4d".to_string()),
        ];
        let same = listed.clone();
        assert_eq!(changed(&listed, &same), None);

        let swapped = [
            ("capacity", "31914983424 bytes".to_string()),
            ("serial number", "0x5e6f7081".to_string()),
        ];
        assert_eq!(
            changed(&listed, &swapped).as_deref(),
            Some("Its serial number is now 0x5e6f7081, and the listing said 0x1a2b3c4d.")
        );
    }

    /// A topology a test describes: `slaves` maps a device to what it is built
    /// on, `partitions` maps a partition to its disk.
    struct Described {
        slaves: BTreeMap<String, Vec<String>>,
        partitions: BTreeMap<String, String>,
        present: Vec<String>,
    }

    impl Described {
        /// The arrangement measured on the bench: `/` on an LVM volume, built on a
        /// LUKS container, built on a partition of an NVMe disk.
        fn lvm_over_luks() -> Described {
            Described {
                slaves: [
                    ("dm-1".to_string(), vec!["dm-0".to_string()]),
                    ("dm-0".to_string(), vec!["nvme0n1p3".to_string()]),
                ]
                .into_iter()
                .collect(),
                partitions: [
                    ("nvme0n1p3".to_string(), "nvme0n1".to_string()),
                    ("sda1".to_string(), "sda".to_string()),
                ]
                .into_iter()
                .collect(),
                present: ["dm-0", "dm-1", "nvme0n1p3", "nvme0n1", "sda", "sda1"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            }
        }
    }

    impl Topology for Described {
        fn slaves(&self, name: &str) -> Vec<String> {
            self.slaves.get(name).cloned().unwrap_or_default()
        }
        fn is_partition(&self, name: &str) -> bool {
            self.partitions.contains_key(name)
        }
        fn partition_parent(&self, name: &str) -> Option<String> {
            self.partitions.get(name).cloned()
        }
        fn exists(&self, name: &str) -> bool {
            self.present.iter().any(|p| p == name)
        }
    }

    /// A topology with a partition whose disk cannot be determined. That partition
    /// must never be reported as a disk.
    struct BrokenPartition;

    impl Topology for BrokenPartition {
        fn slaves(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        fn is_partition(&self, name: &str) -> bool {
            name == "sda1"
        }
        fn partition_parent(&self, _: &str) -> Option<String> {
            None
        }
        fn exists(&self, _: &str) -> bool {
            true
        }
    }

    /// The device `/` is mounted from is not the disk that must be refused. In this
    /// topology the stack is four layers deep, and only the last is the disk.
    #[test]
    fn the_walk_reaches_the_disk_under_an_lvm_over_luks_root() {
        let tree = Described::lvm_over_luks();
        let reached = physical_disks_under(&tree, "dm-1");
        assert_eq!(
            reached.disks,
            vec!["nvme0n1".to_string()],
            "a guard that stopped at dm-1 would leave nvme0n1 writable"
        );
        assert!(reached.is_complete());
    }

    /// Each layer on its own resolves to the same disk, so the guard does not
    /// depend on being handed the top of the stack.
    #[test]
    fn every_layer_of_the_stack_resolves_to_the_same_disk() {
        let tree = Described::lvm_over_luks();
        for entry in ["dm-1", "dm-0", "nvme0n1p3", "nvme0n1"] {
            assert_eq!(
                physical_disks_under(&tree, entry).disks,
                vec!["nvme0n1".to_string()],
                "{entry}"
            );
        }
    }

    /// A plain partition, with nothing stacked at all.
    #[test]
    fn a_bare_partition_resolves_to_its_disk() {
        let tree = Described::lvm_over_luks();
        assert_eq!(
            physical_disks_under(&tree, "sda1").disks,
            vec!["sda".to_string()]
        );
        assert_eq!(
            physical_disks_under(&tree, "sda").disks,
            vec!["sda".to_string()]
        );
    }

    /// A RAID or a linear target spans more than one disk, and **all** of them
    /// must be refused. Returning only the first would leave the others writable,
    /// the same failure as stopping at the top of the stack.
    #[test]
    fn a_device_spanning_several_disks_names_every_one_of_them() {
        let tree = Described {
            slaves: [(
                "md0".to_string(),
                vec!["sda1".to_string(), "sdb1".to_string()],
            )]
            .into_iter()
            .collect(),
            partitions: [
                ("sda1".to_string(), "sda".to_string()),
                ("sdb1".to_string(), "sdb".to_string()),
            ]
            .into_iter()
            .collect(),
            present: ["md0", "sda1", "sdb1", "sda", "sdb"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
        assert_eq!(
            physical_disks_under(&tree, "md0").disks,
            vec!["sda".to_string(), "sdb".to_string()]
        );
    }

    /// Two paths down to the same disk report it once, not twice.
    #[test]
    fn a_disk_reached_by_two_paths_is_named_once() {
        let tree = Described {
            slaves: [(
                "md0".to_string(),
                vec!["sda1".to_string(), "sda2".to_string()],
            )]
            .into_iter()
            .collect(),
            partitions: [
                ("sda1".to_string(), "sda".to_string()),
                ("sda2".to_string(), "sda".to_string()),
            ]
            .into_iter()
            .collect(),
            present: ["md0", "sda1", "sda2", "sda"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
        assert_eq!(
            physical_disks_under(&tree, "md0").disks,
            vec!["sda".to_string()]
        );
    }

    /// A malformed tree must not hang the guard. This cannot arise from a
    /// healthy kernel, and the walk runs on whatever the kernel reports.
    #[test]
    fn a_cycle_terminates_rather_than_hanging() {
        let tree = Described {
            slaves: [
                ("dm-0".to_string(), vec!["dm-1".to_string()]),
                ("dm-1".to_string(), vec!["dm-0".to_string()]),
            ]
            .into_iter()
            .collect(),
            partitions: BTreeMap::new(),
            present: ["dm-0", "dm-1"].iter().map(|s| s.to_string()).collect(),
        };
        // The answer names no disk -- there is none under a cycle -- and the
        // point is that it returns at all. An answer with no disk is not a
        // complete one, so the rule refuses.
        let reached = physical_disks_under(&tree, "dm-0");
        assert!(reached.disks.is_empty());
        assert!(!reached.is_complete());
        assert!(
            rests_on_any(&tree, "dm-0", &["sda".to_string()]),
            "a walk that reached no disk refuses rather than permits"
        );
    }

    /// A cycle beside a branch that reaches a disk leaves the walk incomplete. The
    /// branch the cycle ends was never followed, so the disk that was reached is
    /// not the whole answer, and the guard refuses.
    #[test]
    fn a_cycle_beside_a_disk_leaves_the_walk_incomplete() {
        let tree = Described {
            slaves: [
                (
                    "dm-0".to_string(),
                    vec!["dm-1".to_string(), "sda".to_string()],
                ),
                ("dm-1".to_string(), vec!["dm-0".to_string()]),
            ]
            .into_iter()
            .collect(),
            partitions: BTreeMap::new(),
            present: ["dm-0", "dm-1", "sda", "sdb"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
        let reached = physical_disks_under(&tree, "dm-0");
        assert_eq!(reached.disks, ["sda"]);
        assert_eq!(reached.unresolved, ["dm-0"]);
        assert!(!reached.is_complete());
        assert!(
            rests_on_any(&tree, "dm-0", &["sdb".to_string()]),
            "a walk a cycle cut short refuses rather than permits"
        );
    }

    /// Two partitions of one disk under one volume reach the disk twice. That is
    /// not a cycle, and the walk is complete.
    #[test]
    fn a_disk_reached_twice_is_not_a_cycle() {
        let tree = Described {
            slaves: [(
                "dm-0".to_string(),
                vec!["sda2".to_string(), "sda3".to_string()],
            )]
            .into_iter()
            .collect(),
            partitions: [
                ("sda2".to_string(), "sda".to_string()),
                ("sda3".to_string(), "sda".to_string()),
            ]
            .into_iter()
            .collect(),
            present: ["dm-0", "sda", "sda2", "sda3"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
        let reached = physical_disks_under(&tree, "dm-0");
        assert_eq!(reached.disks, ["sda"]);
        assert!(reached.is_complete(), "{reached:?}");
    }

    /// A partition of a composed device is walked through to the members. `/` on
    /// `md126p2`, a partition of an array over `sda` and `sdb`, rests on both
    /// disks, and both are refused.
    #[test]
    fn a_partitioned_array_resolves_to_its_members() {
        let tree = Described {
            slaves: [(
                "md126".to_string(),
                vec!["sda".to_string(), "sdb".to_string()],
            )]
            .into_iter()
            .collect(),
            partitions: [("md126p2".to_string(), "md126".to_string())]
                .into_iter()
                .collect(),
            present: ["md126", "md126p2", "sda", "sdb"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
        let reached = physical_disks_under(&tree, "md126p2");
        assert_eq!(reached.disks, vec!["sda".to_string(), "sdb".to_string()]);
        assert!(reached.is_complete());
        assert!(rests_on_any(&tree, "sda", &reached.disks));
        assert!(rests_on_any(&tree, "sdb", &reached.disks));
        assert!(rests_on_any(&tree, "md126", &reached.disks));
    }

    /// A name the kernel does not know resolves to nothing, rather than being
    /// invented as a disk of its own. A caller that read an empty answer as "no
    /// disks to refuse" would be wrong. The agent therefore treats an empty walk as
    /// a refusal, not as permission.
    #[test]
    fn an_unknown_device_is_unresolved_rather_than_simply_absent() {
        let tree = Described::lvm_over_luks();
        let reached = physical_disks_under(&tree, "sdz");
        assert!(reached.disks.is_empty());
        assert_eq!(reached.unresolved, vec!["sdz".to_string()]);
        assert!(
            !reached.is_complete(),
            "the walk did not establish the topology, and a caller must refuse rather than \
             read an empty disk list as nothing to protect"
        );
    }

    /// A partition whose disk cannot be determined must **not** be reported as a
    /// disk of its own. The trait asks `is_partition` and `partition_parent`
    /// separately for this case. A caller would otherwise refuse `sda1` and leave
    /// `sda` writable.
    #[test]
    fn a_partition_with_no_resolvable_disk_is_unresolved_not_a_disk() {
        let reached = physical_disks_under(&BrokenPartition, "sda1");
        assert!(
            reached.disks.is_empty(),
            "sda1 must never be reported as a disk: {:?}",
            reached.disks
        );
        assert_eq!(reached.unresolved, vec!["sda1".to_string()]);
        assert!(!reached.is_complete());
    }

    /// Every layer of the root's stack is refused, not only the disk it is built
    /// on. The layers are the LVM volume, the LUKS container, the partition and the
    /// disk.
    #[test]
    fn every_layer_resting_on_a_system_disk_is_refused() {
        let tree = Described::lvm_over_luks();
        let system = vec!["nvme0n1".to_string()];
        for layer in ["dm-1", "dm-0", "nvme0n1p3", "nvme0n1"] {
            assert!(
                rests_on_any(&tree, layer, &system),
                "{layer} rests on the system disk and must be refused"
            );
        }
    }

    /// A board booted from its eMMC: `/` on the second partition of `mmcblk0`, and
    /// the card's boot partitions beside it, with an SD card at `mmcblk1`.
    fn emmc_booted() -> Described {
        Described {
            slaves: BTreeMap::new(),
            partitions: [
                ("mmcblk0p2".to_string(), "mmcblk0".to_string()),
                ("mmcblk1p1".to_string(), "mmcblk1".to_string()),
            ]
            .into_iter()
            .collect(),
            present: [
                "mmcblk0",
                "mmcblk0p2",
                "mmcblk0boot0",
                "mmcblk0boot1",
                "mmcblk0rpmb",
                "mmcblk1",
                "mmcblk1p1",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }

    /// The kernel's names for an eMMC's hardware partitions resolve to the card,
    /// and every other name is left alone. `mmcblk0p1` is a partition of the user
    /// area, which the partition rule handles. `mmcblk0boot` with no number is no
    /// device the kernel makes.
    #[test]
    fn an_emmc_hardware_partition_is_named_for_its_card() {
        assert_eq!(
            emmc_hardware_parent("mmcblk0boot0"),
            Some(("mmcblk0".to_string(), "boot0"))
        );
        assert_eq!(
            emmc_hardware_parent("mmcblk12boot1"),
            Some(("mmcblk12".to_string(), "boot1"))
        );
        assert_eq!(
            emmc_hardware_parent("mmcblk0gp3"),
            Some(("mmcblk0".to_string(), "gp3"))
        );
        assert_eq!(
            emmc_hardware_parent("mmcblk2rpmb"),
            Some(("mmcblk2".to_string(), "rpmb"))
        );
        for other in [
            "mmcblk0",
            "mmcblk0p1",
            "mmcblk0boot",
            "mmcblkboot0",
            "mmcblk0gp",
            "sda",
            "nvme0n1",
        ] {
            assert_eq!(emmc_hardware_parent(other), None, "{other}");
        }
    }

    /// The boot partitions of the eMMC a machine runs from are refused with it.
    /// They are separate disks to the block layer, and the first holds the
    /// bootloader the machine starts from. The SD card beside it is not refused.
    #[test]
    fn the_boot_partitions_of_a_system_emmc_are_refused_with_it() {
        let tree = emmc_booted();
        let system = vec!["mmcblk0".to_string()];
        for area in ["mmcblk0boot0", "mmcblk0boot1", "mmcblk0rpmb"] {
            assert_eq!(
                physical_disks_under(&tree, area).disks,
                vec!["mmcblk0".to_string()],
                "{area}"
            );
            assert!(
                rests_on_any(&tree, area, &system),
                "{area} is on the system eMMC and must be refused"
            );
        }
        assert!(!rests_on_any(&tree, "mmcblk1", &system));
        assert!(!rests_on_any(&tree, "mmcblk1p1", &system));
    }

    /// A hardware partition whose card is not there leaves the walk unresolved,
    /// which refuses it. It is never reported as a disk of its own.
    #[test]
    fn a_hardware_partition_with_no_card_is_unresolved() {
        let tree = Described {
            slaves: BTreeMap::new(),
            partitions: BTreeMap::new(),
            present: vec!["mmcblk3boot0".to_string()],
        };
        let reached = physical_disks_under(&tree, "mmcblk3boot0");
        assert!(reached.disks.is_empty(), "{:?}", reached.disks);
        assert_eq!(reached.unresolved, vec!["mmcblk3".to_string()]);
        assert!(rests_on_any(&tree, "mmcblk3boot0", &[]));
    }

    /// A device on unrelated hardware is not refused. A rule that refused it would
    /// leave the backend nothing to write.
    #[test]
    fn a_device_on_other_hardware_is_not_refused() {
        let tree = Described::lvm_over_luks();
        let system = vec!["nvme0n1".to_string()];
        assert!(!rests_on_any(&tree, "sda", &system));
        assert!(!rests_on_any(&tree, "sda1", &system));
    }

    /// The rule's one permitted error is refusing something harmless, so a
    /// topology that cannot be established is refused.
    #[test]
    fn a_topology_that_cannot_be_established_is_refused() {
        let system = vec!["nvme0n1".to_string()];
        assert!(
            rests_on_any(&BrokenPartition, "sda1", &system),
            "an unresolvable device must be refused, never permitted"
        );
        let tree = Described::lvm_over_luks();
        assert!(
            rests_on_any(&tree, "sdz", &system),
            "a device the kernel does not know must be refused"
        );
    }

    #[test]
    fn mountinfo_is_read_by_device_number_and_finds_the_root() {
        let text = "\
25 30 0:22 / /proc rw,nosuid shared:5 - proc proc rw
26 30 0:23 / /sys rw,nosuid shared:6 - sysfs sysfs rw
30 1 253:1 / / rw,relatime shared:1 - ext4 /dev/mapper/data-root rw
40 30 259:1 / /boot/efi rw shared:9 - vfat /dev/nvme0n1p1 rw";
        let mounts = parse_mountinfo(text);
        let root = root_mount(&mounts).expect("a root line");
        assert_eq!(root.number, "253:1");
        assert_eq!(root.fs_type, "ext4");
        assert!(!root.is_anonymous());
        assert!(
            mounts
                .iter()
                .any(|m| m.number == "259:1" && m.point == "/boot/efi")
        );
        assert!(
            mounts
                .iter()
                .any(|m| m.point == "/proc" && m.is_anonymous())
        );
    }

    /// The device number in a mountinfo line identifies the device, and the source
    /// path does not. `/dev/mapper/data-root` is a symlink.
    #[test]
    fn the_root_is_found_by_number_not_by_its_source_path() {
        let mounts = parse_mountinfo("30 1 253:1 / / rw - ext4 /dev/mapper/some-alias rw");
        assert_eq!(
            root_mount(&mounts).map(|m| m.number.as_str()),
            Some("253:1")
        );
    }

    #[test]
    fn a_mountinfo_without_a_root_line_answers_none() {
        let mounts = parse_mountinfo("25 30 0:22 / /proc rw - proc proc rw");
        assert_eq!(root_mount(&mounts), None);
    }

    /// A btrfs root has an anonymous device number, and its source names the
    /// device. Optional fields before the `-` do not shift what follows it.
    #[test]
    fn a_btrfs_root_is_read_with_its_source() {
        let text = "\
62 1 0:31 /root / rw,relatime shared:1 master:2 - btrfs /dev/nvme0n1p3 rw,ssd,subvol=/root";
        let mounts = parse_mountinfo(text);
        let root = root_mount(&mounts).expect("a root line");
        assert!(root.is_anonymous());
        assert_eq!(root.fs_type, "btrfs");
        assert_eq!(root.source, "/dev/nvme0n1p3");
    }

    /// Every mount of a device is kept, and the kernel's escapes in a mount
    /// point are undone.
    #[test]
    fn every_mount_is_kept_and_its_escapes_undone() {
        let text = "\
40 30 8:17 / /media/you/MY\\040CARD rw - vfat /dev/sdb1 rw
41 30 8:17 / /srv/card rw - vfat /dev/sdb1 rw";
        let mounts = parse_mountinfo(text);
        let points: Vec<&str> = mounts.iter().map(|m| m.point.as_str()).collect();
        assert_eq!(points, ["/media/you/MY CARD", "/srv/card"]);
        assert_eq!(unescape_octal("a\\134b\\011c"), "a\\b\tc");
        assert_eq!(unescape_octal("no\\9escape\\04"), "no\\9escape\\04");
    }

    /// A multi-device btrfs filesystem is held by every device in it, whichever
    /// one its mount names.
    #[test]
    fn a_btrfs_filesystem_names_all_its_devices() {
        let listing = vec![
            ("1111".to_string(), vec!["sda2".to_string()]),
            (
                "2222".to_string(),
                vec!["nvme0n1p3".to_string(), "sdb1".to_string()],
            ),
        ];
        assert_eq!(
            btrfs_members(&listing, "sdb1"),
            Some(vec!["nvme0n1p3".to_string(), "sdb1".to_string()])
        );
        assert_eq!(btrfs_members(&listing, "sdc1"), None);
    }

    /// A mount whose walk cannot be completed refuses the whole list, rather
    /// than handing back the disks it did reach.
    #[test]
    fn a_mount_that_cannot_be_walked_refuses_the_list() {
        let tree = Described::lvm_over_luks();
        let mounts = parse_mountinfo("40 30 8:99 / /boot rw - ext4 /dev/sdz1 rw");
        let refs: Vec<&Mount> = mounts.iter().collect();
        assert_eq!(
            disks_with_mounts(&tree, &refs, |_| MountDevices::All(vec!["sdz".to_string()])),
            None
        );
        assert_eq!(
            disks_with_mounts(&tree, &refs, |_| MountDevices::NoDevice),
            Some(Vec::new()),
            "a mount with no device to name is skipped"
        );
    }

    /// A source is a device node, or several joined by `:` as a multi-device
    /// filesystem writes them. One member that does not resolve leaves the devices
    /// partly named, and a node that resolves whole is taken whole.
    #[test]
    fn a_mount_source_names_each_device_it_joins() {
        let resolve = |node: &str| match node {
            "/dev/sda" => Some("sda".to_string()),
            "/dev/sdb" => Some("sdb".to_string()),
            "/dev/disk/by-path/pci-0000:00:1f.2-ata-1" => Some("sdc".to_string()),
            _ => None,
        };
        assert_eq!(
            source_devices("/dev/sda", resolve),
            MountDevices::All(vec!["sda".to_string()])
        );
        assert_eq!(
            source_devices("/dev/sda:/dev/sdb", resolve),
            MountDevices::All(vec!["sda".to_string(), "sdb".to_string()])
        );
        assert_eq!(
            source_devices("/dev/sda:/dev/gone", resolve),
            MountDevices::Partly(vec!["sda".to_string()])
        );
        assert_eq!(
            source_devices("/dev/disk/by-path/pci-0000:00:1f.2-ata-1", resolve),
            MountDevices::All(vec!["sdc".to_string()])
        );
        assert_eq!(source_devices("/dev/gone", resolve), MountDevices::NoDevice);
        assert_eq!(source_devices("tank/root", resolve), MountDevices::NoDevice);
    }

    /// A mount whose devices could not all be named refuses the whole list, even
    /// where the one that was named walks to a disk. A multi-device btrfs whose
    /// other members are unknown is one.
    #[test]
    fn a_mount_whose_devices_are_partly_named_refuses_the_list() {
        let tree = Described::lvm_over_luks();
        let mounts = parse_mountinfo("40 30 0:45 / /home rw - btrfs /dev/sda1 rw");
        let refs: Vec<&Mount> = mounts.iter().collect();
        assert_eq!(
            disks_with_mounts(&tree, &refs, |_| MountDevices::All(vec![
                "sda1".to_string()
            ])),
            Some(vec!["sda".to_string()])
        );
        assert_eq!(
            disks_with_mounts(&tree, &refs, |_| MountDevices::Partly(vec![
                "sda1".to_string()
            ])),
            None
        );
    }

    #[test]
    fn swap_devices_are_read_past_the_header() {
        let text = "\
Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority
/dev/dm-2                               partition\t4193784\t\t104044\t\t-1
/dev/zram0                              partition\t16777212\t16685544\t1000
/swapfile                               file\t\t1048572\t\t0\t\t-2";
        assert_eq!(
            parse_swaps(text),
            vec!["dm-2".to_string(), "zram0".to_string()]
        );
    }

    #[test]
    fn a_desktops_automount_of_somebodys_media_is_not_the_running_system() {
        assert!(!is_system_mount("/media/you/df673c1c-5b24"));
        assert!(!is_system_mount("/run/media/you/sdcard"));
        assert!(!is_system_mount("/mnt/scratch"));
        assert!(!is_system_mount("/media"));
    }

    #[test]
    fn the_systems_own_mounts_are_the_systems() {
        assert!(is_system_mount("/"));
        assert!(is_system_mount("/boot"));
        assert!(is_system_mount("/boot/efi"));
        assert!(is_system_mount("/recovery"));
        assert!(is_system_mount("/var/lib/whatever"));
    }

    #[test]
    fn a_directory_that_merely_starts_like_a_media_root_is_still_the_systems() {
        // `/mnt` is media; `/mnternal` is a directory whose name begins with the
        // same five letters, and a prefix test without the separator would hand
        // the disk under it the wrong refusal.
        assert!(is_system_mount("/mnternal"));
        assert!(is_system_mount("/mediafiles"));
    }

    /// A swap *file* is not a block device and is not named here. It lives on a
    /// filesystem, which is held by its own mount.
    #[test]
    fn a_swap_file_is_not_reported_as_a_device() {
        let text = "Filename\tType\n/swapfile\tfile\t1\t0\t-2";
        assert!(parse_swaps(text).is_empty());
    }

    #[test]
    fn the_bus_is_read_from_the_devices_place_in_the_tree() {
        for (path, expected) in [
            (
                "/sys/devices/pci0000:00/0000:00:1d.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdb",
                Bus::Usb,
            ),
            (
                "/sys/devices/pci0000:00/0000:00:01.1/nvme/nvme0/nvme0n1",
                Bus::Nvme,
            ),
            (
                "/sys/devices/pci0000:00/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0/block/sda",
                Bus::Ata,
            ),
            (
                "/sys/devices/pci0000:00/0000:00:04.0/virtio1/block/vda",
                Bus::Virtio,
            ),
            ("/sys/devices/virtual/block/dm-0", Bus::Virtual),
            (
                "/sys/devices/platform/soc/mmc_host/mmc0/mmc0:0001/block/mmcblk0",
                Bus::Mmc,
            ),
            (
                "/sys/devices/pci0000:00/0000:00:03.0/0000:05:00.0/host2/port-2:0/end_device-2:0/\
                 target2:0:0/2:0:0:0/block/sdc",
                Bus::Scsi,
            ),
            (
                "/sys/devices/platform/host7/session1/target7:0:0/7:0:0:1/block/sdd",
                Bus::Scsi,
            ),
            (
                "/sys/devices/something/entirely/new/block/xda",
                Bus::Unknown,
            ),
            (
                "/sys/devices/platform/hostess/targeted/block/xdb",
                Bus::Unknown,
            ),
        ] {
            assert_eq!(bus_from_path(path), expected, "{path}");
        }
    }

    /// An SD/MMC card's own type names it an eMMC or an SD card, and anything
    /// else stays on the host controller's name.
    #[test]
    fn an_mmc_card_is_named_by_its_type() {
        assert_eq!(mmc_bus(Some("MMC\n")), Bus::Emmc);
        assert_eq!(mmc_bus(Some("SD\n")), Bus::Sd);
        assert_eq!(mmc_bus(Some("SDIO\n")), Bus::Mmc);
        assert_eq!(mmc_bus(None), Bus::Mmc);
        assert_eq!(Bus::Emmc.name(), "emmc");
        assert_eq!(Bus::Sd.name(), "sd");
    }

    /// A USB disk's path runs through both `/usb` and a SCSI host, because the
    /// bridge presents a SCSI device. What a report needs is that the disk is on a
    /// cable, so it reads as USB.
    #[test]
    fn a_usb_disk_reads_as_usb_rather_than_scsi() {
        let path = "/sys/devices/pci0000:00/usb2/2-1/host6/target6:0:0/6:0:0:0/block/sdb";
        assert!(
            has_scsi_target(path),
            "the path does run through a SCSI host"
        );
        assert_eq!(bus_from_path(path), Bus::Usb);
    }
}
