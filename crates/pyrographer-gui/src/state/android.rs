//! An Android action: one fastboot or ADB task, run as a job of its own.
//!
//! An Android device has no flash agent, so an action does not borrow one. It
//! opens the device, runs, and drops the transport, the way a bootstrap does. The
//! device a reboot spoke to is gone when the reboot ends, and a device that stays
//! is opened again by the next action. Nothing is held open between actions, so a
//! phone left in the slot holds no interface another program might want.

use pyrographer_core::Error;
use pyrographer_core::adb::{self, Adb, ConfirmedSideload, SideloadPlan};
use pyrographer_core::codec::android_image;
use pyrographer_core::codec::fastboot::Variables;
use pyrographer_core::fastboot::{
    self, ConfirmedFlash, ConfirmedUnlock, Fastboot, FlashPlan, RebootTarget, SlotChoice,
    UnlockPlan, UnlockVia,
};
use pyrographer_core::progress::{Cancel, Progress};
use pyrographer_core::transport::Transport;

use super::job::Gauge;
use super::job::{EndOnDrop, Failable, Measured, Stoppable};
use crate::platform::{BoxedReadAt, Handle, Shared, Wake, lock, share};

/// What an Android action does.
///
/// The unlock carries a [`ConfirmedUnlock`], which only a plan a person agreed to
/// can produce, so an unlock nobody agreed to cannot be made.
pub enum AndroidTask {
    /// Read every variable a device in fastboot lists.
    Variables,
    /// Reboot a device in fastboot.
    Reboot(RebootTarget),
    /// Stage a boot image and boot it from RAM, writing nothing.
    Boot {
        /// The image, read at any offset.
        image: BoxedReadAt,
        /// What to call it in the report.
        name: String,
    },
    /// Read what an unlock would need to show before a person agrees to it.
    PlanUnlock(UnlockVia),
    /// Unlock the bootloader, as a person agreed to.
    Unlock(ConfirmedUnlock),
    /// Make a slot the active one.
    SetActive(String),
    /// Send one command as it is, ungated.
    Command(String),
    /// Read what a flash would show before a person agrees to it.
    PlanFlash {
        /// The image, read at any offset.
        image: BoxedReadAt,
        /// The partition, as the person named it.
        partition: String,
        /// Which slot, on a partition with slots.
        slot: SlotChoice,
        /// The product the device must answer, if the person named one.
        product: Option<String>,
    },
    /// Flash an image, as a person agreed to.
    Flash {
        /// The plan the person agreed to.
        confirmed: ConfirmedFlash,
        /// The image, read at any offset.
        image: BoxedReadAt,
    },
    /// Read what a sideload would show before a person agrees to it: the phone's
    /// banner, and the devices the package names.
    PlanSideload {
        /// The package, read at any offset.
        image: BoxedReadAt,
    },
    /// Send an update package to recovery's sideload, as a person agreed to.
    Sideload {
        /// The plan the person agreed to.
        confirmed: ConfirmedSideload,
        /// The package, read at any offset.
        image: BoxedReadAt,
    },
}

impl AndroidTask {
    /// What to call the action while it runs.
    pub fn label(&self) -> &'static str {
        match self {
            AndroidTask::Variables => "Reading fastboot variables",
            AndroidTask::Reboot(_) => "Rebooting",
            AndroidTask::Boot { .. } => "Booting from RAM",
            AndroidTask::PlanUnlock(_) => "Planning the unlock",
            AndroidTask::Unlock(_) => "Unlocking",
            AndroidTask::SetActive(_) => "Changing the active slot",
            AndroidTask::Command(_) => "Sending a fastboot command",
            AndroidTask::PlanFlash { .. } => "Planning the flash",
            AndroidTask::Flash { .. } => "Flashing",
            AndroidTask::PlanSideload { .. } => "Planning the sideload",
            AndroidTask::Sideload { .. } => "Sideloading",
        }
    }

    /// Whether the device leaves the bus when the action ends, so the slot that
    /// holds it names a device that is gone.
    pub fn device_leaves(&self) -> bool {
        matches!(self, AndroidTask::Reboot(_) | AndroidTask::Boot { .. })
    }
}

/// What an Android action ended as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AndroidReport {
    /// The variables the device listed.
    Variables(Variables),
    /// The device was told to reboot, and took the command.
    Rebooted(RebootTarget),
    /// The device staged the image and is booting it from RAM.
    Booted {
        /// The image's name.
        name: String,
        /// How many bytes it was.
        bytes: u64,
    },
    /// What an unlock would send, read from the device. This becomes a screen a
    /// person answers rather than a report.
    UnlockPlanned(UnlockPlan),
    /// The unlock was sent, and how it ended.
    UnlockSent(fastboot::UnlockEnd),
    /// The slot is active.
    SlotActive(String),
    /// A raw command's answer, and the lines the device sent first.
    Answered {
        /// The command as it was sent.
        command: String,
        /// The text of the device's `OKAY`.
        answer: String,
    },
    /// What a flash would write. This becomes a screen a person answers.
    FlashPlanned(FlashPlan),
    /// The device took every download of the image, and its `flash:`.
    Flashed {
        /// The partition written, with its slot's suffix.
        target: String,
    },
    /// What a sideload would send. This becomes a screen a person answers.
    SideloadPlanned(SideloadPlan),
    /// Recovery read the package to its end. It does not say whether it installed.
    Sideloaded {
        /// How many bytes were sent, counting each time recovery asked again.
        sent: u64,
    },
}

/// What an Android action publishes, and the frame loop reads.
struct AndroidPublished {
    /// The most recent progress event, for an action that moves bytes.
    progress: Gauge,
    /// The `INFO` and `TEXT` lines the device sent, in order.
    messages: Vec<String>,
    /// Set exactly once, when the action ends, however it ends.
    ended: Option<Result<AndroidReport, Error>>,
}

impl Failable for AndroidPublished {
    fn fail(&mut self, why: &'static str) {
        self.ended = Some(Err(Error::Internal(why.to_string())));
    }
}

/// An Android action in flight, from the frame loop's side.
pub struct AndroidJob {
    /// When it began, on the frame clock.
    pub started_at: f64,
    /// What to call it while it runs.
    pub label: &'static str,
    /// The device the action opened, so the harvest forgets the slot only if it
    /// still holds this device. `None` where the acquisition seam has no handle.
    pub board: Option<Handle>,
    /// Whether the device leaves the bus when the action ends.
    pub device_leaves: bool,
    cancel: Cancel,
    shared: Shared<AndroidPublished>,
}

impl Stoppable for AndroidJob {
    fn cancel_flag(&self) -> &Cancel {
        &self.cancel
    }
}

impl Measured for AndroidJob {
    fn progress(&self) -> Option<Progress> {
        lock(&self.shared).progress.event
    }

    fn elapsed(&self, now: f64) -> f64 {
        lock(&self.shared).progress.elapsed(now)
    }
}

impl AndroidJob {
    /// The lines the device has sent so far.
    pub fn messages(&self) -> Vec<String> {
        lock(&self.shared).messages.clone()
    }

    /// Take the action's ending, if it has ended.
    pub fn take_ended(&self) -> Option<Result<AndroidReport, Error>> {
        lock(&self.shared).ended.take()
    }
}

/// An Android action made but not yet started.
///
/// The app spawns it, and a test drives it inline against a scripted transport.
pub struct AndroidWork<T: Transport> {
    transport: T,
    task: AndroidTask,
    shared: Shared<AndroidPublished>,
    cancel: Cancel,
    wake: Wake,
}

impl<T: Transport> AndroidWork<T> {
    /// Make an Android action over an opened transport, and the handle the frame
    /// loop watches it through.
    pub(crate) fn new(
        transport: T,
        task: AndroidTask,
        board: Option<Handle>,
        started_at: f64,
        wake: Wake,
    ) -> (Self, AndroidJob) {
        let shared = share(AndroidPublished {
            progress: Gauge::default(),
            messages: Vec::new(),
            ended: None,
        });
        let cancel = Cancel::new();
        let job = AndroidJob {
            started_at,
            label: task.label(),
            board,
            device_leaves: task.device_leaves(),
            cancel: cancel.clone(),
            shared: shared.clone(),
        };
        let work = Self {
            transport,
            task,
            shared,
            cancel,
            wake,
        };
        (work, job)
    }

    /// Run the action and publish what it did. The transport is dropped when this
    /// returns.
    pub async fn run(self) {
        let AndroidWork {
            transport,
            task,
            shared,
            cancel,
            wake,
        } = self;

        let guard = EndOnDrop::armed(
            shared.clone(),
            wake,
            "the Android action stopped before it finished. Rescan the device list to see the \
             device",
        );

        let outcome = {
            let mut message = |line: &str| {
                lock(&shared).messages.push(line.to_string());
                guard.wake();
            };
            let mut progress = |event: Progress| {
                lock(&shared).progress.publish(event);
                guard.wake();
            };
            execute(transport, task, &mut message, &mut progress, &cancel).await
        };

        guard.finish(move |published| {
            published.ended = Some(outcome);
        });
    }
}

/// Run one Android action: a fastboot one over a fastboot interface, or a
/// sideload over recovery's ADB.
async fn execute<T: Transport>(
    transport: T,
    task: AndroidTask,
    message: &mut dyn FnMut(&str),
    progress: &mut dyn FnMut(Progress),
    cancel: &Cancel,
) -> Result<AndroidReport, Error> {
    let task = match task {
        AndroidTask::PlanSideload { mut image } => {
            let adb = Adb::connect(transport).await?;
            return adb::plan_sideload(&adb, image.as_mut())
                .await
                .map(AndroidReport::SideloadPlanned);
        }
        AndroidTask::Sideload {
            confirmed,
            mut image,
        } => {
            let mut adb = Adb::connect(transport).await?;
            // Recovery reads the package to verify it and again to install it, so
            // progress is measured against twice its size.
            let total = confirmed.plan().size * 2;
            progress(Progress::Started { total_bytes: total });
            let mut sent = 0u64;
            adb.sideload(
                confirmed,
                image.as_mut(),
                &mut |n| {
                    sent += n;
                    progress(Progress::Advanced {
                        done_bytes: sent.min(total),
                        total_bytes: total,
                    });
                },
                cancel,
            )
            .await?;
            progress(Progress::Finished { done_bytes: sent });
            return Ok(AndroidReport::Sideloaded { sent });
        }
        fastboot_task => fastboot_task,
    };
    let fastboot = &mut Fastboot::new(transport);
    match task {
        AndroidTask::Variables => fastboot.variables().await.map(AndroidReport::Variables),
        AndroidTask::Reboot(target) => fastboot
            .reboot(target)
            .await
            .map(|()| AndroidReport::Rebooted(target)),
        AndroidTask::Boot { mut image, name } => {
            let bytes = image.size();
            let mut first = vec![0u8; bytes.min(android_image::IDENTIFY_LEN as u64) as usize];
            image.read_at(0, &mut first).await?;
            let kind = android_image::identify(&first);
            let variables = fastboot.variables().await?;
            if let Some(why) = fastboot::boot_refusal(kind, bytes, &variables) {
                return Err(Error::InvalidRequest(why));
            }
            progress(Progress::Started { total_bytes: bytes });
            let mut done = 0;
            fastboot
                .boot(
                    image.as_mut(),
                    &mut |n| {
                        done += n;
                        progress(Progress::Advanced {
                            done_bytes: done,
                            total_bytes: bytes,
                        });
                    },
                    cancel,
                )
                .await?;
            progress(Progress::Finished { done_bytes: done });
            Ok(AndroidReport::Booted { name, bytes })
        }
        AndroidTask::PlanUnlock(via) => fastboot
            .plan_unlock(via)
            .await
            .map(AndroidReport::UnlockPlanned),
        AndroidTask::Unlock(confirmed) => fastboot
            .unlock(confirmed, message)
            .await
            .map(AndroidReport::UnlockSent),
        AndroidTask::SetActive(slot) => fastboot
            .set_active(&slot)
            .await
            .map(|()| AndroidReport::SlotActive(slot)),
        AndroidTask::Command(command) => fastboot
            .run(&command, fastboot::SLOW_REPLY, message)
            .await
            .map(|answer| AndroidReport::Answered { command, answer }),
        AndroidTask::PlanFlash {
            mut image,
            partition,
            slot,
            product,
        } => fastboot
            .plan_flash(image.as_mut(), &partition, slot, product)
            .await
            .map(AndroidReport::FlashPlanned),
        AndroidTask::Flash {
            confirmed,
            mut image,
        } => {
            let total = confirmed.plan().image_size;
            let target = confirmed.plan().target.clone();
            progress(Progress::Started { total_bytes: total });
            let mut done = 0u64;
            fastboot
                .flash(
                    confirmed,
                    image.as_mut(),
                    message,
                    &mut |n| {
                        done += n;
                        progress(Progress::Advanced {
                            done_bytes: done.min(total),
                            total_bytes: total,
                        });
                    },
                    cancel,
                )
                .await?;
            progress(Progress::Finished { done_bytes: done });
            Ok(AndroidReport::Flashed { target })
        }
        AndroidTask::PlanSideload { .. } | AndroidTask::Sideload { .. } => {
            unreachable!("a sideload runs over ADB, above")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyrographer_core::testing::{fastboot_act_identity, fastboot_plan_variables};
    use pyrographer_core::transport::testing::{ScriptedTransport, Step};

    fn no_wake() -> Wake {
        Box::new(|| {})
    }

    fn write(text: &str) -> Step {
        Step::ExpectWrite(text.as_bytes().to_vec())
    }

    fn reply(text: &str) -> Step {
        Step::Reply(text.as_bytes().to_vec())
    }

    /// Run one action against a script, and hand back how it ended and what the
    /// device said along the way.
    fn run(
        steps: Vec<Step>,
        task: AndroidTask,
    ) -> (Option<Result<AndroidReport, Error>>, Vec<String>) {
        let (work, job) =
            AndroidWork::new(ScriptedTransport::new(steps), task, None, 0.0, no_wake());
        pollster::block_on(work.run());
        (job.take_ended(), job.messages())
    }

    #[test]
    fn reading_the_variables_reports_them() {
        let (ended, _) = run(
            vec![
                write("getvar:all"),
                reply("INFOproduct: hammerhead"),
                reply("OKAY"),
            ],
            AndroidTask::Variables,
        );
        match ended {
            Some(Ok(AndroidReport::Variables(variables))) => {
                assert_eq!(variables.product(), Some("hammerhead"));
            }
            other => panic!("expected the variables, got {other:?}"),
        }
    }

    #[test]
    fn a_reboot_reports_its_target_and_leaves_the_bus() {
        let task = AndroidTask::Reboot(RebootTarget::Recovery);
        assert!(task.device_leaves());
        let (ended, _) = run(vec![write("reboot-recovery"), Step::Disconnect], task);
        assert!(matches!(
            ended,
            Some(Ok(AndroidReport::Rebooted(RebootTarget::Recovery)))
        ));
    }

    #[test]
    fn a_refusal_is_the_ending() {
        let (ended, _) = run(
            vec![write("reboot-fastboot"), reply("FAILunknown command")],
            AndroidTask::Reboot(RebootTarget::Fastboot),
        );
        assert!(matches!(ended, Some(Err(Error::DeviceRefused { .. }))));
    }

    /// A RAM boot reads the device's limit, checks the file, and boots it.
    #[test]
    fn a_boot_image_is_checked_staged_and_booted() {
        let image = b"ANDROID!kernel".to_vec();
        let task = AndroidTask::Boot {
            image: Box::new(image.clone()),
            name: "recovery.img".to_string(),
        };
        assert!(task.device_leaves());
        let (ended, _) = run(
            vec![
                write("getvar:all"),
                reply("INFOmax-download-size: 0x1000"),
                reply("OKAY"),
                write("download:0000000e"),
                reply("DATA0000000e"),
                Step::ExpectWrite(image),
                reply("OKAY"),
                write("boot"),
                reply("OKAY"),
            ],
            task,
        );
        match ended {
            Some(Ok(AndroidReport::Booted { name, bytes })) => {
                assert_eq!(name, "recovery.img");
                assert_eq!(bytes, 14);
            }
            other => panic!("expected a boot, got {other:?}"),
        }
    }

    /// A file that is not a boot image is refused before anything is staged.
    #[test]
    fn a_file_that_is_not_a_boot_image_is_not_booted() {
        let (ended, _) = run(
            vec![
                write("getvar:all"),
                reply("INFOmax-download-size: 0x1000"),
                reply("OKAY"),
            ],
            AndroidTask::Boot {
                image: Box::new(b"PK\x03\x04archive".to_vec()),
                name: "lineage.zip".to_string(),
            },
        );
        assert!(matches!(ended, Some(Err(Error::InvalidRequest(_)))));
    }

    #[test]
    fn an_unlock_plan_is_reported_for_a_screen_and_a_confirmed_one_unlocks() {
        let (ended, _) = run(
            fastboot_plan_variables(&["unlocked: no"]),
            AndroidTask::PlanUnlock(UnlockVia::Oem),
        );
        let Some(Ok(AndroidReport::UnlockPlanned(plan))) = ended else {
            panic!("expected a plan, got {ended:?}");
        };
        assert_eq!(plan.command(), "oem unlock");

        let mut steps = fastboot_act_identity(&["unlocked: no"]);
        steps.extend([
            write("oem unlock"),
            reply("INFOConfirm on the device"),
            reply("OKAY"),
        ]);
        let (ended, messages) = run(steps, AndroidTask::Unlock(plan.confirm()));
        assert!(matches!(
            ended,
            Some(Ok(AndroidReport::UnlockSent(fastboot::UnlockEnd::Taken)))
        ));
        assert_eq!(messages, vec!["Confirm on the device".to_string()]);
    }

    #[test]
    fn a_raw_command_reports_its_answer_and_the_lines_before_it() {
        let (ended, messages) = run(
            vec![
                write("oem device-info"),
                reply("INFODevice unlocked: false"),
                reply("OKAYdone"),
            ],
            AndroidTask::Command("oem device-info".to_string()),
        );
        assert!(matches!(
            ended,
            Some(Ok(AndroidReport::Answered { ref answer, .. })) if answer == "done"
        ));
        assert_eq!(messages, vec!["Device unlocked: false".to_string()]);
    }

    #[test]
    fn a_slot_change_reports_the_slot() {
        let (ended, _) = run(
            vec![write("set_active:a"), reply("OKAY")],
            AndroidTask::SetActive("a".to_string()),
        );
        assert!(matches!(
            ended,
            Some(Ok(AndroidReport::SlotActive(ref slot))) if slot == "a"
        ));
    }

    /// A sideload is planned over ADB from the package's metadata and the phone's
    /// banner, and the confirmed plan sends the package recovery asks for.
    #[test]
    fn a_sideload_is_planned_then_sent() {
        use pyrographer_core::codec::adb::{
            A_CLSE, A_CNXN, A_OKAY, A_OPEN, A_WRTE, HOST_BANNER, HOST_MAX_PAYLOAD, VERSION, header,
            service, sideload_service,
        };
        fn out(command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Vec<Step> {
            let mut steps = vec![Step::ExpectWrite(header(command, arg0, arg1, payload))];
            if !payload.is_empty() {
                steps.push(Step::ExpectWrite(payload.to_vec()));
            }
            steps
        }
        fn back(command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Vec<Step> {
            let mut steps = vec![Step::Reply(header(command, arg0, arg1, payload))];
            if !payload.is_empty() {
                steps.push(Step::Reply(payload.to_vec()));
            }
            steps
        }
        let connect = || {
            [
                out(A_CNXN, VERSION, HOST_MAX_PAYLOAD, HOST_BANNER.as_bytes()),
                back(
                    A_CNXN,
                    VERSION,
                    4096,
                    b"sideload::ro.product.device=dumpling;",
                ),
            ]
            .concat()
        };

        // Not a zip, so the plan refuses it as a package.
        let (ended, _) = run(
            connect(),
            AndroidTask::PlanSideload {
                image: Box::new(b"ANDROID!".to_vec()),
            },
        );
        assert!(matches!(ended, Some(Err(Error::InvalidRequest(_)))));

        // A package with no metadata still plans, and says so.
        let mut package = b"PK\x03\x04".to_vec();
        package.extend_from_slice(&[0; 8]);
        package.extend_from_slice(b"PK\x05\x06");
        package.extend_from_slice(&[0; 18]);
        let (ended, _) = run(
            connect(),
            AndroidTask::PlanSideload {
                image: Box::new(package.clone()),
            },
        );
        let Some(Ok(AndroidReport::SideloadPlanned(plan))) = ended else {
            panic!("expected a plan, got {ended:?}");
        };
        assert_eq!(plan.banner.device(), Some("dumpling"));

        let size = package.len() as u64;
        let opened = service(&sideload_service(size));
        let steps = [
            connect(),
            out(A_OPEN, 1, 0, &opened),
            back(A_OKAY, 7, 1, &[]),
            back(A_WRTE, 7, 1, b"00000000"),
            out(A_OKAY, 1, 7, &[]),
            out(A_WRTE, 1, 7, &package),
            back(A_OKAY, 7, 1, &[]),
            back(A_WRTE, 7, 1, b"DONEDONE"),
            out(A_OKAY, 1, 7, &[]),
            out(A_CLSE, 1, 7, &[]),
        ]
        .concat();
        let (ended, _) = run(
            steps,
            AndroidTask::Sideload {
                confirmed: plan.confirm(),
                image: Box::new(package),
            },
        );
        assert!(matches!(
            ended,
            Some(Ok(AndroidReport::Sideloaded { sent })) if sent == size
        ));
    }

    /// A flash is planned from the device's variables and the file, and the
    /// confirmed plan downloads the image and flashes it.
    #[test]
    fn a_flash_is_planned_then_written() {
        let image = b"ANDROID!kernel".to_vec();
        let (ended, _) = run(
            fastboot_plan_variables(&[
                "max-download-size: 0x1000",
                "partition-size:recovery: 0x2000",
                "has-slot:recovery: no",
                "is-logical:recovery: no",
            ]),
            AndroidTask::PlanFlash {
                image: Box::new(image.clone()),
                partition: "recovery".to_string(),
                slot: SlotChoice::Active,
                product: None,
            },
        );
        let Some(Ok(AndroidReport::FlashPlanned(plan))) = ended else {
            panic!("expected a plan, got {ended:?}");
        };
        assert_eq!(plan.target, "recovery");

        let mut steps = fastboot_act_identity(&[]);
        steps.extend([
            write("download:0000000e"),
            reply("DATA0000000e"),
            Step::ExpectWrite(image.clone()),
            reply("OKAY"),
            write("flash:recovery"),
            reply("INFOwriting"),
            reply("OKAY"),
        ]);
        let (ended, messages) = run(
            steps,
            AndroidTask::Flash {
                confirmed: plan.confirm(),
                image: Box::new(image),
            },
        );
        assert!(matches!(
            ended,
            Some(Ok(AndroidReport::Flashed { ref target })) if target == "recovery"
        ));
        assert_eq!(messages, vec!["writing".to_string()]);
    }
}
