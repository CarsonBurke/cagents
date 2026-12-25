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
            if let Err(error) = request() {
                // systemd before 253 refuses the policy, and stops no scope.
                tracing::debug!(%error, "the window stays in the scope it was started in");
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

/// Whether somebody limited the memory of `group` or of one above it, which
/// the window would leave.
fn is_limited(groups: &Path, group: &str) -> bool {
    Path::new(group.trim_start_matches('/'))
        .ancestors()
        .take_while(|group| !group.as_os_str().is_empty())
        .any(|group| {
            ["memory.max", "memory.high"].iter().any(|limit| {
                std::fs::read_to_string(groups.join(group).join(limit))
                    .is_ok_and(|limit| limit.trim() != "max")
            })
        })
}

fn request() -> zbus::Result<()> {
    // Desktops and their portals read from the name which application it is.
    let unit = format!(
        "app-{}-{}.scope",
        cagents::instance::APPLICATION_ID,
        uuid::Uuid::new_v4().simple()
    );
    let properties = [
        // Zero is whoever asks, in whatever namespace that is.
        ("PIDs", Value::from(vec![0_u32])),
        ("OOMPolicy", Value::from("continue")),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    let others: [(&str, Vec<(&str, Value<'_>)>); 0] = [];
    zbus::blocking::Connection::session()?.call_method(
        Some("org.freedesktop.systemd1"),
        "/org/freedesktop/systemd1",
        Some("org.freedesktop.systemd1.Manager"),
        "StartTransientUnit",
        &(unit, "fail", properties.as_slice(), others.as_slice()),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A limit on the window's group or on any above it keeps the window
    /// there, as a development run's does.
    #[test]
    fn a_window_leaves_no_memory_limit() {
        let groups = tempfile::tempdir().unwrap();
        let slice = groups.path().join("user.slice/app.slice");
        let scope = slice.join("app-window.scope");
        std::fs::create_dir_all(&scope).unwrap();
        for group in [&slice, &scope] {
            std::fs::write(group.join("memory.max"), "max\n").unwrap();
            std::fs::write(group.join("memory.high"), "max\n").unwrap();
        }
        let group = "/user.slice/app.slice/app-window.scope";
        assert!(!is_limited(groups.path(), group));
        for (group_of, limit) in [(&scope, "memory.max"), (&slice, "memory.high")] {
            std::fs::write(group_of.join(limit), "1073741824\n").unwrap();
            assert!(is_limited(groups.path(), group), "{limit}");
            std::fs::write(group_of.join(limit), "max\n").unwrap();
        }
    }
}
