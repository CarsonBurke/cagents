//! Taking a port of this computer's loopback.

use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
};

use socket2::{Domain, Socket, Type};

/// Listens on `address`, one of the loopback's, unless a server here has its
/// port, on that address or on all of them.
///
/// The standard library binds with `SO_REUSEADDR`. Linux still refuses a port
/// that a server has on every address. macOS gives its loopback address away,
/// and with it everyone who opens that server on this computer.
pub fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    if cfg!(target_os = "macos") && taken_on_every_address(address.port()) {
        return Err(io::ErrorKind::AddrInUse.into());
    }
    TcpListener::bind(address)
}

/// Whether a server here has `port` on every address, asked without contact
/// with it. With `SO_REUSEADDR`, macOS refuses only the very address another
/// of this user's sockets has, so neither a server of theirs on one address
/// nor the connections a stopped one left behind count. Another user's do,
/// which only moves on to another port. The socket never listens, so nobody
/// can connect to it meanwhile.
fn taken_on_every_address(port: u16) -> bool {
    let bind = |address: SocketAddr| {
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
        socket.set_reuse_address(true)?;
        if address.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.bind(&address.into())
    };
    [
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
    ]
    .into_iter()
    // Any other error, such as no IPv6 here, says nothing of a server.
    .any(|address| bind(address).is_err_and(|error| error.kind() == io::ErrorKind::AddrInUse))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_on_every_address_keeps_its_port() {
        let four = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = four.local_addr().unwrap().port();
        assert!(taken_on_every_address(port));
        let refused = listen((Ipv4Addr::LOCALHOST, port).into()).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AddrInUse);

        // Many development servers take IPv6's, which stands for both. With
        // IPv6 off, that can still be bound while its loopback can't.
        if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let six = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
        let port = six.local_addr().unwrap().port();
        assert!(taken_on_every_address(port));
        let refused = listen((Ipv6Addr::LOCALHOST, port).into()).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AddrInUse);
    }

    /// Linux refuses every address of a port that has a listener on one.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_server_on_one_address_or_one_that_stopped_is_not_on_every_address() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = server.local_addr().unwrap();
        assert!(!taken_on_every_address(address.port()));

        // The side that closes first keeps the port in TIME_WAIT.
        let client = std::net::TcpStream::connect(address).unwrap();
        drop(server.accept().unwrap());
        drop(client);
        drop(server);
        assert!(!taken_on_every_address(address.port()));
    }

    #[test]
    fn any_free_port_is_given() {
        let listener = listen((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        assert_ne!(listener.local_addr().unwrap().port(), 0);
    }
}
