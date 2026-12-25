//! Phone pairing, relay configuration, and this computer's identity.

pub mod access;
pub mod commands;
pub mod introductions;
pub mod notify;
pub mod pairing;
pub mod phones;
pub mod push;
pub mod reach;

/// What tells this computer from another one that reads the same home folder.
pub fn machine_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Ok(id) = std::fs::read_to_string("/etc/machine-id")
        && !id.trim().is_empty()
    {
        return Some(id.trim().to_owned());
    }
    host_name()
}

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
