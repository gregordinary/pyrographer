//! An Android action: one fastboot or ADB task, run as a job of its own.
//!
//! An Android device has no flash agent, so an action does not borrow one. It
//! opens the device, runs, and drops the transport, the way a bootstrap does. The
//! device a reboot spoke to is gone when the reboot ends, and a device that stays
//! is opened again by the next action. Nothing is held open between actions, so a
//! phone left in the slot holds no interface another program might want.

use pyrographer_core::Error;
use pyrographer_core::codec::fastboot::Variables;
use pyrographer_core::fastboot::{Fastboot, RebootTarget};
use pyrographer_core::progress::{Cancel, Progress};
use pyrographer_core::transport::Transport;

use super::job::{EndOnDrop, Failable, Measured, Stoppable};
use crate::platform::{Handle, Shared, Wake, lock, share};

/// What an Android action does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AndroidTask {
    /// Read every variable a device in fastboot lists.
    Variables,
    /// Reboot a device in fastboot.
    Reboot(RebootTarget),
}

impl AndroidTask {
    /// What to call the action while it runs.
    pub fn label(&self) -> &'static str {
        match self {
            AndroidTask::Variables => "Reading fastboot variables",
            AndroidTask::Reboot(_) => "Rebooting",
        }
    }

    /// Whether the device leaves the bus when the action ends, so the slot that
    /// holds it names a device that is gone.
    pub fn device_leaves(&self) -> bool {
        matches!(self, AndroidTask::Reboot(_))
    }
}

/// What an Android action ended as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AndroidReport {
    /// The variables the device listed.
    Variables(Variables),
    /// The device was told to reboot, and took the command.
    Rebooted(RebootTarget),
}

/// What an Android action publishes, and the frame loop reads.
struct AndroidPublished {
    /// The most recent progress event, for an action that moves bytes.
    progress: Option<Progress>,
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
        lock(&self.shared).progress
    }

    fn started_at(&self) -> f64 {
        self.started_at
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
            progress: None,
            messages: Vec::new(),
            ended: None,
        });
        let job = AndroidJob {
            started_at,
            label: task.label(),
            board,
            device_leaves: task.device_leaves(),
            cancel: Cancel::new(),
            shared: shared.clone(),
        };
        let work = Self {
            transport,
            task,
            shared,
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
            wake,
        } = self;

        let guard = EndOnDrop::armed(
            shared.clone(),
            wake,
            "the Android action stopped before it finished. Rescan the device list to see the \
             device",
        );

        let mut fastboot = Fastboot::new(transport);
        let outcome = match task {
            AndroidTask::Variables => fastboot.variables().await.map(AndroidReport::Variables),
            AndroidTask::Reboot(target) => fastboot
                .reboot(target)
                .await
                .map(|()| AndroidReport::Rebooted(target)),
        };

        guard.finish(move |published| {
            published.ended = Some(outcome);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyrographer_core::transport::testing::{ScriptedTransport, Step};

    fn no_wake() -> Wake {
        Box::new(|| {})
    }

    #[test]
    fn reading_the_variables_reports_them() {
        let transport = ScriptedTransport::new(vec![
            Step::ExpectWrite(b"getvar:all".to_vec()),
            Step::Reply(b"INFOproduct: hammerhead".to_vec()),
            Step::Reply(b"OKAY".to_vec()),
        ]);
        let (work, job) = AndroidWork::new(transport, AndroidTask::Variables, None, 0.0, no_wake());
        assert!(!job.device_leaves);
        pollster::block_on(work.run());
        match job.take_ended() {
            Some(Ok(AndroidReport::Variables(variables))) => {
                assert_eq!(variables.product(), Some("hammerhead"));
            }
            other => panic!("expected the variables, got {other:?}"),
        }
    }

    #[test]
    fn a_reboot_reports_its_target_and_leaves_the_bus() {
        let transport = ScriptedTransport::new(vec![
            Step::ExpectWrite(b"reboot-recovery".to_vec()),
            Step::Disconnect,
        ]);
        let (work, job) = AndroidWork::new(
            transport,
            AndroidTask::Reboot(RebootTarget::Recovery),
            None,
            0.0,
            no_wake(),
        );
        assert!(job.device_leaves);
        pollster::block_on(work.run());
        assert!(matches!(
            job.take_ended(),
            Some(Ok(AndroidReport::Rebooted(RebootTarget::Recovery)))
        ));
    }

    #[test]
    fn a_refusal_is_the_ending() {
        let transport = ScriptedTransport::new(vec![
            Step::ExpectWrite(b"reboot-fastboot".to_vec()),
            Step::Reply(b"FAILunknown command".to_vec()),
        ]);
        let (work, job) = AndroidWork::new(
            transport,
            AndroidTask::Reboot(RebootTarget::Fastboot),
            None,
            0.0,
            no_wake(),
        );
        pollster::block_on(work.run());
        assert!(matches!(
            job.take_ended(),
            Some(Err(Error::DeviceRefused { .. }))
        ));
    }
}
