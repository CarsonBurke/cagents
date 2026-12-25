//! Which daemons ran before the person's programs were last ended with the
//! computer still on, as systemd does shortly after a user without lingering
//! logs out.
//!
//! The boot stays the same then, and the runtime directory goes with what the
//! daemon keeps there, so neither proves anything. systemd does: every start
//! of the user's service manager has an invocation ID of its own, and a manager
//! that stops ends every process below it first. A daemon that ran below an
//! earlier one is therefore gone, with everything it ran. An update, a crash or
//! a stop of cagents alone leaves the manager as it is, and so does a logout
//! while lingering is on. A `user@.service` changed to `KillMode=process` would
//! let processes outlive their manager; then only what each conversation's own
//! record shows keeps it from starting twice.
//!
//! Each daemon adds itself to a record in the data directory. Only the daemons
//! named there are taken to have ended, so whatever is unknown, such as a
//! daemon that predates the record or ran outside the manager, proves nothing.
//! Nor does another user's record, as in a copied or shared home directory:
//! their manager may still run. Where there is no systemd nothing is recorded.

use std::{
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use serde::{Deserialize, Serialize};

use super::private_store;
use crate::model::{BootId, HostSessionId, HostSessionProof};

const RECORD: &str = "logins.json";
/// Daemons remembered of one login. The oldest go first, and what they alone
/// ran is then left for the person.
const DAEMONS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// Whose service manager it is.
    user: u32,
    boot: BootId,
    /// The invocation ID of the user's service manager.
    manager: String,
    /// The daemons that ran below it, oldest first.
    daemons: Vec<HostSessionId>,
    /// Those of this boot that an earlier manager ended, until what they ran
    /// has been looked after.
    #[serde(default)]
    ended: Vec<HostSessionId>,
    /// When the last daemon was told to end, in Unix milliseconds, if that was
    /// while systemd was closing the login, which ends the manager next.
    #[serde(default)]
    closing_at: Option<u64>,
    /// When an earlier manager of this boot was last ended, where that is
    /// known.
    #[serde(default)]
    programs_ended_at: Option<u64>,
}

/// The login this daemon runs in.
#[derive(Debug)]
pub(super) struct Login {
    directory: PathBuf,
    /// As last written.
    record: Mutex<Record>,
    id: String,
}

impl Login {
    /// Adds the daemon of `proof` to the record. `None` where nothing shows
    /// which login it runs in.
    pub(super) fn enter(proof: &HostSessionProof) -> Option<Self> {
        let directory = crate::instance::project_dirs()?
            .data_local_dir()
            .to_path_buf();
        let manager = manager()?;
        if !is_below_manager() {
            if let Err(error) = goes_on(&directory, proof, &manager) {
                tracing::warn!(%error, "a later logout may be given the time of an earlier one");
            }
            return None;
        }
        Self::enter_at(directory, proof, Some(manager))
    }

    pub(super) fn enter_at(
        directory: PathBuf,
        proof: &HostSessionProof,
        manager: Option<String>,
    ) -> Option<Self> {
        let manager = manager.filter(|_| proof.is_complete())?;
        let earlier = read(&directory).unwrap_or_else(|error| {
            tracing::warn!(%error, "which daemons ran before the last logout is unknown");
            None
        });
        let record = entered(earlier, proof, manager);
        // Unrecorded, a later daemon would only know less.
        if let Err(error) = write(&directory, &record) {
            tracing::warn!(%error, "what this daemon runs will not be known to have ended at a logout");
        }
        Some(Self {
            directory,
            id: record.manager.clone(),
            record: Mutex::new(record),
        })
    }

    /// Names this login among those of its boot.
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// Whether a logout ended daemons, with all they ran, and nothing has
    /// looked after that since.
    pub(super) fn followed_a_logout(&self) -> bool {
        !self.record().ended.is_empty()
    }

    /// Whether `daemon` is one of those.
    pub(super) fn ended(&self, daemon: &HostSessionId) -> bool {
        self.record().ended.contains(daemon)
    }

    /// What the ended daemons ran was looked after, so no later daemon does
    /// it again.
    pub(super) fn settle(&self) -> Result<(), String> {
        self.change(|record| record.ended.clear())
    }

    /// When a logout last ended the person's programs in this boot, if a
    /// daemon was there to be told.
    pub(super) fn programs_ended_at(&self) -> Option<u64> {
        self.record().programs_ended_at
    }

    /// This daemon was told to end. Keeps when, if that is part of a logout:
    /// by the time another daemon can tell, nothing else says.
    pub(super) fn told_to_end(&self) {
        if is_closing()
            && let Some(now) = crate::chat::now_ms()
            && let Err(error) = self.closing(now)
        {
            tracing::warn!(%error, "when this logout ended the agents will not be known");
        }
    }

    fn closing(&self, now: u64) -> Result<(), String> {
        self.change(|record| record.closing_at = Some(now))
    }

    fn record(&self) -> MutexGuard<'_, Record> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Record)) -> Result<(), String> {
        let mut record = self.record();
        change(&mut record);
        write(&self.directory, &record)
    }
}

impl Record {
    /// Whether it is of the user and the boot that the daemon of `proof` has.
    fn is_of(&self, proof: &HostSessionProof) -> bool {
        self.user == crate::daemon::current_uid() && self.boot == proof.boot_id
    }
}

/// A daemon that isn't below `manager` found it running, as when the person
/// came back before it was ended. A daemon that was told so by then was told
/// too early, and when must not date a later logout.
fn goes_on(directory: &Path, proof: &HostSessionProof, manager: &str) -> Result<(), String> {
    let Some(mut record) = read(directory)? else {
        return Ok(());
    };
    if record.is_of(proof) && record.manager == manager && record.closing_at.take().is_some() {
        write(directory, &record)?;
    }
    Ok(())
}

fn entered(earlier: Option<Record>, proof: &HostSessionProof, manager: String) -> Record {
    let mut record = match earlier.filter(|earlier| earlier.is_of(proof)) {
        // The person came back before the manager was ended.
        Some(same) if same.manager == manager => Record {
            closing_at: None,
            ..same
        },
        Some(mut before) => {
            before.ended.append(&mut before.daemons);
            before.programs_ended_at = before.closing_at.take().or(before.programs_ended_at);
            Record { manager, ..before }
        }
        None => Record {
            user: crate::daemon::current_uid(),
            boot: proof.boot_id.clone(),
            manager,
            daemons: Vec::new(),
            ended: Vec::new(),
            closing_at: None,
            programs_ended_at: None,
        },
    };
    if !record.daemons.contains(&proof.host_session_id) {
        record.daemons.push(proof.host_session_id.clone());
    }
    for daemons in [&mut record.daemons, &mut record.ended] {
        daemons.drain(..daemons.len().saturating_sub(DAEMONS));
    }
    record
}

fn read(directory: &Path) -> Result<Option<Record>, String> {
    Ok(private_store::load(&directory.join(RECORD))?)
}

fn write(directory: &Path, record: &Record) -> Result<(), String> {
    private_store::save(&directory.join(RECORD), record)
}

#[cfg(target_os = "linux")]
fn manager_unit() -> String {
    format!("user@{}.service", crate::daemon::current_uid())
}

/// The invocation ID of the user's service manager, when one runs.
#[cfg(target_os = "linux")]
fn manager() -> Option<String> {
    let unit = manager_unit();
    // What systemd publishes of each running unit, as a link to nowhere. The
    // manager's own bus need not be up yet when a daemon starts with it.
    let invocation = std::fs::read_link(format!("/run/systemd/units/invocation:{unit}")).ok()?;
    let invocation = invocation.to_str()?;
    is_invocation(invocation).then(|| invocation.to_owned())
}

#[cfg(not(target_os = "linux"))]
fn manager() -> Option<String> {
    None
}

/// Whether this process ends with the user's service manager.
#[cfg(target_os = "linux")]
fn is_below_manager() -> bool {
    std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|groups| below(&groups, &manager_unit()))
}

#[cfg(not(target_os = "linux"))]
fn is_below_manager() -> bool {
    false
}

/// Whether systemd is ending the user's login, by what logind keeps of each
/// user for `sd_uid_get_state` to read.
#[cfg(target_os = "linux")]
fn is_closing() -> bool {
    let user = format!("/run/systemd/users/{}", crate::daemon::current_uid());
    std::fs::read_to_string(user).is_ok_and(|user| says_closing(&user))
}

#[cfg(not(target_os = "linux"))]
fn is_closing() -> bool {
    false
}

#[cfg(any(target_os = "linux", test))]
fn says_closing(user: &str) -> bool {
    user.lines().any(|line| line == "STATE=closing")
}

/// Whether a process whose `/proc/self/cgroup` reads `groups` is in `unit`.
#[cfg(any(target_os = "linux", test))]
fn below(groups: &str, unit: &str) -> bool {
    groups.lines().any(|line| {
        line.splitn(3, ':')
            .nth(2)
            .is_some_and(|path| path.split('/').any(|name| name == unit))
    })
}

#[cfg(any(target_os = "linux", test))]
fn is_invocation(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HostIncarnation;

    fn daemon(boot: &str, id: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(id),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(id),
        }
    }

    fn ended(login: &Login) -> Vec<String> {
        let record = login.record();
        record.ended.iter().map(ToString::to_string).collect()
    }

    /// Only daemons of an earlier login of the same boot have ended, until
    /// one that came after says it looked after what they ran.
    #[test]
    fn a_logout_ends_the_daemons_that_ran_before_it() {
        let data = tempfile::tempdir().unwrap();
        let enter = |boot: &str, id: &str, manager: &str| {
            Login::enter_at(
                data.path().join("data"),
                &daemon(boot, id),
                Some(manager.into()),
            )
            .unwrap()
        };
        assert!(!enter("boot", "a", "first").followed_a_logout());
        // An update or a crash of the daemon alone.
        assert!(!enter("boot", "b", "first").followed_a_logout());
        let after = enter("boot", "c", "second");
        assert!(after.followed_a_logout());
        assert!(after.ended(&HostSessionId::new("a")) && !after.ended(&HostSessionId::new("c")));
        assert_eq!(ended(&after), ["a", "b"]);
        // Stopped before it was done, so the next one goes on, without what
        // the first one ran in this login.
        let next = enter("boot", "d", "second");
        assert_eq!(ended(&next), ["a", "b"]);
        assert_eq!(next.id(), "second");
        // The person logged out again before anyone was done.
        let again = enter("boot", "e", "third");
        assert_eq!(ended(&again), ["a", "b", "c", "d"]);
        again.settle().unwrap();
        assert!(!enter("boot", "f", "third").followed_a_logout());
        assert_eq!(ended(&enter("boot", "g", "fourth")), ["e", "f"]);
        // A restart ends everything by itself; each session's boot says so.
        assert!(!enter("later", "h", "fifth").followed_a_logout());
    }

    /// When the programs ended is known only from a daemon that was told to
    /// end while the login closed, and only once they did end.
    #[test]
    fn a_logout_is_dated_by_the_daemon_it_told_to_end() {
        let data = tempfile::tempdir().unwrap();
        let enter = |id: &str, manager: &str| {
            Login::enter_at(
                data.path().join("data"),
                &daemon("boot", id),
                Some(manager.into()),
            )
            .unwrap()
        };
        enter("a", "first").closing(10).unwrap();
        // Back before the manager was ended.
        let same = enter("b", "first");
        assert_eq!(same.programs_ended_at(), None);
        same.closing(20).unwrap();
        let next = enter("c", "second");
        assert_eq!(next.programs_ended_at(), Some(20));
        next.settle().unwrap();
        assert!(!next.followed_a_logout());
        next.closing(30).unwrap();
        // Told to end after it had looked after the others.
        let after = enter("d", "third");
        assert_eq!(ended(&after), ["c"]);
        assert_eq!(after.programs_ended_at(), Some(30));
        // No daemon was told this time, so the last known time stands.
        let last = enter("e", "fourth");
        assert_eq!(last.programs_ended_at(), Some(30));

        // Told to end again, but the person came back to a daemon that runs
        // outside the manager, so the next logout is one nobody saw.
        last.closing(40).unwrap();
        goes_on(&data.path().join("data"), &daemon("boot", "f"), "fourth").unwrap();
        let unseen = enter("g", "fifth");
        assert_eq!(unseen.programs_ended_at(), Some(30));
        // One that finds another manager says nothing of the one that ended.
        unseen.closing(50).unwrap();
        goes_on(&data.path().join("data"), &daemon("boot", "h"), "sixth").unwrap();
        assert_eq!(enter("i", "sixth").programs_ended_at(), Some(50));

        assert!(says_closing("NAME=someone\nSTATE=closing\nSTOPPING=yes\n"));
        assert!(!says_closing("NAME=someone\nSTATE=active\n"));
        assert!(!says_closing("NAME=STATE=closing\nSTATE=online\n"));
    }

    #[test]
    fn what_cannot_be_told_ends_nothing() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("data");
        let first = daemon("boot", "a");
        assert!(Login::enter_at(path.clone(), &first, None).is_none());
        assert!(!path.exists());
        Login::enter_at(path.clone(), &first, Some("first".into())).unwrap();
        std::fs::write(path.join(RECORD), "{").unwrap();
        let second = daemon("boot", "b");
        let login = Login::enter_at(path, &second, Some("second".into())).unwrap();
        assert!(!login.followed_a_logout());
    }

    /// Two users can come to share a record through a copied or shared home
    /// directory. Each has a manager, and neither's says anything of the other's.
    #[test]
    fn only_a_record_of_the_same_user_tells_what_ended() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join(RECORD);
        let enter = |id: &str, manager: &str| {
            let directory = data.path().to_path_buf();
            Login::enter_at(directory, &daemon("boot", id), Some(manager.into())).unwrap()
        };
        let change = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut record = private_store::load(&path).ok().flatten().unwrap();
            change(&mut record);
            private_store::save(&path, &record).unwrap();
        };
        enter("a", "first");
        assert_eq!(ended(&enter("b", "second")), ["a"]);

        change(&|record| record["user"] = (crate::daemon::current_uid() ^ 1).into());
        assert!(!enter("c", "third").followed_a_logout());
        // From here on the record is this user's.
        assert_eq!(ended(&enter("d", "fourth")), ["c"]);

        // One that doesn't say whose it is.
        change(&|record| {
            record.as_object_mut().unwrap().remove("user").unwrap();
        });
        assert!(!enter("e", "fifth").followed_a_logout());
        assert_eq!(ended(&enter("f", "sixth")), ["e"]);
    }

    #[test]
    fn the_oldest_daemons_of_a_login_are_forgotten_first() {
        let mut record = None;
        for index in 0..DAEMONS + 3 {
            let proof = daemon("boot", &index.to_string());
            record = Some(entered(record, &proof, "first".into()));
        }
        let record = record.unwrap();
        assert_eq!(record.daemons.len(), DAEMONS);
        assert_eq!(record.daemons[0], HostSessionId::new("3"));
        // With IDs as long as real ones the record is still small enough to
        // be read.
        let id = HostSessionId::new(uuid::Uuid::new_v4().to_string());
        let full = Record {
            daemons: vec![id.clone(); DAEMONS],
            ended: vec![id; DAEMONS],
            ..record
        };
        let data = tempfile::tempdir().unwrap();
        write(data.path(), &full).unwrap();
        assert_eq!(read(data.path()), Ok(Some(full)));
    }

    #[test]
    fn only_a_process_below_the_manager_ends_with_it() {
        let unit = "user@1000.service";
        let below = |groups: &str| below(groups, unit);
        assert!(below(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/cagents.service\n"
        ));
        assert!(below(
            "2:cpu:/\n1:name=systemd:/user.slice/user-1000.slice/user@1000.service/init.scope\n"
        ));
        // A login session's own scope, which can outlive the manager.
        assert!(!below("0::/user.slice/user-1000.slice/session-2.scope\n"));
        assert!(!below(
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice\n"
        ));
        assert!(!below("0::/\n"));
        assert!(is_invocation("0123456789abcdef0123456789abcdef"));
        assert!(!is_invocation("0123456789abcdef"));
        assert!(!is_invocation("../../../../etc/passwd-and-more-00"));
    }
}
