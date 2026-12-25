//! A systemd scope of the window's own, which outlives a memory kill in it.

use std::path::Path;

use zbus::zvariant::Value;

/// Moves this window into a scope of its own, on a thread beside startup.
///
/// Once the kernel ends a page or a language server for want of memory,
/// systemd stops the whole scope it ran in: the one the desktop started the
/// window in, with the window. This one goes on.
pub fn start() {
    let started = std::thread::Builder::new()
        .name("window-scope".into())
        .spawn(|| {
            let Some(group) = own_group() else {
                return;
            };
            if goes_on_already(&group) || is_limited(Path::new("/sys/fs/cgroup"), &group) {
                return;
            }
            // A runtime of its own, which ends with the request.
            let asked = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(zbus::Error::from)
                .and_then(|runtime| runtime.block_on(request()));
            match asked {
                Ok(unit) => tracing::debug!(unit, "the window has a scope of its own"),
                // systemd before 253 refuses the policy, and stops no scope.
                Err(error) => {
                    tracing::debug!(%error, "the window stays in the scope it was started in");
                }
            }
        });
    if let Err(error) = started {
        tracing::debug!(%error, "could not give the window its own scope");
    }
}

fn own_group() -> Option<String> {
    let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let group = groups.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(group.to_owned())
}

/// Whether the window was started in a terminal of cagents, whose scope has the
/// same policy.
fn goes_on_already(group: &str) -> bool {
    group.contains("/cagents-session-")
}

/// Whether somebody limited the memory of `group`, or of one above it that the
/// window would leave. Its new scope is in `app.slice` too.
fn is_limited(groups: &Path, group: &str) -> bool {
    Path::new(group.trim_start_matches('/'))
        .ancestors()
        .take_while(|group| !group.as_os_str().is_empty() && !group.ends_with("app.slice"))
        .any(|group| {
            ["memory.max", "memory.high"].iter().any(|limit| {
                std::fs::read_to_string(groups.join(group).join(limit))
                    .is_ok_and(|limit| limit.trim() != "max")
            })
        })
}

async fn request() -> zbus::Result<String> {
    // Desktops and their portals read from the name which application it is.
    let unit = format!(
        "app-{}-{}.scope",
        cagents::instance::APPLICATION_ID,
        uuid::Uuid::new_v4().simple()
    );
    // Zero is whoever asks, in whatever namespace that is. The window is the
    // keeper's, so it goes where this program goes.
    let mut processes = vec![0_u32];
    if crate::window_keeper::is_behind() {
        processes.push(std::os::unix::process::parent_id());
    }
    let properties = [
        ("PIDs", Value::from(processes)),
        ("OOMPolicy", Value::from("continue")),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    let others: [(&str, Vec<(&str, Value<'_>)>); 0] = [];
    zbus::Connection::session()
        .await?
        .call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "StartTransientUnit",
            &(
                unit.as_str(),
                "fail",
                properties.as_slice(),
                others.as_slice(),
            ),
        )
        .await?;
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A limit the window would leave keeps it where it is, as a development
    /// run's does. One on `app.slice` goes on applying to it.
    #[test]
    fn a_window_leaves_no_memory_limit() {
        let groups = tempfile::tempdir().unwrap();
        let apps = groups.path().join("user.slice/app.slice");
        let slice = apps.join("app-limited.slice");
        let scope = slice.join("app-window.scope");
        std::fs::create_dir_all(&scope).unwrap();
        for group in [&apps, &slice, &scope] {
            std::fs::write(group.join("memory.max"), "max\n").unwrap();
            std::fs::write(group.join("memory.high"), "max\n").unwrap();
        }
        std::fs::write(apps.join("memory.max"), "1073741824\n").unwrap();
        let group = "/user.slice/app.slice/app-limited.slice/app-window.scope";
        assert!(!is_limited(groups.path(), group));
        for (group_of, limit) in [(&scope, "memory.max"), (&slice, "memory.high")] {
            std::fs::write(group_of.join(limit), "1073741824\n").unwrap();
            assert!(is_limited(groups.path(), group), "{limit}");
            std::fs::write(group_of.join(limit), "max\n").unwrap();
        }
    }
}
