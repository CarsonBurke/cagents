//! Taking a port of this computer's loopback.

#[cfg(target_os = "linux")]
use std::{
    fs,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};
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

/// Whether the server that has `port` here is another process of this program,
/// which for a window is another window. False where that can't be told, as on
/// macOS and for another user's process.
#[must_use]
pub fn held_by_this_program(port: u16) -> bool {
    #[cfg(target_os = "linux")]
    {
        held_by_program_of(Path::new("/proc"), std::process::id(), port)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = port;
        false
    }
}

/// [`held_by_this_program`] for process `this` of `proc_root`. Programs are
/// told apart by their file's name, since an update leaves windows of the
/// earlier version running.
#[cfg(target_os = "linux")]
fn held_by_program_of(proc_root: &Path, this: u32, port: u16) -> bool {
    let sockets: Vec<PathBuf> = ["net/tcp", "net/tcp6"]
        .into_iter()
        .filter_map(|table| fs::read_to_string(proc_root.join(table)).ok())
        .flat_map(|table| listening_sockets(&table, port))
        .map(|inode| PathBuf::from(format!("socket:[{inode}]")))
        .collect();
    if sockets.is_empty() {
        return false;
    }
    let program = |pid: u32| {
        let file = fs::read_link(proc_root.join(format!("{pid}/exe"))).ok()?;
        let name = file.file_name()?.as_bytes();
        Some(name.strip_suffix(b" (deleted)").unwrap_or(name).to_owned())
    };
    let Some(own) = program(this) else {
        return false;
    };
    let Ok(processes) = fs::read_dir(proc_root) else {
        return false;
    };
    processes
        .flatten()
        .filter_map(|process| process.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pid != this && program(pid).as_ref() == Some(&own))
        .filter_map(|pid| fs::read_dir(proc_root.join(format!("{pid}/fd"))).ok())
        .flat_map(Iterator::flatten)
        .any(|open| fs::read_link(open.path()).is_ok_and(|file| sockets.contains(&file)))
}

/// The inodes of the sockets that listen on `port`, in a `/proc/net/tcp`.
#[cfg(target_os = "linux")]
fn listening_sockets(table: &str, port: u16) -> Vec<u64> {
    /// `TCP_LISTEN`, as the table writes it.
    const LISTEN: &str = "0A";
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (_, local) = fields.get(1)?.rsplit_once(':')?;
            let listens = *fields.get(3)? == LISTEN && u16::from_str_radix(local, 16) == Ok(port);
            listens.then(|| fields.get(9)?.parse().ok()).flatten()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One table row: `state` of a socket on `port`, and its inode.
    #[cfg(target_os = "linux")]
    fn row(port: u16, state: &str, inode: u64) -> String {
        format!(
            "   0: 0100007F:{port:04X} 00000000:0000 {state} 00000000:00000000 00:00000000 \
             00000000  1000        0 {inode} 1 0000000000000000 100 0 0 10 0\n"
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_port_is_another_windows_only_when_that_program_listens_on_it() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::create_dir(root.join("net")).unwrap();
        let table = |name: &str, rows: &[String]| {
            let text = format!("  sl  local_address rem_address   st\n{}", rows.concat());
            fs::write(root.join("net").join(name), text).unwrap();
        };
        // Port 8086 of this window, 8087 of another program, 8085 and 8088 of
        // a window whose version was replaced, which only connects from 8089.
        table(
            "tcp",
            &[
                row(8085, "0A", 11),
                row(8086, "0A", 12),
                row(8087, "0A", 13),
                row(8089, "01", 15),
            ],
        );
        table("tcp6", &[row(8088, "0A", 14)]);
        for (pid, program, inodes) in [
            (40, "/opt/cagents/2/bin/cagents-ui", &[12][..]),
            (
                41,
                "/opt/cagents/1/bin/cagents-ui (deleted)",
                &[11, 14, 15][..],
            ),
            (42, "/usr/bin/python3", &[13][..]),
        ] {
            let process = root.join(pid.to_string());
            fs::create_dir_all(process.join("fd")).unwrap();
            symlink(program, process.join("exe")).unwrap();
            symlink("/dev/null", process.join("fd/0")).unwrap();
            for inode in inodes {
                let open = process.join(format!("fd/{inode}"));
                symlink(format!("socket:[{inode}]"), open).unwrap();
            }
        }

        let held = [8085, 8086, 8087, 8088, 8089, 8090]
            .map(|port| (port, held_by_program_of(root, 40, port)));
        assert_eq!(
            held,
            [
                (8085, true),
                (8086, false),
                (8087, false),
                (8088, true),
                (8089, false),
                (8090, false),
            ]
        );
    }

    /// The kernel's own table reads as the fixture's does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_listening_socket_is_found_in_the_kernels_table() {
        use std::os::fd::AsRawFd;

        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let table = fs::read_to_string("/proc/net/tcp").unwrap();
        let open = fs::read_link(format!("/proc/self/fd/{}", server.as_raw_fd())).unwrap();
        let found: Vec<PathBuf> = listening_sockets(&table, port)
            .into_iter()
            .map(|inode| PathBuf::from(format!("socket:[{inode}]")))
            .collect();
        assert_eq!(found, [open]);
        assert!(!held_by_this_program(port), "this process is no other one");
    }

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
