//! The native datagram seam, over std's `UdpSocket`.
//!
//! It needs nothing beyond the standard library: no bindings, no `unsafe`, and no
//! socket option std does not set. What TFTP needs from it is measured on Linux,
//! and [`tftp`](crate::tftp) is built to need nothing more:
//!
//! - An unconnected socket never reports an ICMP port-unreachable.
//! - A connected socket reports one once, on its next call. A send that reports it
//!   did not transmit, and the socket stays usable.
//! - A datagram that arrived before `connect` is still delivered after it.
//! - A zero-length datagram is a read of zero bytes.
//!
//! On Windows, std leaves `SIO_UDP_CONNRESET` on, so any socket that sent the
//! datagram that provoked an ICMP port-unreachable reports it, connected or not.
//! A server's listener sends nothing, so it never does. **\[UNVERIFIED\]** on
//! Windows.
//!
//! **This transport blocks the thread it is driven on**, as the serial transport
//! does. A receive has a wall-clock deadline, which std enforces with a read
//! timeout on the socket. The methods are `async` because the seam is async, and
//! blocking costs nothing under `pollster`.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use super::{Datagram, DatagramSocket, bind_refusal, datagram_error};
use crate::{Error, Result};

/// The native network: sockets bound through std's `UdpSocket`.
///
/// It holds nothing. Each [`bind`](Datagram::bind) asks the operating system for
/// a socket of its own.
#[derive(Debug, Default, Clone, Copy)]
pub struct UdpTransport;

impl UdpTransport {
    /// The native network.
    pub fn new() -> Self {
        Self
    }
}

impl Datagram for UdpTransport {
    type Socket = UdpEndpoint;

    async fn bind(&mut self, local: SocketAddr) -> Result<UdpEndpoint> {
        let socket = UdpSocket::bind(local)
            .map_err(|err| bind_refusal(err.kind(), &err.to_string(), local))?;
        Ok(UdpEndpoint {
            socket,
            connected: None,
            last_sent: None,
            deadline: None,
        })
    }
}

/// One socket [`UdpTransport`] bound.
#[derive(Debug)]
pub struct UdpEndpoint {
    socket: UdpSocket,
    /// The peer `connect` named, which an error is reported against.
    connected: Option<SocketAddr>,
    /// Where the last datagram went, which an error on an unconnected socket is
    /// reported against.
    last_sent: Option<SocketAddr>,
    /// The read timeout the socket holds, so a receive at the same deadline as the
    /// last one sets nothing.
    deadline: Option<Duration>,
}

impl UdpEndpoint {
    /// The address an error on this socket names.
    fn peer(&self) -> Option<SocketAddr> {
        self.connected.or(self.last_sent)
    }

    fn error(&self, err: &io::Error) -> Error {
        datagram_error(err.kind(), &err.to_string(), self.peer())
    }

    /// Check that a send carried the whole datagram, as a UDP send does or fails.
    fn whole(sent: usize, datagram: &[u8]) -> Result<()> {
        if sent == datagram.len() {
            Ok(())
        } else {
            Err(Error::Network(format!(
                "a UDP send carried {sent} of a {}-byte datagram",
                datagram.len()
            )))
        }
    }
}

impl DatagramSocket for UdpEndpoint {
    async fn send_to(&mut self, datagram: &[u8], peer: SocketAddr) -> Result<()> {
        self.last_sent = Some(peer);
        let sent = self
            .socket
            .send_to(datagram, peer)
            .map_err(|err| self.error(&err))?;
        Self::whole(sent, datagram)
    }

    async fn send(&mut self, datagram: &[u8]) -> Result<()> {
        if self.connected.is_none() {
            return Err(Error::InvalidRequest(
                "a send with no address needs a socket connected to its peer".to_string(),
            ));
        }
        let sent = self.socket.send(datagram).map_err(|err| self.error(&err))?;
        Self::whole(sent, datagram)
    }

    async fn recv_from_within(
        &mut self,
        buf: &mut [u8],
        deadline: Duration,
    ) -> Result<(usize, SocketAddr)> {
        // std refuses a zero timeout, which would mean "wait forever" to the system.
        let deadline = deadline.max(Duration::from_millis(1));
        if self.deadline != Some(deadline) {
            self.socket
                .set_read_timeout(Some(deadline))
                .map_err(|err| self.error(&err))?;
            self.deadline = Some(deadline);
        }
        match self.socket.recv_from(buf) {
            Ok(received) => Ok(received),
            // Unix reports a passed deadline as `WouldBlock`, and Windows as
            // `TimedOut`.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Err(Error::Timeout {
                    what: "a UDP datagram",
                    waited: deadline,
                })
            }
            Err(err) => Err(self.error(&err)),
        }
    }

    async fn connect(&mut self, peer: SocketAddr) -> Result<()> {
        self.socket.connect(peer).map_err(|err| match err.kind() {
            io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
                Error::NoRoute(peer.ip())
            }
            _ => Error::Network(format!("cannot connect a UDP socket to {peer}: {err}")),
        })?;
        self.connected = Some(peer);
        Ok(())
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        self.socket
            .local_addr()
            .map_err(|err| Error::Network(format!("cannot read a socket's address: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: &str = "127.0.0.1:0";

    fn bound() -> UdpEndpoint {
        pollster::block_on(UdpTransport.bind(LOOPBACK.parse().unwrap())).expect("loopback binds")
    }

    /// A datagram goes out whole and comes back with its source.
    #[test]
    fn a_datagram_crosses_loopback_with_its_source() {
        let mut a = bound();
        let mut b = bound();
        let to = b.local_addr().unwrap();
        pollster::block_on(async {
            a.send_to(b"\0\x04\0\x01", to).await?;
            let mut buf = [0u8; 16];
            let (n, from) = b.recv_from_within(&mut buf, Duration::from_secs(2)).await?;
            assert_eq!(&buf[..n], b"\0\x04\0\x01");
            assert_eq!(from, a.local_addr()?);
            Ok::<(), Error>(())
        })
        .unwrap();
    }

    /// A zero-length datagram is a datagram of no bytes, not a closed socket.
    #[test]
    fn a_zero_length_datagram_reads_as_zero_bytes() {
        let mut a = bound();
        let mut b = bound();
        let to = b.local_addr().unwrap();
        pollster::block_on(async {
            a.send_to(b"", to).await?;
            let mut buf = [0u8; 16];
            let (n, _) = b.recv_from_within(&mut buf, Duration::from_secs(2)).await?;
            assert_eq!(n, 0);
            Ok::<(), Error>(())
        })
        .unwrap();
    }

    /// A receive with nothing to read waits out its own deadline.
    #[test]
    fn a_receive_with_nothing_to_read_reports_its_deadline() {
        let mut a = bound();
        let mut buf = [0u8; 16];
        let result = pollster::block_on(a.recv_from_within(&mut buf, Duration::from_millis(30)));
        let Err(Error::Timeout { waited, .. }) = result else {
            panic!("an empty socket times out: {result:?}");
        };
        assert_eq!(waited, Duration::from_millis(30));
    }

    /// A send with no peer named needs a connected socket.
    #[test]
    fn a_send_on_an_unconnected_socket_is_refused() {
        let mut a = bound();
        let result = pollster::block_on(a.send(b"x"));
        assert!(
            matches!(result, Err(Error::InvalidRequest(_))),
            "{result:?}"
        );
    }

    /// The port a closed socket held, which nothing listens on afterward. What a
    /// socket says about one is pinned on Linux alone.
    #[cfg(target_os = "linux")]
    fn closed_port() -> SocketAddr {
        bound().local_addr().unwrap()
    }

    /// On Linux, a connected socket reports a closed port once, on its next call,
    /// and stays usable.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connected_socket_reports_a_closed_port_once() {
        let mut a = bound();
        let closed = closed_port();
        pollster::block_on(async {
            a.connect(closed).await?;
            a.send(b"hello").await?;
            let mut buf = [0u8; 16];
            let result = a.recv_from_within(&mut buf, Duration::from_secs(2)).await;
            assert!(
                matches!(result, Err(Error::NotListening(at)) if at == closed),
                "{result:?}"
            );
            let again = a
                .recv_from_within(&mut buf, Duration::from_millis(50))
                .await;
            assert!(matches!(again, Err(Error::Timeout { .. })), "{again:?}");
            Ok::<(), Error>(())
        })
        .unwrap();
    }

    /// On Linux, an unconnected socket never reports one: it hears silence.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unconnected_socket_hears_silence_from_a_closed_port() {
        let mut a = bound();
        let closed = closed_port();
        pollster::block_on(async {
            a.send_to(b"hello", closed).await?;
            let mut buf = [0u8; 16];
            let result = a
                .recv_from_within(&mut buf, Duration::from_millis(200))
                .await;
            assert!(matches!(result, Err(Error::Timeout { .. })), "{result:?}");
            Ok::<(), Error>(())
        })
        .unwrap();
    }

    /// `connect` answers which local address faces a peer, sending nothing.
    #[test]
    fn connect_names_the_local_address_that_faces_a_peer() {
        let mut a = pollster::block_on(UdpTransport.bind("0.0.0.0:0".parse().unwrap())).unwrap();
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        pollster::block_on(a.connect(peer)).unwrap();
        assert_eq!(a.local_addr().unwrap().ip(), peer.ip());
    }

    /// Binding an address this machine does not carry is a value naming it.
    #[cfg(target_os = "linux")]
    #[test]
    fn binding_an_address_this_machine_lacks_names_the_address() {
        // TEST-NET-1, which RFC 5737 reserves for documentation.
        let result = pollster::block_on(UdpTransport.bind("192.0.2.1:0".parse().unwrap()));
        assert!(
            matches!(&result, Err(Error::AddressMissing(ip)) if ip.to_string() == "192.0.2.1"),
            "{result:?}"
        );
    }

    /// Binding a port another socket holds is a value naming the port.
    #[cfg(target_os = "linux")]
    #[test]
    fn binding_a_port_in_use_names_the_port() {
        let held = bound();
        let at = held.local_addr().unwrap();
        let result = pollster::block_on(UdpTransport.bind(at));
        assert!(
            matches!(result, Err(Error::PortInUse(p)) if p == at),
            "{result:?}"
        );
    }

    /// A refusal for privilege reads as the privileged port, whichever system said
    /// it. Whether this machine lets this test bind port 69 depends on who runs it,
    /// so the reading is tested and the bind is not.
    #[test]
    fn a_refusal_for_privilege_is_the_privileged_port() {
        let at: SocketAddr = "0.0.0.0:69".parse().unwrap();
        assert!(matches!(
            bind_refusal(io::ErrorKind::PermissionDenied, "denied", at),
            Error::PrivilegedPort(p) if p == at
        ));
        let peer: SocketAddr = "192.168.1.1:69".parse().unwrap();
        assert!(matches!(
            datagram_error(io::ErrorKind::ConnectionReset, "reset", Some(peer)),
            Error::NotListening(p) if p == peer
        ));
        assert!(matches!(
            datagram_error(io::ErrorKind::ConnectionRefused, "refused", Some(peer)),
            Error::NotListening(p) if p == peer
        ));
    }
}
