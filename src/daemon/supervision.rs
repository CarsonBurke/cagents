//! What a daemon under a supervisor says when it leaves.
//!
//! A supervisor starts the daemon again whenever it ends without a word. A
//! daemon that is meant to stop therefore says so before anything else can end
//! it: from the signal handler itself, since whoever asked with `SIGTERM` may
//! follow with `SIGKILL`. One sent right away can still overtake the handler,
//! and then the daemon comes back.
//!
//! A stop that startup recovery puts off isn't taken back: the daemon ends as
//! soon as it may, and until then it isn't started again either.

use std::{
    io,
    os::fd::{BorrowedFd, IntoRawFd},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

/// Set to `off`, nobody starts the daemon again. For fixtures that kill it and
/// look at what is left, or start the next one themselves.
pub const SUPERVISOR_ENV: &str = "CAGENTS_DAEMON_SUPERVISOR";
/// For how many seconds a version that took another's place is on trial. For
/// fixtures that can't wait a minute after each update.
pub const TRIAL_ENV: &str = "CAGENTS_DAEMON_TRIAL_SECONDS";

/// `{"leaving":true}` as a frame of the channel to the supervisor. A signal
/// handler can't encode one.
pub const LEAVING: &[u8; 20] = b"\x10\0\0\0{\"leaving\":true}";

/// This process's supervision, as its signal handler can read it.
pub static SERVICE: Supervision = Supervision::new();

pub struct Supervision {
    /// The channel to the supervisor, or -1 before there was one. Like the
    /// wakeup pipe's sending end it is never closed, so that its number cannot
    /// come to name another file while a handler writes to it.
    channel: AtomicI32,
    supervised: AtomicBool,
    leaving: AtomicBool,
}

impl Supervision {
    const fn new() -> Self {
        Self {
            channel: AtomicI32::new(-1),
            supervised: AtomicBool::new(false),
            leaving: AtomicBool::new(false),
        }
    }

    /// `channel` reaches the supervisor from now on. One thread calls this.
    pub fn begin(&self, channel: BorrowedFd<'_>) -> io::Result<()> {
        let earlier = self.channel.load(Ordering::SeqCst);
        if earlier < 0 {
            let kept = channel.try_clone_to_owned()?.into_raw_fd();
            self.channel.store(kept, Ordering::SeqCst);
        } else {
            let _ = crate::descriptor::duplicate_to(channel, earlier)?.into_raw_fd();
        }
        self.supervised.store(true, Ordering::SeqCst);
        // A handler that ran before the channel was there couldn't say it.
        if self.leaving() {
            self.say_leaving();
        }
        Ok(())
    }

    /// Nobody starts this daemon again from now on.
    pub fn end(&self) {
        self.supervised.store(false, Ordering::SeqCst);
    }

    /// This daemon stops because it should, so it isn't started again. Safe to
    /// call from a signal handler.
    pub fn leave(&self) {
        self.leaving.store(true, Ordering::SeqCst);
        self.say_leaving();
    }

    pub fn leaving(&self) -> bool {
        self.leaving.load(Ordering::SeqCst)
    }

    /// Whether a supervisor starts the daemon again if it ends now. It then
    /// holds the lease and the listener for the next one.
    pub fn restarts(&self) -> bool {
        self.supervised.load(Ordering::SeqCst) && !self.leaving()
    }

    fn say_leaving(&self) {
        let channel = self.channel.load(Ordering::SeqCst);
        if channel < 0 {
            return;
        }
        // The interrupted code may be about to read its own error.
        let saved = errno::errno();
        // SAFETY: send is async-signal-safe, the frame is static, and the
        // descriptor is never closed. A supervisor that has gone needs no word.
        unsafe {
            let _ = libc::send(
                channel,
                LEAVING.as_ptr().cast(),
                LEAVING.len(),
                crate::descriptor_frame::SEND_FLAGS,
            );
        }
        errno::set_errno(saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor_frame::{FrameByteOrder, receive_json_with_fds_until};
    use std::{
        io::Read,
        os::{fd::AsFd, unix::net::UnixStream},
        time::Instant,
    };

    fn word(supervisor: &UnixStream) -> serde_json::Value {
        receive_json_with_fds_until(
            supervisor,
            Instant::now() + crate::test_timing::EVENTUALLY,
            1024,
            0,
            FrameByteOrder::LittleEndian,
        )
        .unwrap()
        .0
    }

    #[test]
    fn a_leaving_daemon_says_so_in_a_frame_the_supervisor_reads() {
        let supervision = Supervision::new();
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        assert!(!supervision.restarts());
        supervision.begin(daemon.as_fd()).unwrap();
        assert!(supervision.restarts());

        supervision.leave();

        assert_eq!(word(&supervisor), serde_json::json!({ "leaving": true }));
        assert!(!supervision.restarts());
    }

    #[test]
    fn a_word_from_before_the_supervisor_reaches_it() {
        let supervision = Supervision::new();
        supervision.leave();
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        supervision.begin(daemon.as_fd()).unwrap();
        assert_eq!(word(&supervisor), serde_json::json!({ "leaving": true }));
        assert!(!supervision.restarts());
    }

    #[test]
    fn the_next_supervisor_takes_the_place_of_the_one_that_ended() {
        let supervision = Supervision::new();
        let (daemon, mut first) = UnixStream::pair().unwrap();
        supervision.begin(daemon.as_fd()).unwrap();
        drop(daemon);
        let (daemon, second) = UnixStream::pair().unwrap();
        supervision.begin(daemon.as_fd()).unwrap();
        drop(daemon);

        supervision.leave();

        assert_eq!(word(&second), serde_json::json!({ "leaving": true }));
        assert_eq!(first.read(&mut [0]).unwrap(), 0);
    }
}
