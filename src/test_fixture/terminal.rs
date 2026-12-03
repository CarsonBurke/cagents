//! Terminal socket and host proof fixtures shared with the attachment client.

use std::{
    io,
    os::unix::net::{UnixListener, UnixStream},
    thread,
    time::{Duration, Instant},
};

use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof};

pub fn proof(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

pub fn accept_connection(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match crate::descriptor::accept(listener) {
            Ok((stream, _)) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return stream;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client did not connect");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("could not accept client: {error}"),
        }
    }
}
