//! The side that asks a device.

use crate::{
    device::{
        Device, remote_cli_command, session_ssh, shared_ssh,
        ssh_diagnostics::{network_failure, ssh_reason, ssh_remedy, telling_lines},
        validate,
    },
    install::network::{Answer, Ask, read_answers},
};
use std::{
    io::{self, Read, Write},
    process::{Child, ChildStdin, ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

/// How much of the end of what SSH complains about is kept.
const COMPLAINT: usize = 4096;
/// How long SSH may take to end once nothing more is heard from it.
const ENDS: Duration = Duration::from_secs(5);

/// A conversation with the `cagents network` of a device. It is apart from any
/// window's session, so it goes on while the service there is replaced, but
/// shares the SSH connection of one that is open. Dropping it ends it.
pub struct Call {
    ssh: Arc<Mutex<Child>>,
    questions: ChildStdin,
}

pub enum Heard {
    Answer(Box<Answer>),
    /// Always the last thing heard, unless this side ended it.
    Ended(Ended),
}

/// Why a conversation ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// The device isn't there, or isn't any more.
    Away,
    /// Its cagents is from before this.
    Older,
    /// In one sentence.
    Failed(String),
}

impl Call {
    /// Has everything said there passed to `hear`, on a thread of its own.
    pub fn begin(device: &Device, hear: impl FnMut(Heard) + Send + 'static) -> io::Result<Self> {
        validate(device)?;
        let mut ssh = session_ssh(&shared_ssh::joining(&device.host), None);
        ssh.args(["--", &device.host])
            .arg(remote_cli_command(&device.executable, "network"));
        Self::over(ssh, device.host.clone(), hear)
    }

    fn over(
        mut ssh: std::process::Command,
        host: String,
        mut hear: impl FnMut(Heard) + Send + 'static,
    ) -> io::Result<Self> {
        let mut ssh = ssh
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let questions = ssh.stdin.take().expect("piped");
        let answers = ssh.stdout.take().expect("piped");
        let complaints = ssh.stderr.take().expect("piped");
        let call = Self {
            ssh: Arc::new(Mutex::new(ssh)),
            questions,
        };
        let complaints = thread::Builder::new()
            .name("cagents-call-stderr".into())
            .spawn(move || last_words(complaints))?;
        let ssh = Arc::clone(&call.ssh);
        thread::Builder::new()
            .name("cagents-call".into())
            .spawn(move || {
                read_answers(answers, |answer| {
                    hear(Heard::Answer(Box::new(answer)));
                    true
                });
                // Both are closed once it ends.
                let complaints = complaints.join().unwrap_or_default();
                let ended = match last_exit(&ssh) {
                    Ok(exit) => Ended::of(exit, &complaints, &host),
                    Err(error) => Ended::Failed(error.to_string()),
                };
                hear(Heard::Ended(ended));
            })?;
        Ok(call)
    }

    /// An error means that it has ended, which is heard as well.
    pub fn ask(&mut self, ask: &Ask) -> io::Result<()> {
        self.questions.write_all(ask.line().as_bytes())
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut ssh = lock(&self.ssh);
        let _ = ssh.kill();
        let _ = ssh.wait();
    }
}

fn lock(ssh: &Mutex<Child>) -> MutexGuard<'_, Child> {
    ssh.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How it ended, which it is about to. Whoever drops the call meanwhile
/// doesn't wait for that.
fn last_exit(ssh: &Mutex<Child>) -> io::Result<ExitStatus> {
    let started = Instant::now();
    loop {
        let mut child = lock(ssh);
        if let Some(exit) = child.try_wait()? {
            return Ok(exit);
        }
        if started.elapsed() > ENDS {
            child.kill()?;
            return child.wait();
        }
        drop(child);
        thread::sleep(Duration::from_millis(10));
    }
}

/// The end of what `from` says.
fn last_words(mut from: impl Read) -> String {
    let mut said = Vec::new();
    let mut chunk = [0; 1024];
    while let Ok(count @ 1..) = from.read(&mut chunk) {
        said.extend_from_slice(&chunk[..count]);
        let before = said.len().saturating_sub(COMPLAINT);
        said.drain(..before);
    }
    String::from_utf8_lossy(&said).into_owned()
}

impl Ended {
    fn of(exit: ExitStatus, complaints: &str, host: &str) -> Self {
        match exit.code() {
            // SSH's own, or that of a shell for a program ended by a signal.
            Some(255) | None => match ssh_reason(complaints) {
                Some(reason) if !network_failure(&reason) => {
                    let remedy = ssh_remedy(&reason, host);
                    Self::Failed(format!("{reason}. {remedy}"))
                }
                _ => Self::Away,
            },
            Some(2) if complaints.contains("unrecognized subcommand") => Self::Older,
            Some(127) => Self::Failed("cagents isn't installed there".into()),
            _ => Self::Failed(match telling_lines(complaints).next_back() {
                Some(why) => format!("cagents there ended: {why}"),
                None => "cagents there ended".into(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::network::HELLO;
    use std::{os::unix::process::ExitStatusExt, process::Command, sync::mpsc};

    const PROMPT: Duration = Duration::from_secs(20);

    fn call(script: &str) -> (Call, mpsc::Receiver<Heard>) {
        let (hear, heard) = mpsc::channel();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        let call = Call::over(command, "studio".into(), move |it| {
            let _ = hear.send(it);
        });
        (call.unwrap(), heard)
    }

    #[test]
    fn answers_are_heard_among_what_a_login_prints() {
        let (mut call, heard) = call(
            r#"echo Welcome; read ask; echo "$ask" >&2; echo '{"hello":{"version":"0.2.21"}}'; read more"#,
        );
        call.ask(&Ask::new(HELLO)).unwrap();
        let Heard::Answer(answer) = heard.recv_timeout(PROMPT).unwrap() else {
            panic!("the conversation ended");
        };
        assert_eq!(answer.hello.unwrap().version, "0.2.21");
        // It would wait for the next question for good.
        drop(call);
        assert!(matches!(
            heard.recv_timeout(PROMPT),
            Ok(Heard::Ended(Ended::Away))
        ));
    }

    #[test]
    fn a_call_that_is_dropped_waits_for_nobody() {
        // It closes everything and stays.
        let (call, heard) = call("exec >&- 2>&- <&-; exec sleep 60");
        assert!(heard.recv_timeout(Duration::from_millis(200)).is_err());
        let started = Instant::now();
        drop(call);
        assert!(started.elapsed() < ENDS);
        assert!(matches!(
            heard.recv_timeout(PROMPT),
            Ok(Heard::Ended(Ended::Away))
        ));
    }

    #[test]
    fn why_it_ended_is_told_apart() {
        let ended = |code: i32, complaints: &str| {
            Ended::of(ExitStatus::from_raw(code << 8), complaints, "studio")
        };
        let refused = "ssh: connect to host studio port 22: No route to host\r\n";
        assert_eq!(ended(255, refused), Ended::Away);
        assert_eq!(
            ended(255, "client_loop: send disconnect: Broken pipe"),
            Ended::Away
        );
        let Ended::Failed(why) = ended(255, "me@studio: Permission denied (publickey).\r\n") else {
            panic!("a refused login is no device that is away");
        };
        assert!(
            why.contains("Permission denied") && why.contains("ssh studio"),
            "{why}"
        );
        assert_eq!(
            ended(
                2,
                "error: unrecognized subcommand 'network'\n\nUsage: cagents\n"
            ),
            Ended::Older
        );
        assert_eq!(
            ended(1, "cagents: the disk is full\n"),
            Ended::Failed("cagents there ended: cagents: the disk is full".into())
        );
    }
}
