//! Progress reporting and cancellation for long operations.
//!
//! Core never prints and never reads a clock. A long verb reports what it has
//! moved by emitting [`Progress`] events to a sink the caller supplies. It checks
//! a [`Cancel`] token between windows, so the caller can stop a transfer already
//! running. The caller renders percentages, throughput and progress bars.
//! Throughput needs a clock, and only the caller reads one. [`seconds_left`] and
//! [`describe_seconds`] turn the caller's clock into the time a job has left, worded
//! once for every front-end.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// An event a long-running verb emits as it works.
///
/// Counts are in bytes, not sectors, so a caller rendering a progress bar needs
/// no backend's sector size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// The operation has begun and will move `total_bytes` in all.
    Started {
        /// Bytes the operation will move.
        total_bytes: u64,
    },
    /// A window completed.
    Advanced {
        /// Bytes moved so far, counting from the start of the operation.
        done_bytes: u64,
        /// Bytes the operation will move.
        total_bytes: u64,
    },
    /// The operation finished.
    Finished {
        /// Bytes moved in all.
        done_bytes: u64,
    },
}

/// Where a verb sends its [`Progress`] events.
///
/// It is a borrowed closure rather than a channel, so core needs no dependency to
/// carry one. The CLI renders straight to the terminal. The GUI
/// writes into the state its next frame reads, and a test collects into a `Vec`.
/// Pass `&mut |_| {}` to ignore progress.
pub type ProgressSink<'a> = &'a mut dyn FnMut(Progress);

/// Where a driver reports the bytes it has just sent, for a caller tallying
/// progress across more than one transfer.
///
/// A fastboot flash of a large image is several downloads, and a sideload sends
/// the package more than once. The driver therefore reports each window's bytes,
/// and the caller keeps the count. Pass `&mut |_| {}` to ignore them.
pub type SentSink<'a> = &'a mut dyn FnMut(u64);

/// A cancellation token shared between a caller and a running verb.
///
/// Clones share one flag. The caller sets it with [`Cancel::cancel`] from
/// anywhere, such as a GUI button or a signal handler. The verb checks it at its
/// next window boundary and returns [`Error::Canceled`](crate::Error::Canceled).
/// Canceling therefore stops the operation between transfers, never partway
/// through one, so the device is never left mid-command.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// Create a token that has not been canceled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask any verb holding a clone of this token to stop.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation has been asked for.
    pub fn is_canceled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Pause the current task for `millis` milliseconds, honoring the device's pace.
///
/// Devices set their own pace. A maskrom board needs a DRAM settle after a stage,
/// and a DFU device returns a `bwPollTimeout` the host must wait before its next
/// request. Every such wait is spent here, so it is spent the same way everywhere.
/// A `millis` of zero returns at once. That is the common case, and it keeps a hot
/// poll loop from touching the clock at all.
///
/// The native build blocks the thread. The USB transport blocks the same way, and
/// under `pollster` it costs nothing. The web build cannot block a thread. It
/// yields to the event loop for `millis` through a `setTimeout`-backed await, then
/// resumes. The device-facing flows that use this are **\[UNVERIFIED\]** in a
/// browser, but the delay is not silently dropped.
pub(crate) async fn settle(millis: u32) {
    if millis == 0 {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::sleep(std::time::Duration::from_millis(u64::from(millis)));
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return;
        };
        let millis = i32::try_from(millis).unwrap_or(i32::MAX);
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, millis);
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }
}

/// The longest a wait that a file names is honored for, in milliseconds.
///
/// A loader container's delay is 32 bits, and the delays real ones name are tens of
/// milliseconds. A damaged field would otherwise hold a job for weeks.
pub(crate) const LONGEST_SETTLE_MS: u32 = 30_000;

/// [`settle`], for a wait somebody can cancel.
///
/// It sleeps a tenth of a second at a time, and returns
/// [`Error::Canceled`](crate::Error::Canceled) once `cancel` is set.
pub(crate) async fn settle_unless(millis: u32, cancel: &Cancel) -> crate::Result<()> {
    const SLICE_MS: u32 = 100;
    let mut left = millis;
    while left > 0 {
        if cancel.is_canceled() {
            return Err(crate::Error::Canceled);
        }
        let slice = left.min(SLICE_MS);
        settle(slice).await;
        left -= slice;
    }
    Ok(())
}

/// How many seconds the rest of a job takes at the rate it has kept so far.
///
/// `elapsed` is the caller's clock, the seconds since the job began. Core reads no
/// clock, because `Instant::now()` panics on `wasm32`. The answer is `None` before
/// any bytes have moved, and once all of them have.
pub fn seconds_left(done_bytes: u64, total_bytes: u64, elapsed: f64) -> Option<f64> {
    if done_bytes == 0 || done_bytes >= total_bytes || elapsed <= 0.0 {
        return None;
    }
    let rate = done_bytes as f64 / elapsed;
    Some((total_bytes - done_bytes) as f64 / rate)
}

/// A span of seconds the way a person reads one: `42s`, `18m 05s`, or `5h 50m`.
///
/// It rounds to the second, and past an hour to the minute. A long job's estimate
/// is good to the minute at best.
pub fn describe_seconds(seconds: f64) -> String {
    let whole = seconds.max(0.0).round() as u64;
    if whole >= 3600 {
        let minutes = (whole + 30) / 60;
        format!("{}h {:02}m", minutes / 60, minutes % 60)
    } else if whole >= 60 {
        format!("{}m {:02}s", whole / 60, whole % 60)
    } else {
        format!("{whole}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The time left is what remains at the rate so far, and there is none to
    /// give before a byte has moved, or after the last one.
    #[test]
    fn the_time_left_is_the_rest_at_the_rate_so_far() {
        assert_eq!(seconds_left(100, 400, 10.0), Some(30.0));
        assert_eq!(seconds_left(0, 400, 10.0), None);
        assert_eq!(seconds_left(400, 400, 10.0), None);
        assert_eq!(seconds_left(100, 400, 0.0), None);
    }

    /// Seconds under a minute, minutes and seconds under an hour, and hours and
    /// minutes past one, the minutes rounded.
    #[test]
    fn a_span_reads_in_the_units_a_person_uses() {
        assert_eq!(describe_seconds(42.4), "42s");
        assert_eq!(describe_seconds(92.5), "1m 33s");
        assert_eq!(describe_seconds(1085.0), "18m 05s");
        assert_eq!(describe_seconds(21_475.0), "5h 58m");
        assert_eq!(describe_seconds(3599.6), "1h 00m");
        assert_eq!(describe_seconds(-3.0), "0s");
    }

    /// A wait somebody canceled ends at its next slice, so a container that names a
    /// delay of weeks does not hold the job.
    #[test]
    fn a_wait_ends_once_it_is_canceled() {
        let cancel = Cancel::new();
        cancel.cancel();
        let outcome = pollster::block_on(settle_unless(u32::MAX, &cancel));
        assert!(
            matches!(outcome, Err(crate::Error::Canceled)),
            "{outcome:?}"
        );
        assert!(
            pollster::block_on(settle_unless(0, &cancel)).is_ok(),
            "nothing to wait for"
        );
    }

    #[test]
    fn clones_share_one_flag() {
        let held_by_caller = Cancel::new();
        let held_by_verb = held_by_caller.clone();
        assert!(!held_by_verb.is_canceled());
        held_by_caller.cancel();
        assert!(held_by_verb.is_canceled());
    }
}
