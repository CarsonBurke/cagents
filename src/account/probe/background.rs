//! Opportunistic routing probes and ownership of their short-lived children.

use std::{
    collections::BTreeSet,
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

use super::*;

const SPAWN_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

tokio::task_local! {
    static PROCESSES: Processes;
}

pub(super) fn prepare(
    account: &Account,
    cache: &Cache,
    program: PathBuf,
    key: Option<String>,
    now: u64,
) -> Prepared {
    let Some(key) = key else {
        return Prepared::Done(Outcome::Busy);
    };
    // Do filesystem reads before taking the same home lock urgent readers
    // need. A racing read may make this pass redundant.
    if let Some(entry) = cache.load(now).remove(&key)
        && entry.inventory_observed_at == Some(entry.snapshot.observed_at)
        && crate::account::routing::fresh(&entry.snapshot, now)
    {
        let mut snapshot = entry.snapshot;
        snapshot.source = UsageSource::Cache;
        return Prepared::Done(answered(entry.identity, snapshot));
    }
    match cache.try_account_probe_lock(account, Some(&key)) {
        Ok(Some(lock)) if lock.has_home() => Prepared::Probe {
            program,
            key: Some(key),
            lock: Some(lock),
            fingerprint: None,
        },
        _ => Prepared::Done(Outcome::Busy),
    }
}

pub(super) fn publishable(
    provider: Provider,
    identity: Option<&Identity>,
    snapshot: &UsageSnapshot,
    quota: Option<&AntigravityProbe>,
) -> bool {
    if snapshot.status == UsageStatus::Unavailable
        || snapshot.detail.as_deref() == Some("Reset availability could not be refreshed")
    {
        return false;
    }
    if snapshot.status == UsageStatus::NeedsLogin {
        return true;
    }
    if provider == Provider::Antigravity {
        return quota.is_some_and(|quota| quota.quota_complete && quota.sign_in.is_some());
    }
    crate::account::resets::may_act_for(identity, identity)
}

#[derive(Clone, Default)]
pub struct BackgroundProbes {
    state: Arc<Mutex<RefreshState>>,
}

#[derive(Default)]
struct RefreshState {
    closed: bool,
    active: Option<Processes>,
}

struct Active {
    processes: Processes,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.processes.close();
    }
}

impl BackgroundProbes {
    fn lock(&self) -> MutexGuard<'_, RefreshState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn start(&self) -> Option<Active> {
        let mut state = self.lock();
        if state.closed
            || state
                .active
                .as_ref()
                .is_some_and(|active| !active.is_finished())
        {
            return None;
        }
        let processes = Processes::default();
        state.active = Some(processes.clone());
        Some(Active { processes })
    }

    /// Take one opportunistic reading. The daemon supplies a dedicated runtime
    /// whose blocking workers stay alive for the duration of a probe.
    pub async fn run(&self, account: Account, cache: Cache) -> Outcome {
        let Some(active) = self.start() else {
            return Outcome::Busy;
        };
        let second_home = second_home(&account, &|name| std::env::var(name).ok());
        let deadline = Instant::now() + ROUTING_TIMEOUT;
        PROCESSES
            .scope(active.processes.clone(), async move {
                let refresh = async {
                    let Some(key) = tokio::task::spawn_blocking({
                        let account = account.clone();
                        move || account.cache_key()
                    })
                    .await
                    .ok()
                    .flatten() else {
                        return Outcome::Busy;
                    };
                    let key = Arc::<str>::from(key);
                    if !no_routing_intent(&cache, &key).await {
                        return Outcome::Busy;
                    }
                    tokio::select! {
                        outcome = run_reading(
                            account,
                            Some(cache.clone()),
                            Reuse::Background,
                            second_home,
                            Some(deadline),
                        ) => outcome,
                        () = wait_for_routing(&cache, &key) => Outcome::Busy,
                    }
                };
                tokio::time::timeout_at(deadline, refresh)
                    .await
                    .unwrap_or_else(|_| {
                        Outcome::Failed("Account usage did not refresh in time".into())
                    })
            })
            .await
    }

    /// Close admission and signal existing groups. An unfinished spawn gets
    /// a short grace period to kill its group before the daemon can exit.
    pub fn shutdown(&self) {
        let processes = {
            let mut state = self.lock();
            state.closed = true;
            state.active.clone()
        };
        if let Some(processes) = processes {
            processes.close();
            processes.wait_for_spawns();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

async fn no_routing_intent(cache: &Cache, key: &Arc<str>) -> bool {
    let cache = cache.clone();
    let key = Arc::clone(key);
    tokio::task::spawn_blocking(move || {
        cache
            .routing_intent(&key, libc::LOCK_EX | libc::LOCK_NB)
            .is_ok_and(|lock| lock.is_some())
    })
    .await
    .unwrap_or(false)
}

async fn wait_for_routing(cache: &Cache, key: &Arc<str>) {
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !no_routing_intent(cache, key).await {
            return;
        }
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    spawning: usize,
    groups: BTreeSet<i32>,
    #[cfg(test)]
    before_spawn: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    after_spawn: Option<AfterSpawn>,
}

#[cfg(test)]
type AfterSpawn = Box<dyn FnOnce(&mut Child) + Send>;

#[derive(Default)]
struct Registry {
    state: Mutex<State>,
    spawn_finished: Condvar,
}

#[derive(Clone, Default)]
pub(super) struct Processes(Arc<Registry>);

impl Processes {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn is_finished(&self) -> bool {
        let state = self.lock();
        state.closed && state.spawning == 0
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        // Keep the lock until after signaling so the owners cannot reap
        // their leaders and release the group IDs in the meantime.
        for id in std::mem::take(&mut state.groups) {
            kill_group(id);
        }
    }

    fn wait_for_spawns(&self) {
        drop(
            self.0
                .spawn_finished
                .wait_timeout_while(self.lock(), SPAWN_SHUTDOWN_WAIT, |state| state.spawning > 0),
        );
    }

    pub(super) fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        let mut state = self.lock();
        if state.closed {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        state.spawning += 1;
        #[cfg(test)]
        let (before_spawn, after_spawn) = (state.before_spawn.take(), state.after_spawn.take());
        drop(state);

        #[cfg(test)]
        if let Some(hook) = before_spawn {
            hook();
        }
        let spawned = command.spawn();
        #[cfg(test)]
        let spawned = spawned.map(|mut child| {
            if let Some(hook) = after_spawn {
                hook(&mut child);
            }
            child
        });

        let mut state = self.lock();
        state.spawning -= 1;
        self.0.spawn_finished.notify_all();
        let child = spawned?;
        let id = child.id().and_then(|id| i32::try_from(id).ok());
        if state.closed {
            if let Some(id) = id {
                kill_group(id);
            }
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        state.groups.extend(id);
        Ok(child)
    }

    pub(super) fn kill(&self, id: i32) {
        let mut state = self.lock();
        if state.groups.remove(&id) {
            kill_group(id);
        }
    }
}

pub(super) fn current(command: &mut Command) -> Option<Processes> {
    let processes = PROCESSES.try_with(Clone::clone).ok()?;
    command.process_group(0).kill_on_drop(true);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: only async-signal-safe libc calls run between fork and exec.
        // The parent PID check covers daemon death before prctl arms. The
        // dedicated runtime keeps the spawning thread alive while probes run.
        unsafe {
            let parent = libc::getpid();
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                Ok(())
            });
        }
    }
    Some(processes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn waiting_command() -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "/bin/sleep 30 & printf 'ready\n'; wait"])
            .stdout(Stdio::piped());
        command
    }

    #[tokio::test]
    async fn a_spawn_returning_during_shutdown_kills_the_group() {
        let probes = BackgroundProbes::default();
        let active = probes.start().unwrap();
        let (spawned, stdout) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        active.processes.lock().after_spawn = Some(Box::new(move |child| {
            if let Some(stdout) = child.stdout.take()
                && spawned.send(stdout).is_ok()
            {
                let _ = paused.recv();
            }
        }));
        let spawning = tokio::spawn(
            PROCESSES.scope(active.processes.clone(), Group::spawn(waiting_command())),
        );
        let mut stdout = BufReader::new(
            tokio::time::timeout(Duration::from_secs(5), stdout)
                .await
                .expect("the provider spawned")
                .unwrap(),
        );
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .expect("the provider forked a helper")
            .unwrap();
        assert_eq!(line, "ready\n");

        let shutdown = tokio::task::spawn_blocking({
            let probes = probes.clone();
            move || probes.shutdown()
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !active
                .processes
                .0
                .state
                .try_lock()
                .is_ok_and(|state| state.closed)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("shutdown reached the paused spawn");
        resume.send(()).unwrap();
        shutdown.await.unwrap();
        assert!(spawning.await.unwrap().is_err());
        line.clear();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
                .await
                .unwrap()
                .unwrap(),
            0,
            "a descendant retained the provider's pipe after shutdown"
        );
        assert!(
            PROCESSES
                .scope(active.processes.clone(), Group::spawn(waiting_command()))
                .await
                .is_err()
        );
        drop(active);
        assert!(probes.start().is_none());
    }

    #[tokio::test]
    async fn daemon_shutdown_is_bounded_while_spawn_is_stuck() {
        let probes = BackgroundProbes::default();
        let active = probes.start().unwrap();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        active.processes.lock().before_spawn = Some(Box::new(move || {
            let _ = entered.send(());
            let _ = paused.recv();
        }));
        let spawning = tokio::spawn(
            PROCESSES.scope(active.processes.clone(), Group::spawn(waiting_command())),
        );
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();

        let shutdown = tokio::task::spawn_blocking({
            let probes = probes.clone();
            move || {
                // A timed-out probe still owns its unfinished spawn.
                drop(active);
                assert!(probes.start().is_none());
                probes.shutdown();
            }
        });
        tokio::time::timeout(SPAWN_SHUTDOWN_WAIT + Duration::from_secs(2), shutdown)
            .await
            .expect("shutdown must finish while spawn is still blocked")
            .unwrap();
        assert!(probes.is_closed());

        resume.send(()).unwrap();
        assert!(spawning.await.unwrap().is_err());
    }

    #[test]
    fn failed_and_preempted_background_reads_leave_routing_admitted() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_keep_alive(ROUTING_TIMEOUT * 2)
            .build()
            .unwrap()
            .block_on(exercise_background_routing());
    }

    async fn exercise_background_routing() {
        const ROOT: &str = "CAGENTS_TEST_BACKGROUND_PROBE_ROOT";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "account::probe::background::tests::failed_and_preempted_background_reads_leave_routing_admitted",
                ])
                .env(ROOT, root)
                .env("HOME", root)
                .env("CODEX_HOME", root.join("codex-home"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_RUNTIME_DIR", root.join("runtime"))
                .env("TMPDIR", root)
                .kill_on_drop(true);
            assert!(
                tokio::time::timeout(Duration::from_secs(40), child.status())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
            return;
        };
        let program = root.join("codex");
        std::fs::write(&program, r#"#!/bin/sh
if [ -f "$CODEX_HOME/fail" ]; then exit 3; fi
if [ -f "$CODEX_HOME/hold" ]; then
    : > "$CODEX_HOME/started"
    exec /bin/sleep 30
fi
while IFS= read -r request; do
    case "$request" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"codex@example.invalid","planType":"plus"}}}' ;;
        *'"method":"account/rateLimits/read"'*) printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        set_fixture_search_path(root.clone().into_os_string());
        let account = Account::system(Provider::Codex);
        let home = account.resolved_home().unwrap();
        std::fs::create_dir(&home).unwrap();
        let cache = Cache::at(root.join("usage"));
        let failed = home.join("fail");
        std::fs::write(&failed, "").unwrap();
        let probes = BackgroundProbes::default();
        assert!(matches!(
            probes.run(account.clone(), cache.clone()).await,
            Outcome::Failed(_)
        ));
        std::fs::remove_file(&failed).unwrap();

        let hold = home.join("hold");
        std::fs::write(&hold, "").unwrap();
        let routing = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !home.join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the background read started");
            std::fs::remove_file(hold).unwrap();
            run_for_routing(account.clone(), cache.clone()).await
        };
        let (background, routing) =
            tokio::join!(probes.run(account.clone(), cache.clone()), routing);
        assert!(matches!(background, Outcome::Busy));
        assert!(
            matches!(routing, Outcome::Answered { snapshot, .. } if snapshot.status == UsageStatus::Ok)
        );

        let cache = Cache::at(root.join("timeout-usage"));
        let hold = home.join("hold");
        std::fs::remove_file(home.join("started")).unwrap();
        std::fs::write(&hold, "").unwrap();
        assert!(
            matches!(probes.run(account.clone(), cache.clone()).await, Outcome::Failed(message)
                if message == "Account usage did not refresh in time")
        );
        assert!(home.join("started").exists());
        std::fs::remove_file(hold).unwrap();
        assert!(
            matches!(run_for_routing(account, cache).await, Outcome::Answered { snapshot, .. }
                if snapshot.status == UsageStatus::Ok)
        );
    }
}
