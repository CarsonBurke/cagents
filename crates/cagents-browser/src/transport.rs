//! One end of a window's socket to the host: JSON datagrams with descriptors.

use std::{
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType,
};
use serde::{Serialize, de::DeserializeOwned};

use crate::protocol::{MAX_FDS, MAX_MESSAGE};

/// A `SOCK_SEQPACKET` socket: each send is one message, delivered whole or
/// not at all, and the peer closing it reads as the end of the stream.
#[derive(Debug)]
pub struct Channel {
    socket: OwnedFd,
}

/// A message with the descriptors that came with it, which close when
/// dropped.
#[derive(Debug)]
pub struct Received<T> {
    pub message: T,
    pub fds: Vec<OwnedFd>,
}

impl Channel {
    /// A connected pair whose descriptors close on exec. The UI clears that
    /// flag only on the host's end, in the child it starts.
    pub fn pair() -> io::Result<(Self, Self)> {
        let (one, other) = rustix::net::socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        Ok((Self { socket: one }, Self { socket: other }))
    }

    pub fn from_fd(socket: OwnedFd) -> Self {
        Self { socket }
    }

    /// The host's end of the pair, inherited from the UI as descriptor
    /// `number`. Anything but an open Unix `SOCK_SEQPACKET` socket above the
    /// standard streams is refused and left as it is, not owned.
    ///
    /// # Safety
    ///
    /// If `number` is an open Unix `SOCK_SEQPACKET` socket, nothing else in
    /// the process may own it. If it is open at all, it must stay open for
    /// the call.
    #[cfg(feature = "engine")]
    pub unsafe fn inherited(number: std::os::fd::RawFd) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        let refuse = |why: &str| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("descriptor {number} {why}"),
            )
        };
        if (0..=2).contains(&number) {
            return Err(refuse("is a standard stream"));
        }
        // SAFETY: F_GETFD only reads the descriptor table.
        if unsafe { libc::fcntl(number, libc::F_GETFD) } == -1 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!("descriptor {number}: {error}"),
            ));
        }
        // SAFETY: open, as fcntl just showed, and borrowed only here.
        let socket = unsafe { BorrowedFd::borrow_raw(number) };
        let not_ours = || refuse("is not a Unix SOCK_SEQPACKET socket");
        let kind = rustix::net::sockopt::socket_type(socket).map_err(|_| not_ours())?;
        let domain = rustix::net::sockopt::socket_domain(socket).map_err(|_| not_ours())?;
        if kind != SocketType::SEQPACKET || domain != AddressFamily::UNIX {
            return Err(not_ours());
        }
        // SAFETY: an open socket that, as the caller promises, nothing else
        // owns.
        Ok(Self::from_fd(unsafe { OwnedFd::from_raw_fd(number) }))
    }

    /// Sends one message, waiting while the socket's buffer is full.
    pub fn send<T: Serialize>(&self, message: &T, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        self.send_with(message, fds, SendFlags::NOSIGNAL)
    }

    /// Sends one message, or fails with [`io::ErrorKind::WouldBlock`] rather
    /// than wait for room.
    pub fn try_send<T: Serialize>(&self, message: &T, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        self.send_with(message, fds, SendFlags::NOSIGNAL | SendFlags::DONTWAIT)
    }

    fn send_with<T: Serialize>(
        &self,
        message: &T,
        fds: &[BorrowedFd<'_>],
        flags: SendFlags,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec(message).map_err(io::Error::other)?;
        if bytes.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a {} byte message exceeds {MAX_MESSAGE} bytes", bytes.len()),
            ));
        }
        if fds.len() > MAX_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} descriptors exceed {MAX_FDS}", fds.len()),
            ));
        }
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::Error::other(
                "descriptors do not fit the control buffer",
            ));
        }
        let sent =
            rustix::net::sendmsg(&self.socket, &[IoSlice::new(&bytes)], &mut control, flags)?;
        if sent != bytes.len() {
            return Err(io::Error::other("a datagram was sent in part"));
        }
        Ok(())
    }

    /// Receives one message, waiting for it. `None` means the peer closed its
    /// end.
    pub fn recv<T: DeserializeOwned>(&self) -> io::Result<Option<Received<T>>> {
        self.recv_with(RecvFlags::CMSG_CLOEXEC)
    }

    /// Receives one message if one is queued, failing with
    /// [`io::ErrorKind::WouldBlock`] otherwise.
    pub fn try_recv<T: DeserializeOwned>(&self) -> io::Result<Option<Received<T>>> {
        self.recv_with(RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT)
    }

    fn recv_with<T: DeserializeOwned>(&self, flags: RecvFlags) -> io::Result<Option<Received<T>>> {
        let mut bytes = vec![0; MAX_MESSAGE];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        // A peer that closed with messages of ours unread is reported once,
        // ahead of the messages it sent before that: read on for them.
        let mut reset = false;
        let received = loop {
            match rustix::net::recvmsg(
                &self.socket,
                &mut [IoSliceMut::new(&mut bytes)],
                &mut control,
                flags,
            ) {
                Err(rustix::io::Errno::INTR) => {}
                Err(rustix::io::Errno::CONNRESET) if !reset => reset = true,
                result => break result?,
            }
        };
        // Take ownership of every descriptor first, so each closes whatever
        // becomes of the message.
        let mut fds = Vec::new();
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = message {
                fds.extend(rights);
            }
        }
        if received.bytes == 0 && fds.is_empty() {
            return Ok(None);
        }
        if received
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a message or its descriptors were truncated",
            ));
        }
        let message = serde_json::from_slice(&bytes[..received.bytes])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Some(Received { message, fds }))
    }

    /// Stops both directions, which wakes a thread blocked receiving on this
    /// end and reads as closed at the other.
    pub fn shutdown(&self) -> io::Result<()> {
        Ok(rustix::net::shutdown(
            &self.socket,
            rustix::net::Shutdown::Both,
        )?)
    }
}

impl AsFd for Channel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl From<Channel> for OwnedFd {
    fn from(channel: Channel) -> Self {
        channel.socket
    }
}

/// `fd`, moved to a descriptor number of 10 or more, still close-on-exec, so
/// it stays clear of the standard streams and the DevTools pipe (3 and 4).
pub fn above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    Ok(rustix::io::fcntl_dupfd_cloexec(&fd, 10)?)
}

/// Text too long for a message, in a memfd sealed against change, to attach
/// to one.
pub fn sealed_text(text: &str) -> io::Result<OwnedFd> {
    sealed_bytes("cagents-browser-text", text.as_bytes())
}

/// Bytes too long for a message, in a memfd named `name` and sealed against
/// change, to attach to one.
pub fn sealed_bytes(name: &str, bytes: &[u8]) -> io::Result<OwnedFd> {
    use rustix::fs::{MemfdFlags, SealFlags};
    let fd = rustix::fs::memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    let mut written = 0;
    while written < bytes.len() {
        written += rustix::io::pwrite(&fd, &bytes[written..], written as u64)?;
    }
    rustix::fs::fcntl_add_seals(
        &fd,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(fd)
}

/// A memfd of `len` zeroed bytes for a frame buffer in shared memory,
/// sealed against resizing, so the compositor that maps it can rely on its
/// length while the host keeps writing frames into it.
pub fn frame_memory(len: u64) -> io::Result<OwnedFd> {
    use rustix::fs::{MemfdFlags, SealFlags};
    let fd = rustix::fs::memfd_create(
        "cagents-browser-frame",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    rustix::fs::ftruncate(&fd, len)?;
    rustix::fs::fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
    Ok(fd)
}

/// Whether `fd` is memory of at least `len` bytes that can't shrink, as
/// [`frame_memory`] makes: a compositor that maps it faults past its end,
/// and ends the connection of whoever shared it.
pub fn holds_frame(fd: &OwnedFd, len: u64) -> io::Result<bool> {
    let seals = rustix::fs::fcntl_get_seals(fd)?;
    let size = rustix::fs::fstat(fd)?.st_size;
    Ok(seals.contains(rustix::fs::SealFlags::SHRINK)
        && u64::try_from(size).is_ok_and(|size| size >= len))
}

/// The text of an attached memfd, refused when it is longer than `max`
/// bytes or isn't UTF-8.
pub fn attached_text(fd: &OwnedFd, max: usize) -> io::Result<String> {
    String::from_utf8(attached_bytes(fd, max)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// The bytes of an attached memfd, refused when there are more than `max`.
pub fn attached_bytes(fd: &OwnedFd, max: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = rustix::io::pread(fd, &mut chunk, bytes.len() as u64)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the attachment is over {max} bytes"),
            ));
        }
    }
    Ok(bytes)
}

/// The bytes of an attached memfd that holds secrets, refused when there are
/// more than `max` or it isn't sealed against change. Read into a buffer
/// sized once from the sealed length, so no copy is left behind, and zeroed
/// when dropped.
pub fn attached_secret(fd: &OwnedFd, max: usize) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
    use rustix::fs::SealFlags;

    let sealed = SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE;
    if !rustix::fs::fcntl_get_seals(fd)?.contains(sealed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the attachment isn't sealed",
        ));
    }
    let size = usize::try_from(rustix::fs::fstat(fd)?.st_size)
        .ok()
        .filter(|size| *size <= max)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the attachment is over {max} bytes"),
            )
        })?;
    let mut bytes = zeroize::Zeroizing::new(vec![0; size]);
    let mut read = 0;
    while read < size {
        match rustix::io::pread(fd, &mut bytes[read..], read as u64)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            more => read += more,
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io::Read, io::Seek, io::Write};

    use super::*;
    use crate::protocol::{Event, PaneId, Request};

    #[cfg(feature = "engine")]
    #[test]
    fn only_an_open_seqpacket_socket_is_inherited() {
        use std::os::fd::{AsRawFd, IntoRawFd};

        let (ui, host) = Channel::pair().unwrap();
        let number = OwnedFd::from(host).into_raw_fd();
        // SAFETY: the number was just released by its only owner.
        let host = unsafe { Channel::inherited(number) }.unwrap();
        ui.send(&Request::Ping { serial: 1 }, &[]).unwrap();
        assert_eq!(
            host.recv::<Request>().unwrap().unwrap().message,
            Request::Ping { serial: 1 }
        );

        // Each refusal leaves the descriptor open for its owner to close.
        let refused = |fd: &OwnedFd| {
            // SAFETY: not a seqpacket socket, so never owned; `fd` keeps it
            // open and owns it.
            let error = unsafe { Channel::inherited(fd.as_raw_fd()) }.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            assert!(rustix::io::fcntl_getfd(fd).is_ok(), "still open");
        };
        let (reads, _writes) = std::io::pipe().unwrap();
        refused(&OwnedFd::from(reads));
        let (stream, _other) = rustix::net::socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        refused(&stream);

        for stdio in 0..=2 {
            // SAFETY: refused before anything is owned.
            assert!(unsafe { Channel::inherited(stdio) }.is_err());
        }
        // SAFETY: a number above any descriptor limit is never open, so it
        // is refused before anything is owned.
        assert!(unsafe { Channel::inherited(i32::MAX) }.is_err());
    }

    #[test]
    fn what_a_peer_sent_before_closing_on_unread_messages_is_received() {
        let (ui, host) = Channel::pair().unwrap();
        ui.send(&Request::Ping { serial: 1 }, &[]).unwrap();
        let last = Event::Failed {
            pane: None,
            message: "the profile is in use".into(),
        };
        host.send(&last, &[]).unwrap();
        drop(host);
        assert_eq!(ui.recv::<Event>().unwrap().unwrap().message, last);
        assert!(ui.recv::<Event>().unwrap().is_none());
    }

    #[test]
    fn above_stdio_moves_descriptor_past_stdio_and_keeps_cloexec() {
        use std::os::fd::AsRawFd;

        let (ui, host) = Channel::pair().unwrap();
        let moved = above_stdio(host.into()).unwrap();
        assert!(
            moved.as_raw_fd() >= 10,
            "moved descriptor {} must be >= 10",
            moved.as_raw_fd()
        );
        assert!(
            rustix::io::fcntl_getfd(&moved)
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC),
            "moved descriptor must remain close-on-exec"
        );
        let host = Channel::from_fd(moved);
        ui.send(&Request::Ping { serial: 7 }, &[]).unwrap();
        assert_eq!(
            host.recv::<Request>().unwrap().unwrap().message,
            Request::Ping { serial: 7 }
        );
    }

    #[test]
    fn long_text_travels_in_a_sealed_memfd() {
        let text = format!("data:text/plain,{}", "é".repeat(200_000));
        let fd = sealed_text(&text).unwrap();
        assert!(rustix::io::pwrite(&fd, b"x", 0).is_err(), "it is sealed");
        assert_eq!(attached_text(&fd, text.len()).unwrap(), text);
        assert_eq!(
            attached_text(&fd, text.len() - 1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn messages_arrive_whole_with_their_descriptors() {
        let (ui, host) = Channel::pair().unwrap();
        let mut file = tempfile();
        file.write_all(b"plane").unwrap();
        ui.send(&Request::Ping { serial: 3 }, &[file.as_fd()])
            .unwrap();

        let received = host.recv::<Request>().unwrap().unwrap();
        assert_eq!(received.message, Request::Ping { serial: 3 });
        let mut passed = File::from(received.fds.into_iter().next().unwrap());
        passed.rewind().unwrap();
        let mut contents = String::new();
        passed.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "plane");
    }

    #[test]
    fn an_oversized_message_is_refused_and_the_channel_carries_on() {
        let (host, ui) = Channel::pair().unwrap();
        let address = Event::Address {
            pane: PaneId(1),
            url: "a".repeat(MAX_MESSAGE),
        };
        let error = host.send(&address, &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        // Bounded, the same event fits.
        host.send(&address.clone().bounded(), &[]).unwrap();
        host.send(&Event::Pong { serial: 1 }, &[]).unwrap();
        assert!(matches!(
            ui.recv::<Event>().unwrap().unwrap().message,
            Event::Address { .. }
        ));
        assert_eq!(
            ui.recv::<Event>().unwrap().unwrap().message,
            Event::Pong { serial: 1 }
        );
    }

    #[test]
    fn a_closed_peer_reads_as_the_end_and_an_empty_queue_would_block() {
        let (ui, host) = Channel::pair().unwrap();
        let error = host.try_recv::<Event>().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        ui.send(&Event::Closed { pane: PaneId(1) }, &[]).unwrap();
        drop(ui);
        assert!(host.recv::<Event>().unwrap().is_some());
        assert!(host.recv::<Event>().unwrap().is_none());
    }

    #[test]
    fn frame_memory_keeps_its_length_and_only_that_is_accepted() {
        let fd = frame_memory(4096).unwrap();
        assert!(holds_frame(&fd, 4096).unwrap());
        assert!(!holds_frame(&fd, 4097).unwrap(), "longer than it is");
        assert!(rustix::fs::ftruncate(&fd, 16).is_err(), "it can't shrink");
        assert!(
            rustix::io::pwrite(&fd, b"x", 0).is_ok(),
            "frames are written into it"
        );
        // Memory that could shrink under the compositor is refused.
        let loose = tempfile();
        loose.set_len(4096).unwrap();
        assert!(!holds_frame(&OwnedFd::from(loose), 4096).unwrap());
    }

    #[test]
    fn a_message_of_the_wrong_kind_is_invalid_data() {
        let (ui, host) = Channel::pair().unwrap();
        ui.send(&Request::Ping { serial: 1 }, &[]).unwrap();
        let error = host.recv::<Event>().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    fn tempfile() -> File {
        let fd = rustix::fs::memfd_create("cagents-browser-test", rustix::fs::MemfdFlags::CLOEXEC)
            .unwrap();
        File::from(fd)
    }
}
