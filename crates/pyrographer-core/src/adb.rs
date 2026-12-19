//! ADB: the driver recovery's sideload runs over.
//!
//! An Android recovery installs an update package by sideload. On the phone,
//! *Apply update*, then *Apply from ADB*, starts recovery's small ADB daemon. The
//! daemon asks the host for the package a block at a time. It reads the package once to
//! verify its signature, and again to install it **\[UNVERIFIED\]**. The daemon
//! requires no authentication **\[DOC\]**: `minadbd` sets `auth_required = false`,
//! with the comment "We can't require authentication for sideloading".
//!
//! [`Adb`] connects, opens one stream at a time, and moves data on it with the
//! protocol's flow control. Each write waits for the device's `OKAY` before the
//! next goes out. [`Adb::sideload`] answers the device's block requests from an
//! image read at any offset. ADB carries reboot and sideload here, and no shell.
//!
//! A sideload is planned before it runs. [`plan_sideload`] reads the device the
//! package names in its own metadata, and [`sideload_caution`] compares it with the
//! device the phone says it is. Recovery checks the package's signature and its
//! device itself. Asking first means a mismatch is seen before a byte goes out.
//!
//! A finished sideload is not a finished install. Recovery ends the transfer the
//! same way whatever the install did, as [`SIDELOAD_RESULT`] says.

use std::time::Duration;

use crate::codec::adb::{
    self, A_AUTH, A_CLSE, A_CNXN, A_OKAY, A_OPEN, A_WRTE, Banner, HEADER_LEN, HOST_BANNER,
    HOST_MAX_PAYLOAD, SIDELOAD_BLOCK, SideloadRequest, VERSION,
};
use crate::codec::zip;
use crate::image::ReadAt;
use crate::progress::{Cancel, SentSink};
use crate::transport::{BULK_DEADLINE, Transport};
use crate::{Error, Result};

/// How long a reply to the connection, or to an open, is waited for: the seam's
/// [`BULK_DEADLINE`].
pub const QUICK_REPLY: Duration = BULK_DEADLINE;

/// How long the next request of a sideload is waited for.
///
/// Recovery asks for blocks as it verifies and as it installs. Between them it
/// can be busy writing, so the wait is generous. It is not measured against a
/// phone. **\[WEAK\]**
pub const SIDELOAD_WAIT: Duration = Duration::from_secs(10 * 60);

/// The banner state recovery's sideload daemon connects with **\[DOC\]**.
pub const SIDELOAD_STATE: &str = "sideload";

/// One open stream: the host's id for it, and the device's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stream {
    local: u32,
    remote: u32,
}

/// A connected ADB device, and where the conversation with it stands.
pub struct Adb<T: Transport> {
    transport: T,
    banner: Banner,
    max_payload: usize,
    next_local: u32,
    desynchronized: bool,
}

impl<T: Transport> Adb<T> {
    /// Connect over `transport`, opened on the device's ADB interface.
    ///
    /// The host sends `CNXN` with its version, its payload limit and its banner.
    /// A device that needs no authentication answers with its own `CNXN`, and its
    /// banner says what it is doing. A device that answers `AUTH` wants a key
    /// pyrographer does not hold, and is refused with what to do instead.
    pub async fn connect(transport: T) -> Result<Self> {
        let mut adb = Self {
            transport,
            banner: Banner::default(),
            max_payload: adb::PRE_CONNECT_MAX_PAYLOAD,
            next_local: 1,
            desynchronized: false,
        };
        adb.send(A_CNXN, VERSION, HOST_MAX_PAYLOAD, HOST_BANNER.as_bytes())
            .await?;
        let (header, payload) = adb.receive(QUICK_REPLY).await?;
        match header.command {
            A_CNXN => {
                adb.banner = Banner::parse(&payload);
                adb.max_payload = header.arg1.min(HOST_MAX_PAYLOAD) as usize;
                if adb.max_payload == 0 {
                    adb.desynchronized = true;
                    return Err(Error::Protocol(
                        "the device connected with a payload limit of zero".to_string(),
                    ));
                }
                Ok(adb)
            }
            A_AUTH => Err(Error::DeviceRefused {
                command: "CNXN".to_string(),
                reason: "the device asks for ADB authentication, which pyrographer does not do. \
                         Recovery's sideload asks for none: on the phone, choose Apply update, \
                         then Apply from ADB, and connect again"
                    .to_string(),
            }),
            _ => {
                adb.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device answered a connection with {}",
                    header.name()
                )))
            }
        }
    }

    /// What the device said about itself as it connected.
    pub fn banner(&self) -> &Banner {
        &self.banner
    }

    /// The phone's serial number: its USB serial string, as the transport
    /// reports it. The banner's serial field is empty, because adbd writes none
    /// **\[DOC\]**.
    pub fn serial_number(&self) -> Option<&str> {
        self.transport.serial_number()
    }

    /// The most one write carries in this session.
    pub fn max_payload(&self) -> usize {
        self.max_payload
    }

    /// Whether the host has lost track of where the device is, so every further
    /// command is refused.
    pub fn is_desynchronized(&self) -> bool {
        self.desynchronized
    }

    /// Give the transport back.
    pub fn into_transport(self) -> T {
        self.transport
    }

    /// Open a stream to `service`.
    ///
    /// A device that cannot serve it closes the stream at once, and that is a
    /// refusal with the service's name.
    pub async fn open(&mut self, service: &str) -> Result<Stream> {
        let local = self.next_local;
        self.next_local += 1;
        self.send(A_OPEN, local, 0, &adb::service(service)).await?;
        let (header, _) = self.receive(QUICK_REPLY).await?;
        match header.command {
            A_OKAY if header.arg1 == local => Ok(Stream {
                local,
                remote: header.arg0,
            }),
            A_CLSE => Err(Error::DeviceRefused {
                command: service.to_string(),
                reason: "the device closed the stream as it opened".to_string(),
            }),
            _ => self.lost(format!(
                "the device answered an open of `{service}` with {}",
                header.name()
            )),
        }
    }

    /// Write `data` on a stream, in writes no larger than the session allows,
    /// each waiting for the device's `OKAY`.
    pub async fn write(&mut self, stream: Stream, data: &[u8]) -> Result<()> {
        for part in data.chunks(self.max_payload) {
            self.send(A_WRTE, stream.local, stream.remote, part).await?;
            let (header, _) = self.receive(QUICK_REPLY).await?;
            match header.command {
                A_OKAY if header.arg1 == stream.local => {}
                A_CLSE => {
                    return Err(Error::DeviceRefused {
                        command: "WRTE".to_string(),
                        reason: "the device closed the stream during a write".to_string(),
                    });
                }
                _ => {
                    return self.lost(format!(
                        "the device answered a write with {}",
                        header.name()
                    ));
                }
            }
        }
        Ok(())
    }

    /// Read what the device writes next on a stream, waiting up to `wait`, and
    /// acknowledge it. `None` is the device closing the stream.
    pub async fn read(&mut self, stream: Stream, wait: Duration) -> Result<Option<Vec<u8>>> {
        let (header, payload) = self.receive(wait).await?;
        match header.command {
            A_WRTE if header.arg1 == stream.local => {
                self.send(A_OKAY, stream.local, stream.remote, &[]).await?;
                Ok(Some(payload))
            }
            A_CLSE => Ok(None),
            _ => self.lost(format!(
                "the device sent {} where a stream's data belongs",
                header.name()
            )),
        }
    }

    /// Close a stream.
    pub async fn close(&mut self, stream: Stream) -> Result<()> {
        self.send(A_CLSE, stream.local, stream.remote, &[]).await
    }

    /// Answer recovery's block requests from `image`, as a person agreed to.
    ///
    /// The device asks for a block by number, and the host sends that block, the
    /// last one short rather than padded **\[DOC\]**. `DONEDONE` ends the transfer, and
    /// says nothing about the install ([`SIDELOAD_RESULT`]). Each block's bytes go to
    /// `sent`. Recovery reads the package more than once, so the bytes sent come to
    /// more than its size.
    ///
    /// The image is checked against the plan's length first, so a file changed
    /// since the plan is not sent. Neither is one planned for a phone that connected
    /// with another serial number, as another device, or in another state.
    ///
    /// A cancel stops the transfer between blocks, and recovery is then left waiting,
    /// so the conversation is over. It cannot interrupt a wait for recovery's next
    /// request. Recovery installs as it reads, so a transfer that stops once blocks
    /// have gone is [`Error::StoppedPartway`].
    pub async fn sideload(
        &mut self,
        confirmed: ConfirmedSideload,
        image: &mut dyn ReadAt,
        sent: SentSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let plan = confirmed.0;
        if let Some(why) = sideload_refusal(&plan) {
            return Err(Error::InvalidRequest(why));
        }
        let size = image.size();
        if size != plan.size {
            return Err(Error::InvalidRequest(format!(
                "the package is {size} bytes now, and it was {} when the sideload was planned. \
                 Plan it again",
                plan.size
            )));
        }
        // Two phones of one model differ in their serial numbers alone. One named on
        // one side and not on the other is a different answer, not a missing one.
        let serial = self.serial_number();
        if serial != plan.serial.as_deref() {
            let said = |serial: Option<&str>| match serial {
                Some(serial) => format!("serial number {serial}"),
                None => "no serial number".to_string(),
            };
            return Err(Error::InvalidRequest(format!(
                "the phone connected with {}, and the sideload was planned for one with {}. Plan \
                 it again for the phone that is connected now",
                said(serial),
                said(plan.serial.as_deref())
            )));
        }
        // A device the plan or the phone leaves unnamed says nothing either way.
        let another = matches!(
            (self.banner.device(), plan.banner.device()),
            (Some(now), Some(planned)) if now != planned
        );
        if another || self.banner.state != plan.banner.state {
            let said = |banner: &Banner| {
                format!(
                    "{} in {}",
                    banner.device().unwrap_or("a phone that names no device"),
                    banner.state
                )
            };
            return Err(Error::InvalidRequest(format!(
                "the phone connected as {}, and the sideload was planned for {}. Plan it again for \
                 the phone that is connected now",
                said(&self.banner),
                said(&plan.banner)
            )));
        }
        let mut sent_any = false;
        let mut counting = |n: u64| {
            sent_any = true;
            sent(n);
        };
        match self.serve_blocks(image, size, &mut counting, cancel).await {
            Err(cause) if sent_any => Err(Error::StoppedPartway {
                what: "the sideload stopped after recovery had read part of the package"
                    .to_string(),
                cause: Box::new(cause),
                then: Some(
                    "Recovery can have installed part of it. Look at the phone's screen, and \
                     sideload again from recovery before the phone starts its system"
                        .to_string(),
                ),
            }),
            ended => ended,
        }
    }

    /// [`sideload`](Self::sideload)'s exchange, once the plan has been checked.
    async fn serve_blocks(
        &mut self,
        image: &mut dyn ReadAt,
        size: u64,
        sent: SentSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let stream = self.open(&adb::sideload_service(size)).await?;
        let block = u64::from(SIDELOAD_BLOCK);
        let mut buffer = Vec::new();
        loop {
            if cancel.is_canceled() {
                self.desynchronized = true;
                return Err(Error::Canceled);
            }
            let Some(request) = self.read(stream, SIDELOAD_WAIT).await? else {
                return Err(Error::DeviceRefused {
                    command: "sideload".to_string(),
                    reason: "recovery closed the transfer before it said whether the install \
                             finished. The phone's screen says what happened"
                        .to_string(),
                });
            };
            match adb::parse_sideload_request(&request)
                .inspect_err(|_| self.desynchronized = true)?
            {
                SideloadRequest::Block(number) => {
                    let offset = number.checked_mul(block).filter(|&at| at < size);
                    let Some(offset) = offset else {
                        return self.lost(format!(
                            "recovery asked for block {number}, past the end of the {size}-byte \
                             package"
                        ));
                    };
                    let len = block.min(size - offset) as usize;
                    buffer.resize(len, 0);
                    image
                        .read_at(offset, &mut buffer)
                        .await
                        .inspect_err(|_| self.desynchronized = true)?;
                    self.write(stream, &buffer).await?;
                    sent(len as u64);
                }
                SideloadRequest::Done => {
                    let _ = self.close(stream).await;
                    return Ok(());
                }
                SideloadRequest::Failed => {
                    let _ = self.close(stream).await;
                    return Err(Error::DeviceRefused {
                        command: "sideload".to_string(),
                        reason: "recovery reported that the install failed. The phone's screen \
                                 says why"
                            .to_string(),
                    });
                }
            }
        }
    }

    /// Send one message: its header, then its payload as a transfer of its own.
    async fn send(&mut self, command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Result<()> {
        if self.desynchronized {
            return Err(Error::Desynchronized);
        }
        let header = adb::header(command, arg0, arg1, payload);
        self.transport
            .write_bulk(&header)
            .await
            .inspect_err(|_| self.desynchronized = true)?;
        if !payload.is_empty() {
            self.transport
                .write_bulk(payload)
                .await
                .inspect_err(|_| self.desynchronized = true)?;
        }
        Ok(())
    }

    /// Read one message: its header, then its payload, each waited for up to
    /// `wait`.
    ///
    /// An empty read before a header is passed over, because a device can end a
    /// payload that filled its last packet with a zero-length one **\[WEAK\]**.
    async fn receive(&mut self, wait: Duration) -> Result<(adb::Header, Vec<u8>)> {
        if self.desynchronized {
            return Err(Error::Desynchronized);
        }
        let mut bytes = Vec::new();
        for _ in 0..3 {
            bytes = self
                .transport
                .read_bulk_within(HEADER_LEN, wait)
                .await
                .inspect_err(|_| self.desynchronized = true)?;
            if !bytes.is_empty() {
                break;
            }
        }
        let header = adb::parse_header(&bytes).inspect_err(|_| self.desynchronized = true)?;
        let len = header.data_length as usize;
        if len > HOST_MAX_PAYLOAD as usize {
            return self.lost(format!(
                "the device sent a {len}-byte payload, more than the {HOST_MAX_PAYLOAD} the host \
                 takes"
            ));
        }
        let mut payload = Vec::with_capacity(len);
        while payload.len() < len {
            let part = self
                .transport
                .read_bulk_within(len - payload.len(), wait)
                .await
                .inspect_err(|_| self.desynchronized = true)?;
            if part.is_empty() {
                return self.lost("the device ended a payload short".to_string());
            }
            payload.extend_from_slice(&part);
        }
        Ok((header, payload))
    }

    /// Mark the conversation lost, and say why.
    fn lost<R>(&mut self, why: String) -> Result<R> {
        self.desynchronized = true;
        Err(Error::Protocol(why))
    }
}

/// What a package says about the devices it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageDevices {
    /// The devices its metadata names.
    Named(Vec<String>),
    /// Its metadata names none.
    NoneNamed,
    /// Its metadata could not be read, and why.
    Unreadable(String),
}

/// What a sideload would send, and what the two ends say about each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideloadPlan {
    /// The package's length.
    pub size: u64,
    /// The phone's serial number, from its USB serial string
    /// ([`Adb::serial_number`]). `None` for a phone that presents none, which
    /// leaves two phones of one model told apart by nothing but their place on
    /// the bus.
    pub serial: Option<String>,
    /// What the device said as it connected.
    pub banner: Banner,
    /// The devices the package names.
    pub package: PackageDevices,
}

impl SideloadPlan {
    /// Agree to this plan. The only way to make a [`ConfirmedSideload`].
    pub fn confirm(self) -> ConfirmedSideload {
        ConfirmedSideload(self)
    }
}

/// A [`SideloadPlan`] a person has agreed to, and the only thing
/// [`Adb::sideload`] takes.
// Not `Clone`: one confirmation, one sideload.
#[derive(Debug)]
pub struct ConfirmedSideload(SideloadPlan);

impl ConfirmedSideload {
    /// The plan that was agreed to.
    pub fn plan(&self) -> &SideloadPlan {
        &self.0
    }
}

/// Plan a sideload: read the device the package names, beside what the phone
/// said as it connected.
///
/// A file that is not a zip, or whose zip structure is broken, is refused here,
/// because recovery takes only a zip.
pub async fn plan_sideload<T: Transport>(
    adb: &Adb<T>,
    image: &mut dyn ReadAt,
) -> Result<SideloadPlan> {
    Ok(SideloadPlan {
        size: image.size(),
        serial: adb.serial_number().map(str::to_string),
        banner: adb.banner().clone(),
        package: package_devices(image).await?,
    })
}

/// What a finished sideload can say, in the words both front-ends show.
///
/// Recovery ends every sideload the same way, whether the package installed or not
/// **\[DOC\]**, so the phone's screen is the only thing that says.
pub const SIDELOAD_RESULT: &str = "Recovery has read the package. It does not report whether the \
     install worked, so look at the phone's screen.";

/// Why this sideload would be refused, or `None`.
///
/// The phone has to be in recovery's sideload, which its banner says.
pub fn sideload_refusal(plan: &SideloadPlan) -> Option<String> {
    if plan.banner.state != SIDELOAD_STATE {
        return Some(format!(
            "the device is in {}, not in recovery's sideload. On the phone, choose Apply update, \
             then Apply from ADB, and connect again",
            if plan.banner.state.is_empty() {
                "an unknown state"
            } else {
                &plan.banner.state
            }
        ));
    }
    None
}

/// What to look at before agreeing to this sideload, or `None`.
///
/// It is a package that names its devices, for a phone that names itself as none of
/// them. Nothing is refused on it. Recovery makes the check itself before it
/// installs, and one build can serve phones whose recovery gives another name. Where
/// either side names nothing, there is nothing to compare, and the plan says so.
pub fn sideload_caution(plan: &SideloadPlan) -> Option<String> {
    let (PackageDevices::Named(devices), Some(device)) = (&plan.package, plan.banner.device())
    else {
        return None;
    };
    (!devices.iter().any(|named| named == device)).then(|| {
        format!(
            "This package is for {}, and the phone says it is {device}. Check that it is the \
             right package. Recovery refuses one it reads as another phone's.",
            devices.join(", ")
        )
    })
}

/// Read the devices an update package names in its metadata.
async fn package_devices(image: &mut dyn ReadAt) -> Result<PackageDevices> {
    let size = image.size();
    let mut first = [0u8; 4];
    if size < 4 {
        return Err(not_a_package());
    }
    image.read_at(0, &mut first).await?;
    if &first != b"PK\x03\x04" {
        return Err(not_a_package());
    }

    let tail_len = size.min(zip::TAIL_LEN as u64);
    let tail_offset = size - tail_len;
    let mut tail = vec![0u8; tail_len as usize];
    image.read_at(tail_offset, &mut tail).await?;
    let directory = match zip::locate(&tail, tail_offset)? {
        zip::Located::Directory(directory) => directory,
        zip::Located::Zip64At(at) => {
            let mut end = vec![0u8; zip::ZIP64_END_LEN];
            read_inside(image, at, &mut end).await?;
            zip::zip64_directory(&end)?
        }
    };
    if directory.size > zip::MAX_DIRECTORY_LEN {
        return Ok(PackageDevices::Unreadable(format!(
            "its central directory is {} bytes, more than an update package holds",
            directory.size
        )));
    }
    let mut listing = vec![0u8; directory.size as usize];
    read_inside(image, directory.offset, &mut listing).await?;
    let entries = zip::entries(&listing)?;
    let Some(entry) = entries.iter().find(|entry| entry.name == zip::OTA_METADATA) else {
        return Ok(PackageDevices::Unreadable(format!(
            "it carries no {}",
            zip::OTA_METADATA
        )));
    };
    if entry.method != zip::STORED {
        return Ok(PackageDevices::Unreadable(format!(
            "its {} is compressed, and pyrographer does not unpack it",
            zip::OTA_METADATA
        )));
    }
    if entry.compressed > 64 * 1024 {
        return Ok(PackageDevices::Unreadable(format!(
            "its {} is {} bytes, more than metadata holds",
            zip::OTA_METADATA,
            entry.compressed
        )));
    }
    let mut local = [0u8; zip::LOCAL_HEADER_LEN];
    read_inside(image, entry.local_offset, &mut local).await?;
    let at = zip::data_offset(&local, entry)?;
    let mut text = vec![0u8; entry.compressed as usize];
    read_inside(image, at, &mut text).await?;
    let devices = zip::ota_devices(&String::from_utf8_lossy(&text));
    Ok(if devices.is_empty() {
        PackageDevices::NoneNamed
    } else {
        PackageDevices::Named(devices)
    })
}

/// Read a range the archive's own records named, refusing one past its end.
async fn read_inside(image: &mut dyn ReadAt, offset: u64, buf: &mut [u8]) -> Result<()> {
    if offset
        .checked_add(buf.len() as u64)
        .is_none_or(|end| end > image.size())
    {
        return Err(Error::InvalidRequest(
            "this file is not a readable zip archive: a record points past its end".to_string(),
        ));
    }
    image.read_at(offset, buf).await
}

/// A file that is not an update package.
fn not_a_package() -> Error {
    Error::InvalidRequest(
        "this file is not a zip archive, and recovery installs only an update package, which is \
         one"
        .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::adb::header;
    use crate::transport::testing::{ScriptedTransport, Step};

    /// The steps a message takes: its header, and its payload if it has one.
    fn sent(command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Vec<Step> {
        let mut steps = vec![Step::ExpectWrite(header(command, arg0, arg1, payload))];
        if !payload.is_empty() {
            steps.push(Step::ExpectWrite(payload.to_vec()));
        }
        steps
    }

    /// The steps a message the device sends takes.
    fn received(command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Vec<Step> {
        let mut steps = vec![Step::Reply(header(command, arg0, arg1, payload))];
        if !payload.is_empty() {
            steps.push(Step::Reply(payload.to_vec()));
        }
        steps
    }

    /// The connection a sideload starts with, from a device naming itself
    /// `device`, with a payload limit of `max`.
    fn connection(device: &str, max: u32) -> Vec<Step> {
        let banner = format!("sideload::ro.product.device={device};");
        [
            sent(A_CNXN, VERSION, HOST_MAX_PAYLOAD, HOST_BANNER.as_bytes()),
            received(A_CNXN, VERSION, max, banner.as_bytes()),
        ]
        .concat()
    }

    fn connected(steps: Vec<Step>) -> Adb<ScriptedTransport> {
        pollster::block_on(Adb::connect(ScriptedTransport::new(steps))).unwrap()
    }

    #[test]
    fn a_connection_reads_the_banner_and_the_smaller_payload_limit() {
        let adb = connected(connection("dumpling", 256 * 1024));
        assert_eq!(adb.banner().state, "sideload");
        assert_eq!(adb.banner().device(), Some("dumpling"));
        assert_eq!(adb.max_payload(), 256 * 1024);
        adb.into_transport().assert_drained();
    }

    /// A device that wants a key is told what to do instead.
    #[test]
    fn a_device_asking_for_authentication_is_refused_with_what_to_do() {
        let steps = [
            sent(A_CNXN, VERSION, HOST_MAX_PAYLOAD, HOST_BANNER.as_bytes()),
            received(A_AUTH, 1, 0, &[7; 20]),
        ]
        .concat();
        let result = pollster::block_on(Adb::connect(ScriptedTransport::new(steps)));
        match result {
            Err(Error::DeviceRefused { reason, .. }) => assert!(reason.contains("Apply from ADB")),
            Err(other) => panic!("expected a refusal, got {other:?}"),
            Ok(_) => panic!("expected a refusal"),
        }
    }

    /// A stream's data is acknowledged as it is read, and a write waits for the
    /// device's acknowledgment before the next part goes out.
    #[test]
    fn a_stream_moves_data_with_flow_control() {
        let steps = [
            connection("dumpling", 4),
            sent(A_OPEN, 1, 0, b"test-service:\0"),
            received(A_OKAY, 9, 1, &[]),
            sent(A_WRTE, 1, 9, b"abcd"),
            received(A_OKAY, 9, 1, &[]),
            sent(A_WRTE, 1, 9, b"ef"),
            received(A_OKAY, 9, 1, &[]),
            received(A_WRTE, 9, 1, b"hi"),
            sent(A_OKAY, 1, 9, &[]),
            received(A_CLSE, 9, 1, &[]),
        ]
        .concat();
        let mut adb = connected(steps);
        pollster::block_on(async {
            let stream = adb.open("test-service:").await?;
            adb.write(stream, b"abcdef").await?;
            assert_eq!(adb.read(stream, QUICK_REPLY).await?, Some(b"hi".to_vec()));
            assert_eq!(adb.read(stream, QUICK_REPLY).await?, None);
            Ok::<_, Error>(())
        })
        .unwrap();
        adb.into_transport().assert_drained();
    }

    #[test]
    fn a_service_the_device_closes_at_once_is_refused() {
        let steps = [
            connection("dumpling", 4096),
            sent(A_OPEN, 1, 0, b"reboot:bootloader\0"),
            received(A_CLSE, 0, 1, &[]),
        ]
        .concat();
        let mut adb = connected(steps);
        assert!(matches!(
            pollster::block_on(adb.open("reboot:bootloader")),
            Err(Error::DeviceRefused { .. })
        ));
        assert!(!adb.is_desynchronized());
    }

    fn plan(size: u64, state: &str, device: Option<&str>, package: PackageDevices) -> SideloadPlan {
        let banner = match device {
            Some(device) => format!("{state}::ro.product.device={device};"),
            None => format!("{state}::"),
        };
        SideloadPlan {
            size,
            serial: None,
            banner: Banner::parse(banner.as_bytes()),
            package,
        }
    }

    /// The sideload answers each block asked for, the last one short, and ends
    /// when recovery says it is done.
    #[test]
    fn a_sideload_answers_each_block_recovery_asks_for() {
        let block = SIDELOAD_BLOCK as usize;
        let mut image: Vec<u8> = (0..block + 100).map(|i| (i % 251) as u8).collect();
        let size = image.len() as u64;
        let service = adb::service(&adb::sideload_service(size));
        let steps = [
            connection("dumpling", 256 * 1024),
            sent(A_OPEN, 1, 0, &service),
            received(A_OKAY, 5, 1, &[]),
            // Recovery reads the end first, then the start, then the end again.
            received(A_WRTE, 5, 1, b"00000001"),
            sent(A_OKAY, 1, 5, &[]),
            sent(A_WRTE, 1, 5, &image[block..]),
            received(A_OKAY, 5, 1, &[]),
            received(A_WRTE, 5, 1, b"00000000"),
            sent(A_OKAY, 1, 5, &[]),
            sent(A_WRTE, 1, 5, &image[..block]),
            received(A_OKAY, 5, 1, &[]),
            received(A_WRTE, 5, 1, b"00000001"),
            sent(A_OKAY, 1, 5, &[]),
            sent(A_WRTE, 1, 5, &image[block..]),
            received(A_OKAY, 5, 1, &[]),
            received(A_WRTE, 5, 1, b"DONEDONE"),
            sent(A_OKAY, 1, 5, &[]),
            sent(A_CLSE, 1, 5, &[]),
        ]
        .concat();
        let mut adb = connected(steps);
        let confirmed = plan(
            size,
            "sideload",
            Some("dumpling"),
            PackageDevices::Named(vec!["dumpling".into()]),
        )
        .confirm();
        let mut total = 0;
        pollster::block_on(adb.sideload(
            confirmed,
            &mut image,
            &mut |n| total += n,
            &Cancel::new(),
        ))
        .unwrap();
        assert_eq!(total, 2 * 100 + block as u64);
        adb.into_transport().assert_drained();
    }

    #[test]
    fn a_failed_install_is_reported_in_recoverys_words() {
        let mut image = vec![0u8; 10];
        let service = adb::service(&adb::sideload_service(10));
        let steps = [
            connection("dumpling", 4096),
            sent(A_OPEN, 1, 0, &service),
            received(A_OKAY, 5, 1, &[]),
            received(A_WRTE, 5, 1, b"FAILFAIL"),
            sent(A_OKAY, 1, 5, &[]),
            sent(A_CLSE, 1, 5, &[]),
        ]
        .concat();
        let mut adb = connected(steps);
        let confirmed = plan(10, "sideload", None, PackageDevices::NoneNamed).confirm();
        assert!(matches!(
            pollster::block_on(adb.sideload(confirmed, &mut image, &mut |_| {}, &Cancel::new())),
            Err(Error::DeviceRefused { .. })
        ));
    }

    /// A request past the end of the package says the two ends disagree about
    /// what is being sent.
    #[test]
    fn a_block_past_the_end_ends_the_conversation() {
        let mut image = vec![0u8; 10];
        let service = adb::service(&adb::sideload_service(10));
        let steps = [
            connection("dumpling", 4096),
            sent(A_OPEN, 1, 0, &service),
            received(A_OKAY, 5, 1, &[]),
            received(A_WRTE, 5, 1, b"00000001"),
            sent(A_OKAY, 1, 5, &[]),
        ]
        .concat();
        let mut adb = connected(steps);
        let confirmed = plan(10, "sideload", None, PackageDevices::NoneNamed).confirm();
        assert!(matches!(
            pollster::block_on(adb.sideload(confirmed, &mut image, &mut |_| {}, &Cancel::new())),
            Err(Error::Protocol(_))
        ));
        assert!(adb.is_desynchronized());
    }

    /// A phone outside recovery's sideload is refused. A package that names another
    /// phone is a caution, because recovery makes that check itself and gives the
    /// phone's name its own way.
    #[test]
    fn a_phone_not_in_sideload_is_refused_and_another_phones_package_is_a_caution() {
        let named = PackageDevices::Named(vec!["cheeseburger".into()]);
        let mismatch = plan(1, "sideload", Some("dumpling"), named.clone());
        assert!(sideload_refusal(&mismatch).is_none());
        let said = sideload_caution(&mismatch).expect("the two names differ");
        assert!(
            said.contains("cheeseburger") && said.contains("dumpling"),
            "{said}"
        );

        let matches = plan(1, "sideload", Some("cheeseburger"), named.clone());
        assert!(sideload_refusal(&matches).is_none());
        assert!(sideload_caution(&matches).is_none());

        assert!(
            sideload_refusal(&plan(1, "recovery", Some("cheeseburger"), named.clone())).is_some()
        );
        assert!(sideload_caution(&plan(1, "sideload", None, named)).is_none());
        let unnamed = plan(1, "sideload", Some("dumpling"), PackageDevices::NoneNamed);
        assert!(sideload_caution(&unnamed).is_none());
    }

    /// A sideload planned for one phone is not sent to another that answers at its
    /// address.
    #[test]
    fn a_sideload_planned_for_another_phone_is_not_sent() {
        let mut image = vec![0u8; 10];
        let mut adb = connected(connection("dumpling", 4096));
        let planned = plan(
            10,
            "sideload",
            Some("cheeseburger"),
            PackageDevices::NoneNamed,
        );
        let error = pollster::block_on(adb.sideload(
            planned.confirm(),
            &mut image,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("another phone");
        assert!(error.to_string().contains("cheeseburger"), "{error}");
        adb.into_transport().assert_drained();
    }

    /// Two phones of one model, in one state, differ in their serial numbers alone.
    /// A sideload planned for one is not sent to the other, and a serial number on
    /// one side with none on the other is a difference, not a match.
    #[test]
    fn a_sideload_planned_for_a_phone_with_another_serial_number_is_not_sent() {
        for (planned, now) in [
            (Some("A5010-1"), Some("A5010-2")),
            (Some("A5010-1"), None),
            (None, Some("A5010-2")),
        ] {
            let mut image = vec![0u8; 10];
            let mut transport = ScriptedTransport::new(connection("dumpling", 4096));
            if let Some(now) = now {
                transport = transport.with_serial(now);
            }
            let mut adb = pollster::block_on(Adb::connect(transport)).unwrap();
            let mut plan = plan(10, "sideload", Some("dumpling"), PackageDevices::NoneNamed);
            plan.serial = planned.map(str::to_string);
            let error = pollster::block_on(adb.sideload(
                plan.confirm(),
                &mut image,
                &mut |_| {},
                &Cancel::new(),
            ))
            .expect_err("another phone");
            let text = error.to_string();
            assert!(text.contains("serial number"), "{text}");
            if planned.is_none() || now.is_none() {
                assert!(text.contains("no serial number"), "{text}");
            }
            adb.into_transport().assert_drained();
        }
    }

    /// The plan records the serial number the phone presents.
    #[test]
    fn a_sideload_plan_records_the_phones_serial_number() {
        let transport = ScriptedTransport::new(connection("dumpling", 4096)).with_serial("A5010-1");
        let adb = pollster::block_on(Adb::connect(transport)).unwrap();
        let mut package = crate::codec::zip::tests::build(&[("payload.bin", b"0123")], b"");
        let plan = pollster::block_on(plan_sideload(&adb, &mut package)).expect("plans");
        assert_eq!(plan.serial.as_deref(), Some("A5010-1"));
        adb.into_transport().assert_drained();
    }

    /// A transfer that stops once recovery has read some of the package says that the
    /// phone can be part-way through an install.
    #[test]
    fn a_sideload_stopped_after_a_block_says_so() {
        let mut image = vec![0u8; 10];
        let service = adb::service(&adb::sideload_service(10));
        let steps = [
            connection("dumpling", 4096),
            sent(A_OPEN, 1, 0, &service),
            received(A_OKAY, 5, 1, &[]),
            received(A_WRTE, 5, 1, b"00000000"),
            sent(A_OKAY, 1, 5, &[]),
            sent(A_WRTE, 1, 5, &image),
            received(A_OKAY, 5, 1, &[]),
        ]
        .concat();
        let mut adb = connected(steps);
        let cancel = Cancel::new();
        let canceling = cancel.clone();
        let error = pollster::block_on(adb.sideload(
            plan(10, "sideload", None, PackageDevices::NoneNamed).confirm(),
            &mut image,
            &mut |_| canceling.cancel(),
            &cancel,
        ))
        .expect_err("canceled after the first block");
        assert!(
            matches!(&error, Error::StoppedPartway { cause, .. } if matches!(**cause, Error::Canceled)),
            "{error:?}"
        );
        assert!(error.to_string().contains("phone's screen"), "{error}");
    }

    /// A package changed since the plan is not sent.
    #[test]
    fn a_package_changed_since_the_plan_is_not_sent() {
        let mut image = vec![0u8; 11];
        let mut adb = connected(connection("dumpling", 4096));
        let confirmed = plan(10, "sideload", None, PackageDevices::NoneNamed).confirm();
        assert!(matches!(
            pollster::block_on(adb.sideload(confirmed, &mut image, &mut |_| {}, &Cancel::new())),
            Err(Error::InvalidRequest(_))
        ));
        adb.into_transport().assert_drained();
    }

    /// The plan reads the devices from a real archive's metadata.
    #[test]
    fn the_plan_reads_the_devices_the_package_names() {
        let mut package = crate::codec::zip::tests::build(
            &[
                ("payload.bin", b"0123456789"),
                (zip::OTA_METADATA, b"ota-type=AB\npre-device=dumpling\n"),
            ],
            &[0xaa; 40],
        );
        let adb = connected(connection("dumpling", 4096));
        let plan = pollster::block_on(plan_sideload(&adb, &mut package)).unwrap();
        assert_eq!(plan.package, PackageDevices::Named(vec!["dumpling".into()]));
        assert!(sideload_refusal(&plan).is_none());

        let mut boot = b"ANDROID!kernel".to_vec();
        assert!(matches!(
            pollster::block_on(plan_sideload(&adb, &mut boot)),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[test]
    fn a_package_with_no_metadata_says_so() {
        let mut package = crate::codec::zip::tests::build(&[("payload.bin", b"0123")], b"");
        let adb = connected(connection("dumpling", 4096));
        let plan = pollster::block_on(plan_sideload(&adb, &mut package)).unwrap();
        assert!(matches!(plan.package, PackageDevices::Unreadable(_)));
    }
}
