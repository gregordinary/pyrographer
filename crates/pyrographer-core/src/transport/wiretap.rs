//! A serial line or a USB device that reports every byte crossing it.
//!
//! [`Wiretap`] wraps any [`Serial`] and reports to a sink what the host did with
//! it, as a [`Wire`]. That is each read and write, each change of rate, each
//! control line it set, and each break. It wraps any [`Transport`] too, and
//! reports each bulk read and bulk write. A front-end stamps each event and writes
//! it out with [`codec::wire::render`](crate::codec::wire::render), and that is the
//! wire log. It is how a protocol is watched from the outside: what pyrographer
//! sent, and what came back, in order.
//!
//! The adapter is portable. The browser's line and device can be tapped as the
//! native ones are, and so can a scripted one in a test.

use std::time::Duration;

use super::{Control, Serial, Signal, Transport};
use crate::Result;
use crate::codec::wire::Wire;

/// Where a [`Wiretap`] reports what crossed the line.
///
/// It is a plain closure, the same idiom as
/// [`ProgressSink`](crate::progress::ProgressSink).
pub type WireSink<'a> = &'a mut dyn FnMut(Wire<'_>);

/// A serial line or a USB device that reports every byte crossing it.
///
/// A write is reported once it has gone out, so a failed write is not logged as
/// sent. A read is reported with the bytes it brought, and a read that timed out
/// brought none and is not reported. A change of rate, a control line and a break
/// are each reported once they have taken effect.
///
/// Over a [`Transport`], the bulk pipe is what is reported. Control transfers and
/// the selection of an alt-setting pass through to the device unreported. A
/// [`Wire`] has no way to show a SETUP packet, and the protocols watched this way
/// speak over the bulk pipe. A zero-length packet a transport adds to mark the end
/// of a write is beneath this seam, and is not reported either.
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

    async fn set_signal(&mut self, signal: Signal, asserted: bool) -> Result<()> {
        self.line.set_signal(signal, asserted).await?;
        (self.sink)(Wire::Signal(signal, asserted));
        Ok(())
    }

    async fn send_break(&mut self, hold: Duration) -> Result<()> {
        self.line.send_break(hold).await?;
        (self.sink)(Wire::Break(hold));
        Ok(())
    }

    fn baud(&self) -> Option<u32> {
        self.line.baud()
    }
}

/// A tapped transport's agent line and network are the untapped ones. A wire log
/// taps the transport it is handed, and a serial agent's line and network are
/// opened apart from it.
impl<T: Transport> Transport for Wiretap<'_, T> {
    type Line = T::Line;
    type Net = T::Net;

    async fn control_within(&mut self, req: Control<'_>, deadline: Duration) -> Result<Vec<u8>> {
        self.line.control_within(req, deadline).await
    }

    async fn write_bulk(&mut self, data: &[u8]) -> Result<()> {
        self.line.write_bulk(data).await?;
        (self.sink)(Wire::Sent(data));
        Ok(())
    }

    async fn read_bulk_within(&mut self, len: usize, deadline: Duration) -> Result<Vec<u8>> {
        let bytes = self.line.read_bulk_within(len, deadline).await?;
        (self.sink)(Wire::Received(&bytes));
        Ok(bytes)
    }

    fn serial_number(&self) -> Option<&str> {
        self.line.serial_number()
    }

    // Forwarded rather than left to the default, because the browser's transport
    // replaces the default request with a call of its own.
    async fn select_alt_setting(&mut self, interface: u16, alt: u8) -> Result<()> {
        self.line.select_alt_setting(interface, alt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedSerial, ScriptedTransport, SerialStep, Step};

    /// What a tapped line reported, in order, as owned values.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Sent(Vec<u8>),
        Received(Vec<u8>),
        Rate(u32),
        Signal(Signal, bool),
        Break(Duration),
    }

    impl From<Wire<'_>> for Seen {
        fn from(wire: Wire<'_>) -> Self {
            match wire {
                Wire::Sent(bytes) => Seen::Sent(bytes.to_vec()),
                Wire::Received(bytes) => Seen::Received(bytes.to_vec()),
                Wire::Rate(baud) => Seen::Rate(baud),
                Wire::Signal(signal, asserted) => Seen::Signal(signal, asserted),
                Wire::Break(hold) => Seen::Break(hold),
            }
        }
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
            SerialStep::Signal(Signal::Dtr, false),
            SerialStep::Break(Duration::from_millis(250)),
        ]);
        let mut seen = Vec::new();
        let mut sink = |wire: Wire<'_>| seen.push(Seen::from(wire));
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
            tap.write_all(b"loady\r").await?;
            tap.set_signal(Signal::Dtr, false).await?;
            tap.send_break(Duration::from_millis(250)).await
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
                Seen::Signal(Signal::Dtr, false),
                Seen::Break(Duration::from_millis(250)),
            ]
        );
    }

    /// Over a USB device, the tap records the bulk pipe in both directions and in
    /// order, and passes control transfers through unrecorded.
    #[test]
    fn the_tap_records_the_bulk_pipe_of_a_usb_device() {
        let device = ScriptedTransport::new(vec![
            Step::ExpectWrite(b"getvar:product".to_vec()),
            Step::Reply(b"OKAYhammerhead".to_vec()),
            Step::ExpectControlIn {
                request_type: 0x80,
                request: 0x06,
                value: 0x0200,
                index: 0,
                length: 9,
                reply: vec![9, 2, 0, 0, 1, 1, 0, 0x80, 0x32],
            },
        ]);
        let mut seen = Vec::new();
        let mut sink = |wire: Wire<'_>| seen.push(Seen::from(wire));
        let mut tap = Wiretap::new(device, &mut sink);
        pollster::block_on(async {
            tap.write_bulk(b"getvar:product").await?;
            tap.read_bulk(256).await?;
            tap.control(Control::In {
                request_type: 0x80,
                request: 0x06,
                value: 0x0200,
                index: 0,
                length: 9,
            })
            .await
        })
        .expect("the exchange follows the script");
        tap.into_inner().assert_drained();

        assert_eq!(
            seen,
            vec![
                Seen::Sent(b"getvar:product".to_vec()),
                Seen::Received(b"OKAYhammerhead".to_vec()),
            ]
        );
    }
}
