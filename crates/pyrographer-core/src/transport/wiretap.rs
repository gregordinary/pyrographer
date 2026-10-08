//! A serial line that reports every byte crossing it.
//!
//! [`Wiretap`] wraps any [`Serial`] and reports each read, each write and each
//! change of rate to a sink, as a [`Wire`]. A front-end stamps each event and
//! writes it out with [`codec::wire::render`](crate::codec::wire::render), and that
//! is the wire log. It is how a protocol is watched from the outside: what
//! pyrographer sent, and what came back, in order.
//!
//! The adapter is portable, so the browser's line can be tapped as the native one
//! is, and so can a scripted line in a test.

use std::time::Duration;

use super::Serial;
use crate::Result;
use crate::codec::wire::Wire;

/// Where a [`Wiretap`] reports what crossed the line.
///
/// It is a plain closure, the same idiom as
/// [`ProgressSink`](crate::progress::ProgressSink).
pub type WireSink<'a> = &'a mut dyn FnMut(Wire<'_>);

/// A serial line that reports every byte crossing it.
///
/// A write is reported once it has gone out, so a failed write is not logged as
/// sent. A read is reported with the bytes it brought, and a read that timed out
/// brought none and is not reported. A change of rate is reported once it has
/// taken effect.
pub struct Wiretap<'a, S> {
    line: S,
    sink: WireSink<'a>,
}

impl<'a, S> Wiretap<'a, S> {
    /// Tap `line`, reporting to `sink`.
    pub fn new(line: S, sink: WireSink<'a>) -> Self {
        Self { line, sink }
    }

    /// Give the line back, untapped.
    pub fn into_inner(self) -> S {
        self.line
    }
}

impl<S: Serial> Serial for Wiretap<'_, S> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.line.read(buf).await?;
        (self.sink)(Wire::Received(&buf[..n]));
        Ok(n)
    }

    async fn read_within(&mut self, buf: &mut [u8], deadline: Duration) -> Result<usize> {
        let n = self.line.read_within(buf, deadline).await?;
        (self.sink)(Wire::Received(&buf[..n]));
        Ok(n)
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.line.write_all(data).await?;
        (self.sink)(Wire::Sent(data));
        Ok(())
    }

    async fn set_baud(&mut self, baud: u32) -> Result<()> {
        self.line.set_baud(baud).await?;
        (self.sink)(Wire::Rate(baud));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedSerial, SerialStep};

    /// What a tapped line reported, in order, as owned values.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Sent(Vec<u8>),
        Received(Vec<u8>),
        Rate(u32),
    }

    /// The tap records exactly what the exchange carried, in both directions and
    /// in order, including a read the script split across two calls.
    #[test]
    fn the_tap_records_exactly_what_crossed_the_line() {
        let line = ScriptedSerial::new(vec![
            SerialStep::ExpectTx(b"\x03".to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::Timeout,
            SerialStep::SetBaud(921_600),
            SerialStep::ExpectTx(b"loady\r".to_vec()),
        ]);
        let mut seen = Vec::new();
        let mut sink = |wire: Wire<'_>| {
            seen.push(match wire {
                Wire::Sent(bytes) => Seen::Sent(bytes.to_vec()),
                Wire::Received(bytes) => Seen::Received(bytes.to_vec()),
                Wire::Rate(baud) => Seen::Rate(baud),
            })
        };
        let mut tap = Wiretap::new(line, &mut sink);
        pollster::block_on(async {
            tap.write_all(b"\x03").await?;
            let mut buf = [0u8; 8];
            let first = tap.read(&mut buf).await?;
            assert_eq!(first, 8);
            let mut rest = [0u8; 16];
            tap.read(&mut rest).await?;
            assert!(tap.read(&mut rest).await.is_err(), "the timeout");
            tap.set_baud(921_600).await?;
            tap.write_all(b"loady\r").await
        })
        .expect("the exchange follows the script");
        tap.into_inner().assert_drained();

        assert_eq!(
            seen,
            vec![
                Seen::Sent(b"\x03".to_vec()),
                Seen::Received(b"<INTERRU".to_vec()),
                Seen::Received(b"PT>\r\n=> ".to_vec()),
                Seen::Rate(921_600),
                Seen::Sent(b"loady\r".to_vec()),
            ]
        );
    }
}
