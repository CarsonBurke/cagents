//! Absolute-budget framing for every retained actor request. Partial progress
//! never renews its budget, and nonblocking descriptors keep socket syscalls
//! finite.
use crate::chat::failure::actor_transport;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| actor_transport::DEADLINE.into())
}
fn ready(control: &UnixStream, events: libc::c_short, deadline: Instant) -> Result<(), String> {
    loop {
        let left = remaining(deadline)?;
        let mut event = libc::pollfd {
            fd: control.as_raw_fd(),
            events,
            revents: 0,
        };
        let millis = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
        // SAFETY: one initialized pollfd remains live for this finite syscall.
        let result = unsafe { libc::poll(&mut event, 1, millis) };
        if result == 0 {
            continue;
        }
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.to_string());
        }
        if event.revents & libc::POLLNVAL != 0 {
            return Err(actor_transport::DESCRIPTOR_CLOSED.into());
        }
        return Ok(());
    }
}
fn write_exact_until(
    control: &UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    let mut writer = control;
    while !bytes.is_empty() {
        remaining(deadline)?;
        match writer.write(bytes) {
            Ok(0) => return Err(actor_transport::STOPPED_ACCEPTING.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                ready(control, libc::POLLOUT, deadline)?
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}
fn read_exact_until(
    control: &UnixStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> Result<(), String> {
    let mut reader = control;
    while !bytes.is_empty() {
        remaining(deadline)?;
        match reader.read(bytes) {
            Ok(0) => return Err(actor_transport::ENDED_EARLY.into()),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                ready(control, libc::POLLIN, deadline)?
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}
pub(super) fn send_until(
    control: &UnixStream,
    value: &impl Serialize,
    deadline: Instant,
) -> Result<(), String> {
    remaining(deadline)?;
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if bytes.len() > super::MAX_FRAME {
        return Err("Retained actor frame exceeds the bounded protocol capacity".into());
    }
    control
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    write_exact_until(control, &(bytes.len() as u32).to_le_bytes(), deadline)?;
    write_exact_until(control, &bytes, deadline)
}
pub(super) fn receive_until<T: DeserializeOwned>(
    control: &UnixStream,
    deadline: Instant,
) -> Result<T, String> {
    let bytes = receive_bytes_until(control, deadline)?;
    remaining(deadline)?;
    let value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    remaining(deadline)?;
    Ok(value)
}

pub(super) fn receive_bytes_until(
    control: &UnixStream,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    remaining(deadline)?;
    control.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut header = [0; 4];
    read_exact_until(control, &mut header, deadline)?;
    let size = u32::from_le_bytes(header) as usize;
    if size == 0 || size > super::MAX_FRAME {
        return Err("Retained actor frame exceeds the bounded protocol capacity".into());
    }
    let mut bytes = vec![0; size];
    read_exact_until(control, &mut bytes, deadline)?;
    Ok(bytes)
}
pub(super) fn send_binary_until(
    control: &UnixStream,
    value: &impl Serialize,
    deadline: Instant,
) -> Result<(), String> {
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > super::MAX_FRAME.saturating_sub(self.0.len()) {
                return Err(std::io::Error::other(
                    "Retained binary frame exceeds capacity",
                ));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    remaining(deadline)?;
    let mut bytes = Bounded(Vec::new());
    postcard::to_io(value, &mut bytes).map_err(|e| e.to_string())?;
    control.set_nonblocking(true).map_err(|e| e.to_string())?;
    write_exact_until(control, &(bytes.0.len() as u32).to_le_bytes(), deadline)?;
    write_exact_until(control, &bytes.0, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_frame_progress_does_not_extend_the_absolute_deadline() {
        // Queue the header and some of the body before the receiver's
        // deadline starts. The peer can then keep trickling bytes without
        // putting fixture setup in a race with that deadline.
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer
            .write_all(&(super::super::MAX_FRAME as u32).to_le_bytes())
            .unwrap();
        writer.write_all(b" ").unwrap();
        let (release, wait) = crossbeam_channel::bounded(1);
        let peer = std::thread::spawn(move || {
            while matches!(
                wait.recv_timeout(Duration::from_millis(5)),
                Err(crossbeam_channel::RecvTimeoutError::Timeout)
            ) {
                if let Err(error) = writer.write_all(b" ") {
                    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
                    break;
                }
            }
        });
        let error = crate::test_timing::returns("a trickled receive", move || {
            receive_until::<serde_json::Value>(&reader, Instant::now() + Duration::from_millis(40))
                .unwrap_err()
        });
        let _ = release.send(());
        peer.join().unwrap();
        assert!(error.contains("deadline"), "{error}");
    }
    #[test]
    fn an_expired_receive_leaves_a_buffered_frame_unread() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        // A complete JSON frame is readable immediately even though its
        // original deadline has already expired.
        let frame = b"\x04\0\0\0null";
        writer.write_all(frame).unwrap();
        let deadline = Instant::now();
        assert_eq!(
            receive_until::<serde_json::Value>(&reader, deadline),
            Err(actor_transport::DEADLINE.into())
        );
        let mut buffered = [0; 8];
        reader.set_nonblocking(true).unwrap();
        reader.read_exact(&mut buffered).unwrap();
        assert_eq!(&buffered, frame);
    }

    #[test]
    fn stalled_frame_write_is_bounded_and_oversized_response_is_refused_before_body_read() {
        let (writer, reader) = UnixStream::pair().unwrap();
        let buffer: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    writer.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const buffer).cast(),
                    std::mem::size_of_val(&buffer) as libc::socklen_t,
                )
            },
            0
        );
        // Nobody reads, so the write stalls once the buffer fills. A write
        // that waited for the reader would never return.
        let error = crate::test_timing::returns("a stalled send", move || {
            send_until(
                &writer,
                &"x".repeat(1024 * 1024),
                Instant::now() + Duration::from_millis(40),
            )
            .unwrap_err()
        });
        assert!(error.contains("deadline"), "{error}");
        drop(reader);
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer
            .write_all(&((super::super::MAX_FRAME + 1) as u32).to_le_bytes())
            .unwrap();
        assert!(
            receive_until::<serde_json::Value>(&reader, Instant::now() + Duration::from_secs(1))
                .unwrap_err()
                .contains("capacity")
        );
    }
}
