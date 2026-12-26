//! Wayland's wire format: messages as words, with descriptors beside them.

use std::{
    collections::VecDeque,
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    ptr,
};

use crate::protocol::{Arg, Shape};

/// Identifiers from here on are the server's to give out.
pub const FIRST_SERVER_ID: u32 = 0xff00_0000;

/// One message: words as they are sent, without the two of its header.
#[derive(Debug)]
pub struct Message {
    pub object: u32,
    pub opcode: u16,
    pub words: Vec<u32>,
    pub fds: Vec<OwnedFd>,
}

impl Message {
    pub fn new(object: u32, opcode: u16) -> Self {
        Self {
            object,
            opcode,
            words: Vec::new(),
            fds: Vec::new(),
        }
    }

    pub fn word(mut self, word: u32) -> Self {
        self.words.push(word);
        self
    }

    pub fn words(mut self, words: &[u32]) -> Self {
        self.words.extend_from_slice(words);
        self
    }

    pub fn text(self, text: &str) -> Self {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        self.bytes(&bytes)
    }

    /// An array: its length in bytes, then the bytes, filled up to a word.
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        self.words.push(bytes.len() as u32);
        for chunk in bytes.chunks(4) {
            let mut word = [0; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            self.words.push(u32::from_ne_bytes(word));
        }
        self
    }

    pub fn fd(mut self, fd: OwnedFd) -> Self {
        self.fds.push(fd);
        self
    }

    /// The same message once more, with descriptors of its own.
    pub fn again(&self) -> io::Result<Self> {
        Ok(Self {
            object: self.object,
            opcode: self.opcode,
            words: self.words.clone(),
            fds: self
                .fds
                .iter()
                .map(OwnedFd::try_clone)
                .collect::<Result<_, _>>()?,
        })
    }

    /// Where each argument lies in `words`; None if the message isn't of this shape.
    pub fn places(&self, shape: &Shape) -> Option<Vec<(Arg, usize)>> {
        let mut places = Vec::with_capacity(shape.args.len());
        let mut at = 0;
        for &arg in shape.args {
            places.push((arg, at));
            at += match arg {
                Arg::Fd => 0,
                Arg::Text | Arg::Array => 1 + (*self.words.get(at)? as usize).div_ceil(4),
                // An object whose kind the message says itself.
                Arg::New(None) => {
                    let name = 1 + (*self.words.get(at)? as usize).div_ceil(4);
                    places.last_mut()?.1 = at + name + 1;
                    name + 2
                }
                _ => 1,
            };
        }
        (at == self.words.len()).then_some(places)
    }

    /// The text or array at a place `places` gave, without a text's final zero.
    pub fn read(&self, at: usize) -> Option<Vec<u8>> {
        let length = *self.words.get(at)? as usize;
        let words = self.words.get(at + 1..at + 1 + length.div_ceil(4))?;
        let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
        bytes.truncate(length);
        Some(bytes)
    }

    pub fn read_text(&self, at: usize) -> Option<String> {
        let mut bytes = self.read(at)?;
        bytes.pop();
        String::from_utf8(bytes).ok()
    }
}

/// One end of a Wayland connection. Never blocks.
pub struct Socket {
    stream: UnixStream,
    input: Vec<u8>,
    read: usize,
    input_fds: VecDeque<OwnedFd>,
    output: Vec<u8>,
    sent: usize,
    /// With the place in `output` of the message each belongs to.
    output_fds: VecDeque<(usize, OwnedFd)>,
    ended: bool,
}

/// What libwayland takes with one read.
const FDS_AT_ONCE: usize = 28;
const READ_AT_ONCE: usize = 64 * 1024;

impl Socket {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            input: Vec::new(),
            read: 0,
            input_fds: VecDeque::new(),
            output: Vec::new(),
            sent: 0,
            output_fds: VecDeque::new(),
            ended: false,
        })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Bytes that wait for the other end to read.
    pub fn backlog(&self) -> usize {
        self.output.len() - self.sent
    }

    /// The next message, or None when no complete one is here. `fds` says how many
    /// descriptors the message of an object with a number carries.
    pub fn next(
        &mut self,
        fds: impl FnOnce(u32, u16) -> io::Result<usize>,
    ) -> io::Result<Option<Message>> {
        loop {
            let input = &self.input[self.read..];
            let size = input
                .get(4..8)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
            if let Some(size) = size {
                let (opcode, length) = (size as u16, (size >> 16) as usize);
                if length < 8 || length % 4 != 0 {
                    return Err(invalid("a message of an impossible length"));
                }
                if let Some(message) = input.get(..length) {
                    let mut words = message
                        .chunks_exact(4)
                        .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
                    let object = words.next().unwrap_or_default();
                    let words = words.skip(1).collect();
                    let count = fds(object, opcode)?;
                    if count > self.input_fds.len() {
                        return Err(invalid("a message without its descriptor"));
                    }
                    self.read += length;
                    return Ok(Some(Message {
                        object,
                        opcode,
                        words,
                        fds: self.input_fds.drain(..count).collect(),
                    }));
                }
            }
            if self.ended || !self.receive()? {
                return Ok(None);
            }
        }
    }

    /// Whether the other end has closed the connection and all it said was read.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Reads what is there. False when nothing was.
    fn receive(&mut self) -> io::Result<bool> {
        self.input.drain(..self.read);
        self.read = 0;
        let before = self.input.len();
        self.input.resize(before + READ_AT_ONCE, 0);
        let received = receive(&self.stream, &mut self.input[before..], &mut self.input_fds);
        self.input
            .truncate(before + *received.as_ref().unwrap_or(&0));
        match received {
            Ok(0) => {
                self.ended = true;
                Ok(false)
            }
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {
                self.ended = true;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Queues a message; `flush` sends it.
    pub fn send(&mut self, message: Message) {
        let at = self.output.len();
        let length = 8 + 4 * message.words.len() as u32;
        self.output.extend_from_slice(&message.object.to_ne_bytes());
        self.output
            .extend_from_slice(&(length << 16 | u32::from(message.opcode)).to_ne_bytes());
        for word in &message.words {
            self.output.extend_from_slice(&word.to_ne_bytes());
        }
        self.output_fds
            .extend(message.fds.into_iter().map(|fd| (at, fd)));
    }

    /// Sends as much as the other end takes. True when nothing is left.
    pub fn flush(&mut self) -> io::Result<bool> {
        while self.sent < self.output.len() {
            let end = self
                .output_fds
                .get(FDS_AT_ONCE)
                .map_or(self.output.len(), |(at, _)| *at);
            let fds: Vec<RawFd> = self
                .output_fds
                .iter()
                .take(FDS_AT_ONCE)
                .map(|(_, fd)| fd.as_raw_fd())
                .collect();
            match send(&self.stream, &self.output[self.sent..end], &fds) {
                Ok(count) => {
                    self.sent += count;
                    self.output_fds.drain(..fds.len());
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if self.sent > READ_AT_ONCE {
                        self.output.drain(..self.sent);
                        for (at, _) in &mut self.output_fds {
                            *at = at.saturating_sub(self.sent);
                        }
                        self.sent = 0;
                    }
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
        self.output.clear();
        self.sent = 0;
        Ok(true)
    }
}

pub fn invalid(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// The most descriptors Linux passes at once, and room for them.
const MOST_FDS: usize = 253;
const CONTROL: usize = 1040;

/// Reads bytes and the descriptors beside them, which nothing started later inherits.
pub fn receive(
    stream: &UnixStream,
    bytes: &mut [u8],
    fds: &mut VecDeque<OwnedFd>,
) -> io::Result<usize> {
    let mut control = MaybeUninit::<[u64; CONTROL / 8]>::uninit();
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: `msghdr` is plain data for which all zeros is a valid value.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &raw mut part;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = CONTROL as _;
    let count = loop {
        // SAFETY: the header names buffers that outlive the call, with their lengths.
        let count = unsafe {
            libc::recvmsg(
                stream.as_raw_fd(),
                &raw mut header,
                libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
            )
        };
        if count >= 0 {
            break count as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    // SAFETY: the kernel wrote the control messages the header now describes, and each
    // descriptor in them is new and belongs to nobody else.
    unsafe {
        let mut next = libc::CMSG_FIRSTHDR(&raw const header);
        while !next.is_null() {
            if (*next).cmsg_level == libc::SOL_SOCKET && (*next).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(next).cast::<RawFd>();
                let length = (*next).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for index in 0..length / size_of::<RawFd>() {
                    fds.push_back(OwnedFd::from_raw_fd(ptr::read_unaligned(data.add(index))));
                }
            }
            next = libc::CMSG_NXTHDR(&raw const header, next);
        }
    }
    if header.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(invalid("more descriptors at once than fit"));
    }
    Ok(count)
}

/// Sends bytes with descriptors beside the first of them.
pub fn send(stream: &UnixStream, bytes: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    if fds.len() > MOST_FDS {
        return Err(invalid("more descriptors at once than fit"));
    }
    let mut control = [0u64; CONTROL / 8];
    let mut part = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: `msghdr` is plain data for which all zeros is a valid value.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &raw mut part;
    header.msg_iovlen = 1;
    if !fds.is_empty() {
        let size = size_of_val(fds) as u32;
        header.msg_control = control.as_mut_ptr().cast();
        // SAFETY: `control` has room for MOST_FDS descriptors.
        unsafe {
            header.msg_controllen = libc::CMSG_SPACE(size) as _;
            let first = libc::CMSG_FIRSTHDR(&raw const header);
            (*first).cmsg_level = libc::SOL_SOCKET;
            (*first).cmsg_type = libc::SCM_RIGHTS;
            (*first).cmsg_len = libc::CMSG_LEN(size) as _;
            ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(first),
                size as usize,
            );
        }
    }
    loop {
        // SAFETY: the header names buffers that outlive the call, with their lengths.
        let count = unsafe {
            libc::sendmsg(
                stream.as_raw_fd(),
                &raw const header,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if count >= 0 {
            return Ok(count as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Lets a program started from here inherit a descriptor, or not.
pub fn inherit(fd: BorrowedFd<'_>, inherited: bool) -> io::Result<()> {
    let flags = if inherited { 0 } else { libc::FD_CLOEXEC };
    // SAFETY: changes one flag of a descriptor that is open.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reads and writes of this end return at once.
pub fn never_wait(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: reads and changes the flags of a descriptor that is open.
    let done = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if done {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
