//! Device discovery: enumerate USB devices and classify their boot mode.
//!
//! Everything here reads the descriptors the operating system cached as the device
//! enumerated. Listing and classifying a board therefore needs no permission to
//! open it. A missing udev rule is reported later, by the first verb that opens
//! the device.
//!
//! [`classify`] is the one rule both builds run. It reads a device's vendor ID,
//! product ID, `bcdUSB` and interface classes. From those it names the backend
//! that owns the device, and the mode the device is in.
//!
//! [`list`] is native-only. A browser cannot scan the bus, so the seam itself
//! differs, not only its implementation. A page receives a device from a chooser
//! that only a user gesture can open. It can also ask for the devices this origin
//! has already been granted (`transport::list_permitted`). That list holds the
//! devices a person has granted, not the devices that are plugged in.
//!
//! A page has only those two routes to a device. Either way, the device arrives as
//! a `web_sys::UsbDevice`, and `describe_webusb` builds a [`DeviceInfo`] for it with
//! the same [`classify`] rule.

use crate::{Error, Result};
#[cfg(not(target_arch = "wasm32"))]
use nusb::MaybeFuture;

/// Rockchip's USB vendor ID.
///
/// Discovery recognizes a Rockchip board by vendor ID, and never by product ID.
/// The product ID identifies the SoC family, not the mode. A table of product IDs
/// would need an entry for every new part. The vendor ID and the [`Mode`]
/// convention need none.
pub const ROCKCHIP_VID: u16 = 0x2207;

/// Ingenic's USB vendor ID, used from the JZ4770 onward, covering every X-series
/// and T-series camera SoC pyrographer targets.
///
/// Ingenic encodes the mode in the product ID, where Rockchip encodes it in
/// `bcdUSB`. [`classify_ingenic`] reads it.
pub const INGENIC_VID: u16 = 0xa108;

/// Ingenic's legacy USB vendor ID (JZ4740/4750/4760).
///
/// None of pyrographer's designed-for parts use it. Discovery still recognizes it,
/// so a legacy board is listed and named rather than silently absent. The same
/// [`classify_ingenic`] rule classifies it.
pub const INGENIC_VID_LEGACY: u16 = 0x601a;

/// The product ID Ingenic's post-bootstrap DFU gadget enumerates at:
/// `a108:4d44`, "USB download gadget". **\[COMMUNITY\]** thingino-dfu.
///
/// It is the second of two signs [`classify_ingenic`] reads. The first is the DFU
/// interface itself, because a gadget can be built with another product ID. The
/// boot ROM's own `c309` is one. thingino-dfu matches either sign for that reason,
/// though no such gadget has been reported. No boot ROM PID is `0x4d44`.
pub const INGENIC_DFU_PID: u16 = 0x4d44;

/// The interface a DFU device presents in DFU mode: application-specific class
/// `0xfe`, DFU subclass `0x01`. **\[DOC\]** the USB DFU 1.1 specification.
///
/// The protocol byte is `0x01` in run-time mode and `0x02` in DFU mode, and
/// [`classify_ingenic`] reads neither, as thingino-dfu does not.
pub const DFU_INTERFACE_CLASS: u8 = 0xfe;

/// The DFU interface subclass. [`DFU_INTERFACE_CLASS`] describes the pair.
pub const DFU_INTERFACE_SUBCLASS: u8 = 0x01;

/// The USB Mass Storage interface class.
///
/// It is public because classifying a device requires knowing whether the device
/// declares this class. On the web, the interface list comes from WebUSB, not from
/// this module.
pub const CLASS_MASS_STORAGE: u8 = 0x08;

/// An interface's class, subclass and protocol: the triple a USB interface names
/// its function with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InterfaceClass {
    /// The `bInterfaceClass` field.
    pub class: u8,
    /// The `bInterfaceSubClass` field.
    pub subclass: u8,
    /// The `bInterfaceProtocol` field.
    pub protocol: u8,
}

impl InterfaceClass {
    /// The triple with these three fields.
    pub const fn new(class: u8, subclass: u8, protocol: u8) -> Self {
        Self {
            class,
            subclass,
            protocol,
        }
    }
}

/// The interface an Android device's ADB daemon presents: vendor-specific class
/// `0xff`, subclass `0x42`, protocol `0x01`. **\[DOC\]** AOSP `adb.h`.
///
/// A running phone presents it beside MTP, a recovery with ADB enabled presents
/// it, and recovery's sideload daemon presents it. Which of those answered is in
/// the daemon's connect banner, not in the descriptors.
pub const ADB_INTERFACE: InterfaceClass = InterfaceClass::new(0xff, 0x42, 0x01);

/// The interface a fastboot implementation presents: vendor-specific class `0xff`,
/// subclass `0x42`, protocol `0x03`. **\[COMMUNITY\]** LineageOS's fastboot.js
/// filters its chooser on it.
///
/// A bootloader and fastbootd, the fastboot that runs in Android's userspace,
/// present the same interface. `getvar:is-userspace` tells them apart.
pub const FASTBOOT_INTERFACE: InterfaceClass = InterfaceClass::new(0xff, 0x42, 0x03);

/// Which backend owns a detected device.
///
/// [`DeviceInfo`] carries it because the verbs need to know which bootstrap and
/// which [`FlashAgent`](crate::agent) a device needs before they open it.
/// [`classify`] sets it, from the same descriptors the [`Mode`] is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    /// Rockchip (maskrom / rockusb loader over USB bulk).
    Rockchip,
    /// Ingenic (XBurst USB boot ROM, then DFU after bootstrap).
    Ingenic,
    /// An Android device's fastboot or ADB, on any vendor ID. The phone's maker
    /// names the vendor ID, and the interface names the protocol. This backend is
    /// therefore recognized by [`ADB_INTERFACE`] or [`FASTBOOT_INTERFACE`], not by
    /// a vendor ID.
    Android,
}

/// The interface a rockusb device presents: vendor-specific, with mass storage's
/// SCSI subclass and a protocol of its own.
///
/// U-Boot's rockusb gadget declares it **\[DOC\]**. The RK3576's BootROM and rkbin's
/// SPL loader present it, verified on hardware, and so does an RK3588's BootROM
/// **\[COMMUNITY\]**. It is the interface both transports claim on a Rockchip
/// device, because it is the one a command block is for.
pub const ROCKUSB_INTERFACE: InterfaceClass = InterfaceClass::new(CLASS_VENDOR, 0x06, 0x05);

/// The vendor-specific interface class, which every boot protocol here uses.
const CLASS_VENDOR: u8 = 0xff;

/// Whether an interface is one this vendor's boot protocol can be served on, for an
/// open to claim.
///
/// A Rockchip device has to present [`ROCKUSB_INTERFACE`]. What an Ingenic boot ROM
/// declares beyond the vendor-specific class is **\[UNVERIFIED\]**, so that class is
/// all that is asked of one.
pub(crate) fn serves_boot_protocol(vendor_id: u16, interface: InterfaceClass) -> bool {
    match Vendor::from_vid(vendor_id) {
        Some(Vendor::Rockchip) => interface == ROCKUSB_INTERFACE,
        _ => interface.class == CLASS_VENDOR,
    }
}

/// Whether the interfaces are those of a running operating system's USB gadget, and
/// none is vendor-specific.
///
/// A Rockchip or Ingenic board running Linux keeps its maker's vendor ID when it
/// presents a network port, a serial port, a camera or a keyboard. Its parity bit and
/// its serial string then say nothing about a boot mode. A command block sent to it
/// would land in that function's data.
///
/// A list that could not be read is not evidence of one. Windows reports no
/// interfaces for some devices, and a browser can report none before an open.
fn is_gadget_of_a_running_system(interfaces: &[InterfaceClass]) -> bool {
    /// Audio, communications, human interface, still image, communications data,
    /// video and wireless controller, from the USB-IF's class list. **\[DOC\]**
    const FUNCTIONS: [u8; 7] = [0x01, 0x02, 0x03, 0x06, 0x0a, 0x0e, 0xe0];
    interfaces
        .iter()
        .any(|interface| FUNCTIONS.contains(&interface.class))
        && !interfaces
            .iter()
            .any(|interface| interface.class == CLASS_VENDOR)
}

impl Vendor {
    /// The vendor's name, for a message a person has to read.
    pub fn name(self) -> &'static str {
        match self {
            Vendor::Rockchip => "Rockchip",
            Vendor::Ingenic => "Ingenic",
            Vendor::Android => "Android",
        }
    }

    /// Which backend owns a vendor ID, or `None` for one no backend claims by
    /// vendor ID.
    ///
    /// [`Vendor::Android`] is never the answer, because an Android device is
    /// recognized by its interface. [`classify`] asks the interfaces first, and
    /// this function only for a device that presents neither Android interface.
    ///
    /// `None` is a device on no claimed vendor ID. [`classify`] reports it as no
    /// device of pyrographer's, rather than defaulting to a vendor. A default of
    /// Rockchip would send rockusb commands to a device that does not implement
    /// them.
    pub fn from_vid(vendor_id: u16) -> Option<Self> {
        match vendor_id {
            ROCKCHIP_VID => Some(Vendor::Rockchip),
            INGENIC_VID | INGENIC_VID_LEGACY => Some(Vendor::Ingenic),
            _ => None,
        }
    }
}

/// Every vendor ID pyrographer's USB backends answer for by vendor ID.
///
/// It is half the web chooser's filter list, and [`USB_INTERFACE_FILTERS`] is the
/// other half. A page cannot scan a bus, so the browser opens one chooser carrying
/// every filter. This constant holds the vendor half in one place, so the chooser
/// and [`Vendor::from_vid`] agree about which devices are pyrographer's.
pub const USB_VENDOR_IDS: [u16; 3] = [ROCKCHIP_VID, INGENIC_VID, INGENIC_VID_LEGACY];

/// Every interface pyrographer's USB backends answer for by interface.
///
/// It is the other half of the web chooser's filter list. An Android device is on
/// its maker's vendor ID, so the chooser finds it by the interface it presents.
pub const USB_INTERFACE_FILTERS: [InterfaceClass; 2] = [FASTBOOT_INTERFACE, ADB_INTERFACE];

/// The boot or recovery mode a detected device is in.
///
/// Each backend has its own variants. `Maskrom` and `Loader` are Rockchip states,
/// `BootRom` and `Dfu` are Ingenic ones, and `Fastboot` and `Adb` are Android's.
/// The descriptors give no basis for naming one backend's states with another's
/// names. [`MassStorage`](Mode::MassStorage) is the one mode any vendor's device
/// can enter, and it means the same thing for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Rockchip maskrom: the BootROM is running. DRAM is uninitialized and
    /// flash is unreachable until a loader is uploaded into SRAM.
    Maskrom,
    /// Rockchip loader: a loader is running and flash is reachable.
    Loader,
    /// Ingenic USB boot ROM: the on-chip ROM is running the `VR_*` vendor
    /// protocol. It has no flash primitive. A DRAM-init stage and a DFU-capable
    /// U-Boot must be uploaded before flash is reachable.
    BootRom,
    /// Ingenic DFU gadget: a DFU-capable U-Boot is running and flash is
    /// reachable as named DFU alt-settings.
    Dfu,
    /// The device is presenting a USB Mass Storage interface rather than a boot
    /// protocol. Its flash is reachable through the operating system's own block
    /// layer. On Linux, the [`block`](crate::block) backend opens it as a disk.
    MassStorage,
    /// Android fastboot: a bootloader or fastbootd is serving
    /// [`FASTBOOT_INTERFACE`]. It writes named partitions and reads none back.
    Fastboot,
    /// Android ADB: a running phone, a recovery, or recovery's sideload daemon is
    /// serving [`ADB_INTERFACE`]. The daemon's banner says which.
    Adb,
}

impl Mode {
    /// The mode's name, for a message a person has to read.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Maskrom => "maskrom",
            Mode::Loader => "loader",
            Mode::BootRom => "boot ROM",
            Mode::Dfu => "DFU",
            Mode::MassStorage => "mass storage",
            Mode::Fastboot => "fastboot",
            Mode::Adb => "ADB",
        }
    }

    /// The interface a device in this mode is driven through, for a mode that is
    /// recognized by its interface, and `None` for every other mode.
    pub fn interface(self) -> Option<InterfaceClass> {
        match self {
            Mode::Fastboot => Some(FASTBOOT_INTERFACE),
            Mode::Adb => Some(ADB_INTERFACE),
            Mode::Maskrom | Mode::Loader | Mode::BootRom | Mode::Dfu | Mode::MassStorage => None,
        }
    }
}

/// A USB device detected in a boot or recovery state.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    /// Which backend owns this device, as [`classify`] read it from the device's
    /// descriptors.
    pub vendor: Vendor,
    /// USB vendor ID.
    pub vendor_id: u16,
    /// USB product ID. It identifies the SoC family, and [`ROCKCHIP_VID`] explains
    /// why discovery does not match on it.
    pub product_id: u16,
    /// The `bcdUSB` field, whose low bit carries the mode. See [`Mode`].
    pub bcd_usb: u16,
    /// The mode the device is in.
    pub mode: Mode,
    /// The bus the device is on. Together with
    /// [`device_address`](Self::device_address), it says where to open the device.
    /// An address is reused once a device leaves the bus, so the open compares
    /// the device it finds there with this description first
    /// ([`changed_from`](Self::changed_from)).
    ///
    /// **Empty in a browser**, which has no bus to name. There, the `device` field
    /// identifies a board. It is web only, so a native rustdoc does not show it.
    pub bus_id: String,
    /// The device's address on its bus.
    ///
    /// **Zero in a browser**, for the same reason [`bus_id`](Self::bus_id) is
    /// empty.
    pub device_address: u8,
    /// The chain of hub ports the device hangs from, from the root hub down:
    /// `[1, 4]` is port 4 of a hub on root port 1.
    ///
    /// It names the physical socket, and survives the device re-enumerating at a
    /// new address. A bootstrap uses it to find the board it started on the far
    /// side of a re-enumeration. **Empty in a browser**, and on a platform whose
    /// USB stack reports no port chain.
    pub port_chain: Vec<u8>,
    /// The device's serial-number string, where it presents one and the
    /// operating system or browser reports it, with each control character
    /// replaced through [`printable`](crate::codec::printable).
    ///
    /// It tells two devices apart, and on some boards it tells little. Every
    /// Rockchip loader presents the same text, and a BootROM presents none. A
    /// phone's is its own serial number.
    pub serial: Option<String>,
    /// The device object the browser handed over. **Web only.**
    ///
    /// Natively, a board is a place: [`bus_id`](Self::bus_id) and
    /// [`device_address`](Self::device_address). Two listings that name the same
    /// place name the same board. A browser gives no place. It returns an object,
    /// and that object is the permission to talk to the board. Two listings that
    /// hold the same object name the same board. The identity therefore travels
    /// with the description, and a caller compares whole devices, not coordinates.
    ///
    /// The description carries it because a listing must be openable.
    /// `transport::list_permitted` returns devices, and a row a person clicks must
    /// reach the device it names.
    #[cfg(target_arch = "wasm32")]
    pub device: web_sys::UsbDevice,
}

impl DeviceInfo {
    /// Whether opening this device settles its mode with a probe before trusting it.
    ///
    /// True for a Rockchip device behind an even `bcdUSB` flag, whichever mode its
    /// serial string made of it. The BootROM presents the vendor interface and bulk
    /// pair a loader does, with nothing serving the endpoints, so claiming the
    /// interface succeeds on both. One `TEST_UNIT_READY` tells them apart: a loader
    /// answers, and a BootROM's endpoints fault. [`classify_rockchip`] reads the
    /// even flag together with the serial string, and that reading rests on two
    /// boards. The probe is what the board itself says.
    pub fn probe_settles_mode(&self) -> bool {
        self.vendor == Vendor::Rockchip
            && matches!(self.mode, Mode::Maskrom | Mode::Loader)
            && self.bcd_usb & 1 == 0
    }

    /// What differs between this description and `now`, a fresh one of the
    /// device at the same place, in the words a refusal uses. `None` when they
    /// describe one device.
    ///
    /// A bus address is reused once a device leaves the bus. A description left
    /// on a screen or held by a plan can then name another device's place. The
    /// comparison covers what a listing reads without opening the device. That is
    /// the vendor and product IDs, `bcdUSB`, the mode's Android interface, the hub
    /// ports and the serial string. The last two are compared where both
    /// descriptions carry one, because a platform can report neither. Two identical boards that present no serial string, swapped
    /// on one hub port, compare as one device.
    pub fn changed_from(&self, now: &DeviceInfo) -> Option<String> {
        let id = |info: &DeviceInfo| format!("{:04x}:{:04x}", info.vendor_id, info.product_id);
        if (self.vendor_id, self.product_id) != (now.vendor_id, now.product_id) {
            return Some(format!(
                "It was listed as USB device {}, and the device there now is {}",
                id(self),
                id(now)
            ));
        }
        if self.bcd_usb != now.bcd_usb {
            return Some(format!(
                "It was listed with bcdUSB {:#06x}, and the device there now reports {:#06x}",
                self.bcd_usb, now.bcd_usb
            ));
        }
        if self.mode.interface() != now.mode.interface() {
            return Some(format!(
                "It was listed in {} mode, and the device there now is in {} mode",
                self.mode.name(),
                now.mode.name()
            ));
        }
        if !self.port_chain.is_empty()
            && !now.port_chain.is_empty()
            && self.port_chain != now.port_chain
        {
            return Some(format!(
                "It was listed on hub ports {:?}, and the device there now is on {:?}",
                self.port_chain, now.port_chain
            ));
        }
        if let (Some(was), Some(is)) = (&self.serial, &now.serial)
            && was != is
        {
            return Some(format!(
                "It was listed with serial number {was}, and the device there now has {is}"
            ));
        }
        None
    }
}

/// Name the backend that owns a device, and the mode it is in, from its
/// descriptors. `None` is a device no backend of pyrographer's claims.
///
/// It is the rule both builds share. The native [`list`] runs it over every device
/// on the bus. The web build runs it over the one device a chooser returned.
/// `serial` is the device's serial-number string, if it presents one. Only the
/// Rockchip rule reads it, as [`classify_rockchip`] describes.
///
/// The interfaces are asked first. A device presenting [`FASTBOOT_INTERFACE`] or
/// [`ADB_INTERFACE`] is Android, whatever its vendor ID says. Only a device with
/// neither interface is classified by vendor ID.
///
/// A Rockchip device booted into Android answers ADB on [`ROCKCHIP_VID`], and a
/// U-Boot fastboot gadget can be built with any vendor's ID. Read by its vendor ID,
/// either one would be a maskrom or a loader by the parity of its `bcdUSB`. A
/// rockusb command would then go to an ADB daemon.
///
/// A board running Linux as a network or serial gadget keeps its maker's vendor ID
/// too. It is in no boot mode, so no backend claims it.
pub fn classify(
    vendor_id: u16,
    product_id: u16,
    bcd_usb: u16,
    serial: Option<&str>,
    interfaces: &[InterfaceClass],
) -> Option<(Vendor, Mode)> {
    if let Some(mode) = classify_android(interfaces) {
        return Some((Vendor::Android, mode));
    }
    let vendor = Vendor::from_vid(vendor_id)?;
    if is_gadget_of_a_running_system(interfaces) {
        return None;
    }
    let mass_storage = interfaces
        .iter()
        .any(|interface| interface.class == CLASS_MASS_STORAGE);
    match vendor {
        Vendor::Rockchip => Some((
            Vendor::Rockchip,
            classify_rockchip(bcd_usb, mass_storage, serial),
        )),
        Vendor::Ingenic => Some((
            Vendor::Ingenic,
            classify_ingenic(product_id, mass_storage, interfaces),
        )),
        Vendor::Android => None,
    }
}

/// Classify a device by the Android interfaces it presents, or `None` for a device
/// that presents neither.
///
/// Fastboot is checked first. A device presenting both is a fastboot
/// implementation with ADB beside it, and fastboot is the protocol its bootloader
/// is waiting in.
pub fn classify_android(interfaces: &[InterfaceClass]) -> Option<Mode> {
    if interfaces.contains(&FASTBOOT_INTERFACE) {
        Some(Mode::Fastboot)
    } else if interfaces.contains(&ADB_INTERFACE) {
        Some(Mode::Adb)
    } else {
        None
    }
}

/// List every connected device a backend of pyrographer's claims, in its boot or
/// recovery state.
///
/// It reads the bus once and runs [`classify`] over each device. A device no
/// backend claims is left out.
///
/// Native only. It blocks while the operating system lists its devices. A browser
/// has no such list and cannot block, as the module documentation explains.
#[cfg(not(target_arch = "wasm32"))]
pub fn list() -> Result<Vec<DeviceInfo>> {
    let devices = nusb::list_devices()
        .wait()
        .map_err(|e| Error::Transport(format!("cannot list USB devices: {e}")))?;

    Ok(devices.filter_map(|dev| describe(&dev)).collect())
}

/// Describe one device on the bus, or `None` for one no backend claims.
///
/// [`list`] runs it over every device, and the native USB open runs it over the
/// device it finds at a listed address, to compare the two
/// ([`DeviceInfo::changed_from`]).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn describe(dev: &nusb::DeviceInfo) -> Option<DeviceInfo> {
    let interfaces: Vec<InterfaceClass> = dev
        .interfaces()
        .map(|interface| {
            InterfaceClass::new(
                interface.class(),
                interface.subclass(),
                interface.protocol(),
            )
        })
        .collect();
    // Only the Rockchip rule reads the string, so it is fetched before the
    // classification for a Rockchip device alone, and after it for a device a
    // backend has claimed.
    let rockchip_serial = (dev.vendor_id() == ROCKCHIP_VID)
        .then(|| serial_string(dev))
        .flatten();
    let (vendor, mode) = classify(
        dev.vendor_id(),
        dev.product_id(),
        dev.usb_version(),
        rockchip_serial.as_deref(),
        &interfaces,
    )?;
    let serial = match rockchip_serial {
        Some(serial) => Some(serial),
        None if dev.vendor_id() == ROCKCHIP_VID => None,
        None => serial_string(dev),
    };
    Some(DeviceInfo {
        vendor,
        vendor_id: dev.vendor_id(),
        product_id: dev.product_id(),
        bcd_usb: dev.usb_version(),
        mode,
        bus_id: dev.bus_id().to_string(),
        device_address: dev.device_address(),
        port_chain: port_chain(dev),
        serial: serial.map(|text| crate::codec::printable(&text)),
    })
}

/// A device's serial-number string, or `None`.
///
/// Linux and macOS cache the string as they enumerate, so this does no device
/// I/O there. Windows usually caches it too, and where it has not, the string is
/// fetched from the hub without opening the device. A fetch that fails reads as
/// no string, which leaves an even flag classified as maskrom and settled by the
/// probe. It is asked of a Rockchip device and of a device a backend has
/// claimed, and of no other device on the bus.
#[cfg(not(target_arch = "wasm32"))]
fn serial_string(device: &nusb::DeviceInfo) -> Option<String> {
    device.get_serial_number_string().wait().ok().flatten()
}

/// The chain of hub ports a device hangs from, where the native USB stack reports
/// one.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn port_chain(device: &nusb::DeviceInfo) -> Vec<u8> {
    device.port_chain().to_vec()
}

/// The chain of hub ports a device hangs from, where the native USB stack reports
/// none: empty.
#[cfg(all(
    not(target_arch = "wasm32"),
    not(any(target_os = "linux", target_os = "macos", target_os = "windows"))
))]
fn port_chain(_device: &nusb::DeviceInfo) -> Vec<u8> {
    Vec::new()
}

/// Classify a Rockchip device from its descriptors.
///
/// Rockchip encodes the mode in the low bit of `bcdUSB`. Odd advertises loader,
/// and even advertises maskrom. The even flag does not hold to that: the RK3576
/// SPL loader and the RK3588 usbplug both run rockusb behind it, verified on
/// hardware.
///
/// The serial string tells them apart. On both boards measured, the BootROM
/// presents no string descriptors at all. The loader presents a serial string:
/// `Rockchip` on the RK3576, `rockchip` on the RK3588. An even flag with a
/// serial string is therefore a loader, and an even flag without one is maskrom.
///
/// Only the string's presence is read. Its text names no board, because every
/// board running a given loader presents the same one. An empty string counts as
/// none, which is how a browser can report a device without one.
///
/// Both answers are still **claims, not findings**. Two boards are the evidence,
/// and a BootROM on another part could present a string. A verb therefore settles
/// every even flag by opening the device and sending a `TEST_UNIT_READY`, as
/// [`DeviceInfo::probe_settles_mode`] describes. Only a device that faults it is a
/// real BootROM. An odd flag is trusted as loader, because no device has been seen
/// to run maskrom behind one.
///
/// A device that re-enumerated as mass storage is neither. Its low bit would
/// classify it as one of two modes it is not in, so the interface class is checked
/// first. [`classify`] has already set aside a device presenting an Android
/// interface, for the same reason.
///
/// The rule takes plain arguments, which either build can supply.
pub fn classify_rockchip(bcd_usb: u16, mass_storage: bool, serial: Option<&str>) -> Mode {
    let has_serial = serial.is_some_and(|serial| !serial.is_empty());
    if mass_storage {
        Mode::MassStorage
    } else if bcd_usb & 1 == 1 || has_serial {
        Mode::Loader
    } else {
        Mode::Maskrom
    }
}

/// Classify an Ingenic device from its descriptors.
///
/// Ingenic encodes the mode in what the device presents, not in `bcdUSB`, which is
/// the reverse of [`classify_rockchip`]. A device that presents the DFU interface
/// ([`DFU_INTERFACE_CLASS`]) is the post-bootstrap DFU gadget, whatever its product
/// ID. So is a device at [`INGENIC_DFU_PID`] whose interfaces could not be read, as
/// on a browser that has not opened it. Any other device on the vendor's VID is the
/// boot ROM, whose PID varies by family (`c309` on the T-series, `1000` on the
/// X1000, ...).
///
/// The interface is read first because the product ID is what a U-Boot build sets.
/// A gadget at the boot ROM's PID classified by its PID alone would be sent `VR_*`
/// requests it does not implement. The rule needs no per-SoC PID table either way.
///
/// Mass storage is checked first, for the same reason it is in
/// [`classify_rockchip`]. An Ingenic board running a Linux mass-storage gadget
/// belongs to the operating system's block layer, not to a boot protocol.
///
/// Like the Rockchip rule, this takes plain arguments rather than a device, so
/// either build can supply them.
pub fn classify_ingenic(
    product_id: u16,
    mass_storage: bool,
    interfaces: &[InterfaceClass],
) -> Mode {
    let dfu = interfaces.iter().any(|interface| {
        interface.class == DFU_INTERFACE_CLASS && interface.subclass == DFU_INTERFACE_SUBCLASS
    });
    if mass_storage {
        Mode::MassStorage
    } else if dfu || product_id == INGENIC_DFU_PID {
        Mode::Dfu
    } else {
        Mode::BootRom
    }
}

/// Reassemble `bcdUSB` from the three numbers a browser splits it into.
///
/// WebUSB reports `usbVersionMajor`, `usbVersionMinor` and `usbVersionSubminor`
/// rather than the raw field. The Rockchip mode convention is carried in that
/// field's low bit, as [`classify_rockchip`] describes. On the web, the mode of
/// every Rockchip board therefore depends on this function. An error here would
/// misclassify every board in the same direction.
///
/// The field is binary-coded decimal in the usual USB way, one nibble per number.
/// `2.0.1` is therefore `0x0201`, which is odd, and so a loader.
///
/// It is not `cfg`-gated, and it is tested on the host, because checking
/// arithmetic needs no browser.
pub fn bcd_usb(major: u8, minor: u8, subminor: u8) -> u16 {
    (u16::from(major) << 8) | (u16::from(minor) << 4) | u16::from(subminor)
}

/// Every interface class a device the browser returned declares, across every
/// alternate setting of every configuration the browser reports.
///
/// A device class of Mass Storage, declared on the device rather than an
/// interface, is counted as an interface of that class. A device that has not been
/// opened can report no configuration to read interfaces from, and the device
/// descriptor is then all there is.
#[cfg(target_arch = "wasm32")]
pub(crate) fn webusb_interfaces(device: &web_sys::UsbDevice) -> Vec<InterfaceClass> {
    let mut interfaces = Vec::new();
    if device.device_class() == CLASS_MASS_STORAGE {
        interfaces.push(InterfaceClass::new(CLASS_MASS_STORAGE, 0, 0));
    }

    let mut configurations: Vec<web_sys::UsbConfiguration> =
        device.configurations().iter().collect();
    if configurations.is_empty()
        && let Some(configuration) = device.configuration()
    {
        configurations.push(configuration);
    }

    for configuration in configurations {
        for interface in configuration.interfaces().iter() {
            for alternate in interface.alternates().iter() {
                interfaces.push(InterfaceClass::new(
                    alternate.interface_class(),
                    alternate.interface_subclass(),
                    alternate.interface_protocol(),
                ));
            }
        }
    }
    interfaces
}

/// Describe a device the browser returned.
///
/// It is the web implementation of the discovery seam. A page cannot scan a bus,
/// so no scan precedes this call. A page receives one device, from a chooser only a
/// user gesture can open. This function describes that single device and lists
/// nothing else. It produces the same [`DeviceInfo`] the native scan produces,
/// classified by the [`classify`] rule both builds share.
///
/// A device no backend claims is an [`Error`] naming its vendor ID, not a default,
/// so the function returns a [`Result`]. The backends encode the mode in different
/// fields. A misread backend would give a misread mode, and then a rockusb command
/// sent to an Ingenic boot ROM or an ADB daemon.
///
/// Two fields are left empty rather than invented. WebUSB reports no bus and no
/// address, because it returns a device object, not a place.
/// [`bus_id`](DeviceInfo::bus_id) is therefore empty, and
/// [`device_address`](DeviceInfo::device_address) is zero. The web build never asks
/// a person to transcribe a coordinate, because there is nothing short and stable
/// to transcribe. Its write confirmation is a re-pick rather than a typed address.
///
/// `bcdUSB` is reconstructed, because the browser splits it into three numbers and
/// the Rockchip mode convention is carried in its low bit. `2.0.1` is `0x0201`,
/// which is odd, and so a loader. The serial string comes from `serialNumber`,
/// which a browser reports without opening the device.
#[cfg(target_arch = "wasm32")]
pub fn describe_webusb(device: &web_sys::UsbDevice) -> Result<DeviceInfo> {
    let bcd_usb = bcd_usb(
        device.usb_version_major(),
        device.usb_version_minor(),
        device.usb_version_subminor(),
    );

    let (vendor, mode) = classify(
        device.vendor_id(),
        device.product_id(),
        bcd_usb,
        device.serial_number().as_deref(),
        &webusb_interfaces(device),
    )
    .ok_or_else(|| {
        Error::InvalidRequest(format!(
            "the browser returned a device on vendor ID {:04x} with no fastboot or ADB \
             interface, which is not one pyrographer has a backend for",
            device.vendor_id()
        ))
    })?;

    Ok(DeviceInfo {
        vendor,
        vendor_id: device.vendor_id(),
        product_id: device.product_id(),
        bcd_usb,
        mode,
        bus_id: String::new(),
        device_address: 0,
        port_chain: Vec::new(),
        serial: device
            .serial_number()
            .map(|text| crate::codec::printable(&text)),
        device: device.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A board running Linux as a USB gadget is in no boot mode, whatever vendor ID
    /// and parity it kept. One that also presents a vendor-specific interface is
    /// still listed, and the open decides whether it serves a boot protocol.
    #[test]
    fn a_running_systems_gadget_is_not_a_board_in_a_boot_mode() {
        let rndis = InterfaceClass::new(0xe0, 0x01, 0x03);
        let cdc_data = InterfaceClass::new(0x0a, 0x00, 0x00);
        let acm = InterfaceClass::new(0x02, 0x02, 0x01);
        let uvc = InterfaceClass::new(0x0e, 0x01, 0x00);
        for gadget in [&[rndis, cdc_data][..], &[acm, cdc_data], &[uvc]] {
            assert_eq!(
                classify(ROCKCHIP_VID, 0x0001, 0x0200, Some("serial"), gadget),
                None
            );
            assert_eq!(classify(INGENIC_VID, 0xc309, 0x0200, None, gadget), None);
        }
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350e, 0x0200, None, &[]),
            Some((Vendor::Rockchip, Mode::Maskrom)),
            "a list that could not be read is no evidence"
        );
        assert_eq!(
            classify(
                ROCKCHIP_VID,
                0x350e,
                0x0200,
                None,
                &[ROCKUSB_INTERFACE, acm]
            ),
            Some((Vendor::Rockchip, Mode::Maskrom))
        );
    }

    /// The interface an open claims is rockusb's own on a Rockchip device, and any
    /// vendor-specific one on an Ingenic boot ROM.
    #[test]
    fn an_open_claims_the_interface_the_boot_protocol_is_on() {
        let mtp = InterfaceClass::new(0xff, 0xff, 0x00);
        assert!(serves_boot_protocol(ROCKCHIP_VID, ROCKUSB_INTERFACE));
        assert!(!serves_boot_protocol(ROCKCHIP_VID, mtp));
        assert!(serves_boot_protocol(
            INGENIC_VID,
            InterfaceClass::new(0xff, 0, 0)
        ));
        assert!(!serves_boot_protocol(
            INGENIC_VID,
            InterfaceClass::new(0x02, 2, 1)
        ));
    }

    #[test]
    fn an_even_bcd_usb_is_maskrom_and_an_odd_one_is_loader() {
        // The values Rockchip parts actually advertise.
        assert_eq!(classify_rockchip(0x0200, false, None), Mode::Maskrom);
        assert_eq!(classify_rockchip(0x0201, false, None), Mode::Loader);
        // The rule is the low bit, not the value, so it holds for a part that
        // advertises something else entirely.
        assert_eq!(classify_rockchip(0x0110, false, None), Mode::Maskrom);
        assert_eq!(classify_rockchip(0x0301, false, None), Mode::Loader);
    }

    #[test]
    fn a_mass_storage_interface_outranks_the_bcd_usb_rule() {
        assert_eq!(classify_rockchip(0x0201, true, None), Mode::MassStorage);
        assert_eq!(classify_rockchip(0x0200, true, None), Mode::MassStorage);
    }

    /// The descriptors two boards presented, measured on hardware: the BootROM
    /// and the loader behind the same vendor ID and the same even flag, told apart
    /// by the serial string only the loader presents.
    #[test]
    fn an_even_flag_with_a_serial_string_is_a_loader() {
        let rockusb = InterfaceClass::new(0xff, 0x06, 0x05);
        // An RK3576 (H96 Max M9): the BootROM, then the SPL loader.
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350e, 0x0200, None, &[rockusb]),
            Some((Vendor::Rockchip, Mode::Maskrom))
        );
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350e, 0x0200, Some("Rockchip"), &[rockusb]),
            Some((Vendor::Rockchip, Mode::Loader))
        );
        // An RK3588S (NanoPi R6S): the BootROM, then the usbplug loader.
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350b, 0x0200, None, &[rockusb]),
            Some((Vendor::Rockchip, Mode::Maskrom))
        );
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350b, 0x0200, Some("rockchip"), &[rockusb]),
            Some((Vendor::Rockchip, Mode::Loader))
        );
    }

    /// A browser can report a device with no serial string as an empty one. It
    /// is no string, so it cannot turn a BootROM into a loader.
    #[test]
    fn an_empty_serial_string_is_no_serial_string() {
        assert_eq!(classify_rockchip(0x0200, false, Some("")), Mode::Maskrom);
    }

    /// The serial string can only add a loader. An odd flag is a loader without
    /// one, and mass storage outranks it as it outranks the flag.
    #[test]
    fn the_serial_string_neither_overrides_an_odd_flag_nor_mass_storage() {
        assert_eq!(classify_rockchip(0x0201, false, None), Mode::Loader);
        assert_eq!(
            classify_rockchip(0x0201, false, Some("Rockchip")),
            Mode::Loader
        );
        assert_eq!(
            classify_rockchip(0x0200, true, Some("Rockchip")),
            Mode::MassStorage
        );
    }

    /// A device at a reused address is another device when any fact a listing reads
    /// differs. The hub ports and the serial string count only where both
    /// descriptions carry one, because a platform can report neither.
    #[test]
    fn a_device_at_a_reused_address_is_compared_by_what_a_listing_reads() {
        let listed = DeviceInfo {
            port_chain: vec![1, 4],
            serial: Some("A5010-1".to_string()),
            ..rockchip(0x0201, Mode::Loader)
        };
        assert_eq!(listed.changed_from(&listed.clone()), None);

        let other_product = DeviceInfo {
            product_id: 0x330c,
            ..listed.clone()
        };
        let other_flag = DeviceInfo {
            bcd_usb: 0x0200,
            ..listed.clone()
        };
        let other_ports = DeviceInfo {
            port_chain: vec![1, 3],
            ..listed.clone()
        };
        let other_serial = DeviceInfo {
            serial: Some("A5010-2".to_string()),
            ..listed.clone()
        };
        let phone = DeviceInfo {
            vendor: Vendor::Android,
            mode: Mode::Adb,
            ..listed.clone()
        };
        let in_fastboot = DeviceInfo {
            mode: Mode::Fastboot,
            ..phone.clone()
        };
        for (now, names) in [
            (&other_product, "2207:330c"),
            (&other_flag, "0x0200"),
            (&other_ports, "[1, 3]"),
            (&other_serial, "A5010-2"),
        ] {
            let changed = listed.changed_from(now).expect("another device");
            assert!(changed.contains(names), "{changed}");
        }
        let changed = phone.changed_from(&in_fastboot).expect("another mode");
        assert!(changed.contains("fastboot"), "{changed}");

        let unreported = DeviceInfo {
            port_chain: Vec::new(),
            serial: None,
            ..listed.clone()
        };
        assert_eq!(listed.changed_from(&unreported), None);
        assert_eq!(unreported.changed_from(&listed), None);
    }

    /// A Rockchip device with these descriptors, for the probe rule.
    fn rockchip(bcd_usb: u16, mode: Mode) -> DeviceInfo {
        DeviceInfo {
            vendor: Vendor::Rockchip,
            vendor_id: ROCKCHIP_VID,
            product_id: 0x350e,
            bcd_usb,
            mode,
            bus_id: "001".to_string(),
            device_address: 5,
            port_chain: Vec::new(),
            serial: None,
        }
    }

    /// Every even flag is probed, whichever mode the serial string made of it. An
    /// odd flag is trusted, and a mode the interfaces named is not a claim.
    #[test]
    fn an_open_probes_every_even_flag() {
        assert!(rockchip(0x0200, Mode::Maskrom).probe_settles_mode());
        assert!(rockchip(0x0200, Mode::Loader).probe_settles_mode());
        assert!(!rockchip(0x0201, Mode::Loader).probe_settles_mode());
        assert!(!rockchip(0x0200, Mode::MassStorage).probe_settles_mode());
        let mut ingenic = rockchip(0x0200, Mode::BootRom);
        ingenic.vendor = Vendor::Ingenic;
        assert!(!ingenic.probe_settles_mode());
    }

    /// The DFU interface the post-bootstrap gadget presents.
    const DFU: InterfaceClass = InterfaceClass::new(DFU_INTERFACE_CLASS, DFU_INTERFACE_SUBCLASS, 2);

    #[test]
    fn ingenics_dfu_pid_is_dfu_and_every_other_pid_is_the_boot_rom() {
        // The PID the DFU gadget enumerates at, read where the interfaces cannot be.
        assert_eq!(classify_ingenic(INGENIC_DFU_PID, false, &[]), Mode::Dfu);
        // The boot-ROM PIDs vary by SoC family; none of them is the DFU one, so
        // the rule reports every one of them as the boot ROM without a table.
        assert_eq!(classify_ingenic(0xc309, false, &[]), Mode::BootRom); // T-series
        assert_eq!(classify_ingenic(0x1000, false, &[]), Mode::BootRom); // X1000
        assert_eq!(classify_ingenic(0xeaef, false, &[]), Mode::BootRom); // X2000E
    }

    /// A gadget built with the boot ROM's own product ID is still the gadget, by
    /// the interface it presents. Read by its PID alone, it would be sent `VR_*`
    /// requests.
    #[test]
    fn a_dfu_interface_is_dfu_at_any_product_id() {
        assert_eq!(classify_ingenic(0xc309, false, &[DFU]), Mode::Dfu);
        let run_time = InterfaceClass::new(DFU_INTERFACE_CLASS, DFU_INTERFACE_SUBCLASS, 1);
        assert_eq!(classify_ingenic(0xc309, false, &[run_time]), Mode::Dfu);
        // The boot ROM's own vendor interface is not one.
        let vendor = InterfaceClass::new(0xff, 0x00, 0x50);
        assert_eq!(classify_ingenic(0xc309, false, &[vendor]), Mode::BootRom);
    }

    #[test]
    fn a_mass_storage_interface_outranks_the_ingenic_pid_rule() {
        // Even at the DFU PID, a mass-storage interface means the OS owns the
        // flash, so it is reported first.
        assert_eq!(
            classify_ingenic(INGENIC_DFU_PID, true, &[]),
            Mode::MassStorage
        );
        assert_eq!(classify_ingenic(0xc309, true, &[DFU]), Mode::MassStorage);
    }

    /// The browser splits `bcdUSB` into three numbers, and the mode convention is
    /// carried in the low bit of the whole field. On the web, whether a board is
    /// running a loader depends on this reassembly alone. If it were wrong, it would
    /// misclassify every board in the same direction. That kind of error looks like
    /// a working program.
    ///
    /// It is checked on the host rather than in a browser, because checking
    /// arithmetic needs no browser.
    #[test]
    fn a_browsers_three_version_numbers_reassemble_into_the_field_the_mode_lives_in() {
        // What a Rockchip loader advertises: 2.0.1, and the low bit is what says
        // so.
        assert_eq!(bcd_usb(2, 0, 1), 0x0201);
        assert_eq!(
            classify_rockchip(bcd_usb(2, 0, 1), false, None),
            Mode::Loader
        );

        // And a maskrom: 2.0.0.
        assert_eq!(bcd_usb(2, 0, 0), 0x0200);
        assert_eq!(
            classify_rockchip(bcd_usb(2, 0, 0), false, None),
            Mode::Maskrom
        );

        // Each number lands in its own nibble, so a version that uses all three
        // still comes back whole.
        assert_eq!(bcd_usb(1, 1, 0), 0x0110);
        assert_eq!(bcd_usb(3, 2, 1), 0x0321);
    }

    /// The web build has no per-vendor pass to say which backend owns the device
    /// the chooser returned. The vendor ID alone says. It is checked on the host,
    /// because checking a lookup needs no browser.
    #[test]
    fn a_vendor_id_names_its_backend_and_an_unclaimed_one_names_none() {
        assert_eq!(Vendor::from_vid(ROCKCHIP_VID), Some(Vendor::Rockchip));
        assert_eq!(Vendor::from_vid(INGENIC_VID), Some(Vendor::Ingenic));
        // The legacy VID is a different number for the same backend: a JZ4740 is
        // seen and named rather than silently absent.
        assert_eq!(Vendor::from_vid(INGENIC_VID_LEGACY), Some(Vendor::Ingenic));

        // Somebody else's device is nobody's, and saying so is what keeps a
        // rockusb command off it.
        assert_eq!(Vendor::from_vid(0x0403), None);
        assert_eq!(Vendor::from_vid(0x0000), None);
    }

    /// The chooser's filters and the lookup that reads a picked device must agree
    /// about which devices are pyrographer's. Every ID in the filter list must
    /// resolve to a backend, and every vendor must appear in the list.
    #[test]
    fn every_id_the_web_chooser_filters_on_has_a_backend() {
        for vid in USB_VENDOR_IDS {
            assert!(
                Vendor::from_vid(vid).is_some(),
                "the chooser offers {vid:04x}, which no backend claims"
            );
        }
        assert!(USB_VENDOR_IDS.contains(&ROCKCHIP_VID));
        assert!(USB_VENDOR_IDS.contains(&INGENIC_VID));
        assert!(USB_VENDOR_IDS.contains(&INGENIC_VID_LEGACY));
    }

    /// Every interface the chooser filters on classifies as Android, so a device
    /// the chooser hands back for its interface is one [`classify`] claims.
    #[test]
    fn every_interface_the_web_chooser_filters_on_has_a_backend() {
        for interface in USB_INTERFACE_FILTERS {
            assert_eq!(
                classify(0x1234, 0x5678, 0x0200, None, &[interface]).map(|(vendor, _)| vendor),
                Some(Vendor::Android),
                "the chooser offers {interface:?}, which no backend claims"
            );
        }
    }

    /// The protocol byte is what separates ADB from fastboot. Both share the class
    /// and subclass.
    #[test]
    fn the_protocol_byte_names_adb_or_fastboot() {
        assert_eq!(classify_android(&[ADB_INTERFACE]), Some(Mode::Adb));
        assert_eq!(
            classify_android(&[FASTBOOT_INTERFACE]),
            Some(Mode::Fastboot)
        );
        // The same class and subclass with another protocol is neither.
        assert_eq!(
            classify_android(&[InterfaceClass::new(0xff, 0x42, 0x02)]),
            None
        );
        assert_eq!(classify_android(&[]), None);
    }

    /// A running phone presents MTP first and ADB after it. The ADB interface is
    /// found wherever it sits.
    #[test]
    fn a_phone_presenting_mtp_before_adb_is_an_adb_device() {
        let mtp = InterfaceClass::new(0x06, 0x01, 0x01);
        assert_eq!(
            classify(0x18d1, 0x4ee2, 0x0200, None, &[mtp, ADB_INTERFACE]),
            Some((Vendor::Android, Mode::Adb))
        );
    }

    /// A device presenting both protocols is waiting in fastboot.
    #[test]
    fn fastboot_outranks_adb_on_a_device_presenting_both() {
        assert_eq!(
            classify_android(&[ADB_INTERFACE, FASTBOOT_INTERFACE]),
            Some(Mode::Fastboot)
        );
    }

    /// A Rockchip device booted into Android answers ADB on Rockchip's vendor ID,
    /// and a U-Boot fastboot gadget can be built with it. By the `bcdUSB` parity
    /// alone, either one would read as maskrom or loader, and a verb would send a
    /// rockusb command to an ADB daemon. The interface is asked first.
    #[test]
    fn an_android_interface_on_rockchips_vendor_id_is_android_not_rockusb() {
        assert_eq!(
            classify(ROCKCHIP_VID, 0x0006, 0x0200, None, &[ADB_INTERFACE]),
            Some((Vendor::Android, Mode::Adb))
        );
        assert_eq!(
            classify(ROCKCHIP_VID, 0x0006, 0x0201, None, &[FASTBOOT_INTERFACE]),
            Some((Vendor::Android, Mode::Fastboot))
        );
        // The rockusb interface on the same vendor ID is still Rockchip's.
        let rockusb = InterfaceClass::new(0xff, 0x06, 0x05);
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350e, 0x0201, None, &[rockusb]),
            Some((Vendor::Rockchip, Mode::Loader))
        );
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350e, 0x0200, None, &[rockusb]),
            Some((Vendor::Rockchip, Mode::Maskrom))
        );
    }

    /// An Ingenic boot ROM and DFU gadget classify as before, and an Android
    /// interface on Ingenic's vendor ID is Android's.
    #[test]
    fn ingenic_devices_classify_by_product_id_unless_they_present_android() {
        let dfu = InterfaceClass::new(0xfe, 0x01, 0x02);
        assert_eq!(
            classify(INGENIC_VID, INGENIC_DFU_PID, 0x0200, None, &[dfu]),
            Some((Vendor::Ingenic, Mode::Dfu))
        );
        assert_eq!(
            classify(INGENIC_VID, 0xc309, 0x0200, None, &[]),
            Some((Vendor::Ingenic, Mode::BootRom))
        );
        assert_eq!(
            classify(INGENIC_VID, 0xc309, 0x0200, None, &[FASTBOOT_INTERFACE]),
            Some((Vendor::Android, Mode::Fastboot))
        );
    }

    /// Mass storage is read from the interfaces, as each vendor's rule needs it.
    #[test]
    fn a_mass_storage_interface_is_mass_storage_on_either_vendor() {
        let storage = InterfaceClass::new(CLASS_MASS_STORAGE, 0x06, 0x50);
        assert_eq!(
            classify(ROCKCHIP_VID, 0x350e, 0x0201, None, &[storage]),
            Some((Vendor::Rockchip, Mode::MassStorage))
        );
        assert_eq!(
            classify(INGENIC_VID, INGENIC_DFU_PID, 0x0200, None, &[storage]),
            Some((Vendor::Ingenic, Mode::MassStorage))
        );
    }

    /// A device on no claimed vendor ID, presenting no Android interface, is
    /// nobody's.
    #[test]
    fn a_device_no_backend_claims_is_not_classified() {
        let serial_adapter = InterfaceClass::new(0xff, 0xff, 0xff);
        assert_eq!(
            classify(0x0403, 0x6001, 0x0200, None, &[serial_adapter]),
            None
        );
    }

    /// Only the Android modes name an interface to open.
    #[test]
    fn only_the_android_modes_name_an_interface() {
        assert_eq!(Mode::Fastboot.interface(), Some(FASTBOOT_INTERFACE));
        assert_eq!(Mode::Adb.interface(), Some(ADB_INTERFACE));
        for mode in [
            Mode::Maskrom,
            Mode::Loader,
            Mode::BootRom,
            Mode::Dfu,
            Mode::MassStorage,
        ] {
            assert_eq!(mode.interface(), None);
        }
    }
}
