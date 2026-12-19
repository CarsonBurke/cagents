//! Frame buffers in shared memory, for panes whose frames Chromium draws in
//! software: where the GPU path is unavailable, or the UI asked for these.
//!
//! CEF hands such a frame to the paint callback in memory of its own, which
//! it reuses once the callback returns, so the host copies what changed into
//! a buffer of the pane's pool, as the GPU path does with Vulkan. Each
//! buffer is a sealed memfd the UI's compositor maps through `wl_shm`.

use std::os::fd::{AsRawFd, OwnedFd};

use cagents_browser::{
    frames::{self, BYTES_PER_PIXEL, Pixels},
    protocol::{Rect, Size},
    transport,
};

/// One buffer the host writes and the compositor reads.
pub struct Buffer {
    fd: OwnedFd,
    map: std::ptr::NonNull<u8>,
    len: usize,
    pub size: Size,
    pub stride: u32,
}

impl Buffer {
    pub fn new(size: Size) -> Result<Self, String> {
        let stride = size
            .width
            .checked_mul(BYTES_PER_PIXEL as u32)
            .ok_or("a frame buffer is too wide")?;
        let len = usize::try_from(u64::from(stride) * u64::from(size.height))
            .map_err(|_| "a frame buffer is too large")?;
        if len == 0 {
            return Err("a frame buffer can't be empty".into());
        }
        let fd = transport::frame_memory(len as u64)
            .map_err(|error| format!("make a frame buffer: {error}"))?;
        // SAFETY: a new shared mapping of the whole memfd, which is sealed
        // against shrinking, so every byte of it stays backed; unmapped in
        // Drop.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(format!(
                "map a frame buffer: {}",
                std::io::Error::last_os_error()
            ));
        }
        let map = std::ptr::NonNull::new(map.cast()).ok_or("a frame buffer mapped at null")?;
        Ok(Self {
            fd,
            map,
            len,
            size,
            stride,
        })
    }

    /// A descriptor of it to share with the UI.
    pub fn share(&self) -> std::io::Result<OwnedFd> {
        self.fd.try_clone()
    }

    /// Copies `regions` of `frame` into it, then `overlay` over them.
    pub fn copy(
        &mut self,
        frame: &Pixels<'_>,
        regions: &[Rect],
        overlay: Option<(&Pixels<'_>, Rect)>,
    ) -> Result<(), String> {
        // SAFETY: the mapping is `len` bytes, writable and exclusively this
        // buffer's in this process while `self` is borrowed mutably. The
        // compositor reads it from another process only while it holds the
        // buffer, when the host writes none of it.
        let bytes = unsafe { std::slice::from_raw_parts_mut(self.map.as_ptr(), self.len) };
        if frames::blit(
            frame,
            bytes,
            self.stride as usize,
            self.size,
            regions,
            overlay,
        ) {
            Ok(())
        } else {
            Err("a software frame is smaller than CEF said".into())
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the mapping `new` made.
        unsafe { libc::munmap(self.map.as_ptr().cast(), self.len) };
    }
}

/// A popup widget's last frame, kept to copy over the view's.
pub struct Image {
    pub bytes: Vec<u8>,
    pub size: Size,
}

impl Image {
    pub fn pixels(&self) -> Pixels<'_> {
        Pixels {
            bytes: &self.bytes,
            stride: self.size.width as usize * BYTES_PER_PIXEL,
            size: self.size,
        }
    }
}
