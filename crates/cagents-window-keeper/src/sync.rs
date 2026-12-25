//! Explicit sync, for a picture nobody will ever read: the point its program waits for
//! before it draws into the buffer again is signalled here instead of by the compositor.

use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::OnceLock,
};

#[repr(C)]
struct Handle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
    point: u64,
}

#[repr(C)]
struct Points {
    handles: u64,
    points: u64,
    count: u32,
    flags: u32,
}

#[repr(C)]
struct Destroy {
    handle: u32,
    pad: u32,
}

const FD_TO_HANDLE: libc::c_ulong = 0xc2;
const DESTROY: libc::c_ulong = 0xc0;
const TIMELINE_SIGNAL: libc::c_ulong = 0xcd;

/// Any graphics device will do: a timeline belongs to none.
fn device() -> io::Result<&'static File> {
    static DEVICE: OnceLock<Option<File>> = OnceLock::new();
    DEVICE
        .get_or_init(|| {
            (128..192).find_map(|number| {
                let path = format!("/dev/dri/renderD{number}");
                File::options().read(true).write(true).open(path).ok()
            })
        })
        .as_ref()
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// # Safety
/// `T` must be what the kernel expects for the request `number`, and pointers in it valid.
unsafe fn call<T>(number: libc::c_ulong, argument: &mut T) -> io::Result<()> {
    let request =
        3 << 30 | (size_of::<T>() as libc::c_ulong) << 16 | libc::c_ulong::from(b'd') << 8 | number;
    // SAFETY: the request says how large `T` is; the rest is the caller's promise.
    if unsafe { libc::ioctl(device()?.as_raw_fd(), request as _, &raw mut *argument) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn signal(timeline: &OwnedFd, point: u64) -> io::Result<()> {
    let mut handle = Handle {
        handle: 0,
        flags: 0,
        fd: timeline.as_raw_fd(),
        pad: 0,
        point: 0,
    };
    // SAFETY: each struct is the kernel's for its request, and the two addresses in `Points`
    // are of one handle and one point that outlive the call.
    unsafe {
        call(FD_TO_HANDLE, &mut handle)?;
        let signalled = call(
            TIMELINE_SIGNAL,
            &mut Points {
                handles: &raw const handle.handle as u64,
                points: &raw const point as u64,
                count: 1,
                flags: 0,
            },
        );
        call(
            DESTROY,
            &mut Destroy {
                handle: handle.handle,
                pad: 0,
            },
        )?;
        signalled
    }
}
