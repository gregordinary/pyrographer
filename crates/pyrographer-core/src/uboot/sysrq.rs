//! Rebooting a running Linux into its bootloader, by SysRq over its serial console.
//!
//! A board that has booted Linux holds its console with a login prompt or a shell.
//! The bootloader's prompt comes only after a reset. A power cycle gives one, and so
//! does the kernel's SysRq, with no login. On a serial console, a BREAK opens a
//! window of five seconds. The next character in it is a SysRq key, and never
//! reaches the tty. One BREAK is good for one key. **\[DOC\]** Linux v6.12's
//! `Documentation/admin-guide/sysrq.rst`, and `uart_handle_break` and
//! `uart_handle_sysrq_char` in `include/linux/serial_core.h`.
//!
//! The reboot key, `b`, resets the board at once. It neither syncs nor unmounts a
//! disk, as `emergency_restart` in `kernel/reboot.c` shows. **\[DOC\]** So
//! [`UBoot::reboot_linux`] sends three keys, each after its own BREAK:
//!
//! 1. `s` syncs every filesystem.
//! 2. `u` remounts every filesystem read-only.
//! 3. `b` resets the board.
//!
//! **Each key waits for the kernel's answer to the one before.** For each key it
//! handles, the kernel prints the key's action, such as `sysrq: Emergency Sync`, or
//! `This sysrq operation is disabled.` when its SysRq mask leaves that key off. It
//! raises the console's loglevel to print that line, so the line appears on a quiet
//! console too. Kernels before 5.x print `SysRq : ` first, on the same line.
//! **\[DOC\]** `__handle_sysrq` in `drivers/tty/sysrq.c`, v6.12 and v4.19.
//!
//! A kernel that does not take SysRq from this console passes the key to the tty as
//! ordinary input. That happens when SysRq is off (`kernel.sysrq` is 0), when the
//! kernel is built without `CONFIG_MAGIC_SYSRQ_SERIAL`, and when this port is not
//! the kernel's console. So `s` goes first, because a sync is the safest key to
//! have sent. When the kernel prints nothing for it, nothing more is sent. One `s`
//! with no Enter then sits in whatever reads the console. Without SysRq support,
//! the BREAK reaches the tty as well.
//!
//! The sync and the remount run after the kernel prints their action. Their
//! completion lines, `Emergency Sync complete` and `Emergency Remount complete`,
//! print at the console's own loglevel, so a quiet console can hide them. The wait
//! for each is the driver's quiet reads, and the next key follows either way.
//!
//! The reset line, `Resetting`, can be cut off by the reset itself. So the driver
//! waits for it only briefly, and then reads for the bootloader as
//! [`UBoot::interrupt_autoboot`] always does. A board that refuses the reset says
//! so, and the error names it.
//!
//! The reboot stops every program on the board without warning. A plain yes
//! confirms it, as a boot override is confirmed, because it involves one board and
//! writes nothing pyrographer chose.

use std::time::Duration;

use super::UBoot;
use crate::codec::console::Pattern;
use crate::console::{self, ConsoleSink, Patience};
use crate::progress::Cancel;
use crate::terminal::BREAK_HOLD;
use crate::transport::Serial;
use crate::{Error, Result};

/// What the kernel prints for a SysRq key its mask leaves off. **\[DOC\]**
pub const DISABLED: &[u8] = b"This sysrq operation is disabled";

/// How long the driver waits after a BREAK before it sends the key.
///
/// The kernel takes a key for five seconds after a BREAK. The pause only keeps the
/// key clear of the break. It is a read with a deadline, because the core reads no
/// clock, so output from the board can end it sooner.
pub const SYSRQ_GAP: Duration = Duration::from_millis(200);

/// How many quiet reads the driver waits for the kernel's answer to a key.
///
/// The kernel prints the answer as it takes the key, so a few quiet reads in a row
/// mean no answer is coming.
const ANSWER: Patience = Patience {
    silent_reads: 3,
    max_bytes: 256 * 1024,
    total_silent_reads: None,
};

/// How many reads the driver spends looking for the `Resetting` line.
///
/// Every read counts, because the bootloader starts printing soon after, and the
/// wait for its countdown must not start late.
const RESET_READS: u32 = 2;

/// A SysRq key the reboot sends, and the lines the kernel answers it with.
struct Key {
    /// The key.
    key: u8,
    /// The action the kernel prints as it takes the key.
    action: &'static [u8],
    /// The line the kernel prints when the action has finished.
    complete: &'static [u8],
}

/// `s`: sync every filesystem. **\[DOC\]** `drivers/tty/sysrq.c` and `fs/sync.c`.
const SYNC: Key = Key {
    key: b's',
    action: b"Emergency Sync",
    complete: b"Emergency Sync complete",
};

/// `u`: remount every filesystem read-only. **\[DOC\]** `drivers/tty/sysrq.c` and
/// `fs/super.c`.
const REMOUNT: Key = Key {
    key: b'u',
    action: b"Emergency Remount R/O",
    complete: b"Emergency Remount complete",
};

/// `b`: reset the board. **\[DOC\]** `drivers/tty/sysrq.c`.
const REBOOT: u8 = b'b';

/// What the kernel prints as it takes the reboot key.
const RESETTING: &[u8] = b"Resetting";

/// A reboot of the Linux a board runs, by SysRq over its serial console, before
/// any of it happens.
///
/// Nothing is asked of the board to make it. [`describe`](Self::describe) is the
/// whole of what a person agrees to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxReboot {
    _private: (),
}

impl LinuxReboot {
    /// The reboot [`UBoot::reboot_linux`] performs.
    pub fn plan() -> Self {
        Self { _private: () }
    }

    /// What the reboot does, as the sentences a front-end shows before it asks.
    pub fn describe(&self) -> &'static str {
        "pyrographer reboots the Linux running on the board by SysRq over this serial \
         console, so the board reaches its bootloader without a login. It sends a BREAK \
         and s, which syncs the disks. Then a BREAK and u, which remounts them read-only. \
         Then a BREAK and b, which resets the board at once. Programs on the board are not \
         stopped first, so whatever they have not saved is lost. Each key waits for the \
         kernel to answer the one before it. A kernel that does not take SysRq from this \
         console gets the s as ordinary input, with no Enter, and nothing more is sent. One \
         built without SysRq on its serial console gets the BREAK as well."
    }

    /// Say yes to this reboot.
    ///
    /// It consumes the plan, so one confirmation authorizes one reboot. The
    /// confirmation is a plain yes, as a boot override's is.
    pub fn confirm(self) -> ConfirmedReboot {
        ConfirmedReboot(self)
    }
}

/// A [`LinuxReboot`] a caller has agreed to, and the only thing
/// [`UBoot::reboot_linux`] takes.
// Not `Clone`: one confirmation, one reboot.
#[derive(Debug)]
pub struct ConfirmedReboot(LinuxReboot);

/// How the kernel answered the sync or the remount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The kernel took the key and printed that the action finished.
    Done,
    /// The kernel took the key, and its completion line did not appear before the
    /// line fell quiet. A quiet console hides that line.
    Begun,
    /// The kernel's SysRq mask leaves this key off.
    Disabled,
}

/// What the kernel answered, once the board is resetting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rebooted {
    /// The sync, `s`.
    pub sync: Step,
    /// The remount, `u`.
    pub remount: Step,
    /// Whether the kernel's `Resetting` line arrived. The reset can cut it off.
    pub reset_seen: bool,
}

impl Rebooted {
    /// What happened, as sentences for a person.
    pub fn describe(&self) -> String {
        let step = |step: Step, did: &str, began: &str, what: &str| match step {
            Step::Done => format!("The kernel {did}."),
            Step::Begun => format!(
                "The kernel began to {began}, and did not print that it finished before the \
                 line fell quiet."
            ),
            Step::Disabled => format!("The kernel's SysRq mask leaves the {what} off."),
        };
        let reset = if self.reset_seen {
            "It is resetting the board."
        } else {
            "It took the reset key."
        };
        format!(
            "{} {} {reset}",
            step(self.sync, "synced its disks", "sync its disks", "sync"),
            step(
                self.remount,
                "remounted its disks read-only",
                "remount its disks read-only",
                "remount"
            ),
        )
    }
}

impl<S: Serial> UBoot<S> {
    /// Reboot the Linux the board runs, by SysRq, so its bootloader comes up next.
    ///
    /// It sends a BREAK and `s`, a BREAK and `u`, and a BREAK and `b`. Each key waits
    /// for the kernel's answer to the one before, as the [module
    /// documentation](self) describes. Then the board resets.
    /// [`interrupt_autoboot`](Self::interrupt_autoboot) then stops its bootloader as
    /// it stops any. After a reboot, [`InterruptAt::Countdown`](super::InterruptAt)
    /// never sends a key to a line that falls silent, because a silent line is a board
    /// that is starting.
    ///
    /// # Errors
    ///
    /// [`Error::SysrqUnanswered`] when the kernel prints nothing for a key, and
    /// nothing more was sent. [`Error::SysrqRebootRefused`] when the kernel's SysRq
    /// mask leaves the reboot off.
    pub async fn reboot_linux(
        &mut self,
        confirmed: ConfirmedReboot,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Rebooted> {
        let ConfirmedReboot(_plan) = confirmed;

        let sync = self.sysrq_step(&SYNC, sink, cancel).await?;
        let remount = self.sysrq_step(&REMOUNT, sink, cancel).await?;

        self.send_sysrq(REBOOT, sink).await?;
        let reset = [Pattern::anywhere(RESETTING), Pattern::anywhere(DISABLED)];
        let found = console::look_for(
            &mut self.serial,
            &mut self.console,
            &reset,
            RESET_READS,
            sink,
            cancel,
        )
        .await?;
        if let Some(found) = &found {
            self.console.consume(found);
            if found.pattern == 1 {
                return Err(Error::SysrqRebootRefused {
                    remounted: remount != Step::Disabled,
                });
            }
        }
        self.after_reboot = true;
        Ok(Rebooted {
            sync,
            remount,
            reset_seen: found.is_some(),
        })
    }

    /// Send one SysRq key, and read how the kernel answered it.
    async fn sysrq_step(
        &mut self,
        key: &Key,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Step> {
        self.send_sysrq(key.key, sink).await?;

        let answers = [Pattern::anywhere(key.action), Pattern::anywhere(DISABLED)];
        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &answers,
            ANSWER,
            sink,
            cancel,
        )
        .await?;
        let Some(found) = found else {
            return Err(Error::SysrqUnanswered {
                key: char::from(key.key),
                transcript: self.console.tail_text(),
            });
        };
        self.console.consume(&found);
        if found.pattern == 1 {
            return Ok(Step::Disabled);
        }

        let complete = [Pattern::anywhere(key.complete)];
        let finished = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &complete,
            Patience::quiet_for(self.reads),
            sink,
            cancel,
        )
        .await?;
        Ok(match finished {
            Some(found) => {
                self.console.consume(&found);
                Step::Done
            }
            None => Step::Begun,
        })
    }

    /// Send a BREAK, pause, and send `key`.
    async fn send_sysrq(&mut self, key: u8, sink: ConsoleSink<'_>) -> Result<()> {
        self.serial.send_break(BREAK_HOLD).await?;
        let mut buf = [0u8; 256];
        match self.serial.read_within(&mut buf, SYSRQ_GAP).await {
            Ok(n) => {
                sink(&buf[..n]);
                self.console.push(&buf[..n]);
            }
            Err(Error::Timeout { .. }) => {}
            Err(other) => return Err(other),
        }
        self.serial.write_all(&[key]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedSerial, SerialStep};
    use crate::uboot::{INTERRUPT, InterruptAt};

    /// The steps that send one SysRq key: the break, the pause, the key.
    fn sysrq(key: u8) -> Vec<SerialStep> {
        vec![
            SerialStep::Break(BREAK_HOLD),
            SerialStep::Timeout,
            SerialStep::ExpectTx(vec![key]),
        ]
    }

    fn rx(text: &str) -> SerialStep {
        SerialStep::Rx(text.as_bytes().to_vec())
    }

    fn reboot(
        steps: Vec<SerialStep>,
        at: InterruptAt,
    ) -> (Result<Rebooted>, UBoot<ScriptedSerial>) {
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_reads(2)
            .with_interrupt_at(at);
        let result = pollster::block_on(uboot.reboot_linux(
            LinuxReboot::plan().confirm(),
            &mut |_| {},
            &Cancel::new(),
        ));
        (result, uboot)
    }

    /// The whole sequence on a kernel that answers every key, then the bootloader
    /// stopped as usual. Each key goes out only after the line before it.
    #[test]
    fn a_kernel_that_answers_is_synced_remounted_and_reset() {
        let mut steps = sysrq(b's');
        steps.push(rx("[  812.40] sysrq: Emergency Sync\r\n"));
        steps.push(rx("[  812.52] Emergency Sync complete\r\n"));
        steps.extend(sysrq(b'u'));
        steps.push(rx("[  813.10] sysrq: Emergency Remount R/O\r\n"));
        steps.push(rx("[  813.31] Emergency Remount complete\r\n"));
        steps.extend(sysrq(b'b'));
        steps.push(rx("[  813.90] sysrq: Resetting\r\n"));
        steps.extend([
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            rx("\r\nU-Boot 2026.10\r\nHit any key to stop autoboot:  3 "),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            rx("\r\n=> "),
        ]);

        let (rebooted, mut uboot) = reboot(steps, InterruptAt::Start);
        let rebooted = rebooted.expect("every key was answered");
        assert_eq!(
            rebooted,
            Rebooted {
                sync: Step::Done,
                remount: Step::Done,
                reset_seen: true,
            }
        );
        assert_eq!(
            rebooted.describe(),
            "The kernel synced its disks. The kernel remounted its disks read-only. It is \
             resetting the board."
        );
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the bootloader was stopped");
        uboot.into_serial().assert_drained();
    }

    /// A kernel that does not take SysRq from this console prints nothing for `s`,
    /// and nothing after the `s` is sent. A shell's echo is not an answer.
    #[test]
    fn a_kernel_that_does_not_answer_gets_only_the_first_key() {
        let mut steps = sysrq(b's');
        steps.extend([
            rx("s"),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ]);
        let (result, uboot) = reboot(steps, InterruptAt::Start);
        let Err(Error::SysrqUnanswered { key, transcript }) = result else {
            panic!("an unanswered key was taken as an answer: {result:?}");
        };
        assert_eq!(key, 's');
        assert!(transcript.contains('s'), "{transcript}");
        uboot.into_serial().assert_drained();
    }

    /// Keys the mask leaves off are noted, and the next key follows. A kernel
    /// before 5.x prints its `SysRq : ` header on the same line.
    #[test]
    fn keys_the_mask_leaves_off_are_noted_and_the_reboot_goes_on() {
        let mut steps = sysrq(b's');
        steps.push(rx("SysRq : This sysrq operation is disabled.\r\n"));
        steps.extend(sysrq(b'u'));
        steps.push(rx("SysRq : This sysrq operation is disabled.\r\n"));
        steps.extend(sysrq(b'b'));
        steps.push(rx("SysRq : Resetting\r\n"));

        let (rebooted, uboot) = reboot(steps, InterruptAt::Start);
        let rebooted = rebooted.expect("the reset was taken");
        assert_eq!(
            (rebooted.sync, rebooted.remount),
            (Step::Disabled, Step::Disabled)
        );
        assert_eq!(
            rebooted.describe(),
            "The kernel's SysRq mask leaves the sync off. The kernel's SysRq mask leaves the \
             remount off. It is resetting the board."
        );
        uboot.into_serial().assert_drained();
    }

    /// A completion line a quiet console hides is waited for, and the next key
    /// follows anyway.
    #[test]
    fn a_hidden_completion_line_is_waited_for_and_passed() {
        let mut steps = sysrq(b's');
        steps.extend([
            rx("sysrq: Emergency Sync\r\n"),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ]);
        steps.extend(sysrq(b'u'));
        steps.extend([
            rx("sysrq: Emergency Remount R/O\r\n"),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ]);
        steps.extend(sysrq(b'b'));
        steps.extend([SerialStep::Timeout, SerialStep::Timeout]);

        let (rebooted, uboot) = reboot(steps, InterruptAt::Start);
        assert_eq!(
            rebooted.expect("the reset was sent"),
            Rebooted {
                sync: Step::Begun,
                remount: Step::Begun,
                reset_seen: false,
            }
        );
        uboot.into_serial().assert_drained();
    }

    /// A refused reset is an error that says whether the disks are now read-only.
    #[test]
    fn a_refused_reset_says_the_board_runs_on() {
        let mut steps = sysrq(b's');
        steps.push(rx("sysrq: Emergency Sync\r\nEmergency Sync complete\r\n"));
        steps.extend(sysrq(b'u'));
        steps.push(rx(
            "sysrq: Emergency Remount R/O\r\nEmergency Remount complete\r\n",
        ));
        steps.extend(sysrq(b'b'));
        steps.push(rx("sysrq: This sysrq operation is disabled.\r\n"));

        let (result, uboot) = reboot(steps, InterruptAt::Start);
        assert!(
            matches!(result, Err(Error::SysrqRebootRefused { remounted: true })),
            "{result:?}"
        );
        uboot.into_serial().assert_drained();
    }

    /// After a reboot, a silent line is a board starting, so the countdown mode
    /// sends nothing to it and waits for the countdown.
    #[test]
    fn after_a_reboot_the_countdown_mode_does_not_probe_a_silent_line() {
        let mut steps = sysrq(b's');
        steps.push(rx("sysrq: Emergency Sync\r\nEmergency Sync complete\r\n"));
        steps.extend(sysrq(b'u'));
        steps.push(rx(
            "sysrq: Emergency Remount R/O\r\nEmergency Remount complete\r\n",
        ));
        steps.extend(sysrq(b'b'));
        steps.push(rx("sysrq: Resetting\r\n"));
        // DRAM calibration: silence, longer than the probe waits.
        steps.extend([
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            rx("Hit any key to stop autoboot:  1 "),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            rx("\r\n=> "),
        ]);

        let (rebooted, mut uboot) = reboot(steps, InterruptAt::Countdown);
        rebooted.expect("the reset was taken");
        uboot.reads = 8;
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the countdown was answered");
        uboot.into_serial().assert_drained();
    }
}
