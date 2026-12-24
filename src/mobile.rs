//! Phone pairing, relay configuration, and this computer's identity.

pub mod access;
pub mod commands;
pub mod introductions;
pub mod notify;
pub mod pairing;
pub mod phones;
pub mod push;
pub mod reach;

/// This computer's host name.
pub fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length; gethostname writes at
    // most that many bytes.
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return None;
    }
    let length = buffer.iter().position(|byte| *byte == 0)?;
    std::str::from_utf8(&buffer[..length])
        .ok()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}
