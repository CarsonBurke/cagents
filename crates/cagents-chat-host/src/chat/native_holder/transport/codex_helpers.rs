//! Find the bundled stdio REPL while the confirmed app-server still owns it.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use crate::daemon::{holder_registry::Process, owned_children};

pub(super) fn node_repls(server: &Process) -> Vec<Process> {
    if server.exited() {
        return Vec::new();
    }
    // SAFETY: getsid reads the named process and takes no pointers.
    let session = unsafe { libc::getsid(server.pid) };
    if session <= 0 {
        return Vec::new();
    }
    let children = match owned_children::direct_children_of(server.pid) {
        Ok(children) => children,
        Err(_) => return Vec::new(),
    };
    let candidates: Vec<_> = children
        .into_iter()
        .filter_map(|pid| repl_pipes(pid, server, session))
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let server_path = proc_path(server.pid);
    let Ok(fds) = fs::read_dir(server_path.join("fd")) else {
        return Vec::new();
    };
    let pipes: BTreeSet<_> = fds
        .filter_map(Result::ok)
        .filter_map(|fd| pipe(&server_path, &fd.file_name()).ok())
        .collect();
    if server.exited() {
        return Vec::new();
    }
    candidates
        .into_iter()
        .filter_map(|(process, input, output)| {
            (pipes.contains(&(input, libc::O_WRONLY))
                && pipes.contains(&(output, libc::O_RDONLY))
                && process.is_current())
            .then_some(process)
        })
        .collect()
}

fn proc_path(pid: i32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}"))
}

fn repl_pipes(pid: i32, server: &Process, session: i32) -> Option<(Process, PathBuf, PathBuf)> {
    let proc = proc_path(pid);
    let stat = fs::read(proc.join("stat")).ok()?;
    let (group, start) = crate::model::agent_recovery::process_identity(&stat)?;
    let mut fields = crate::model::agent_recovery::process_stat_fields(&stat)?;
    let parent: i32 = fields.nth(1)?.parse().ok()?;
    let child_session: i32 = fields.nth(1)?.parse().ok()?;
    // Codex launches stdio MCP servers in their own group in its session.
    // User commands and command hooks run in their own session instead.
    if parent != server.pid || start < server.start || group != pid || child_session != session {
        return None;
    }
    if !fs::read_link(proc.join("exe"))
        .ok()?
        .ends_with("cua_node/bin/node_repl")
    {
        return None;
    }
    let (input, libc::O_RDONLY) = pipe(&proc, "0".as_ref()).ok()? else {
        return None;
    };
    let (output, libc::O_WRONLY) = pipe(&proc, "1".as_ref()).ok()? else {
        return None;
    };
    (input != output).then_some((Process { pid, start }, input, output))
}

fn pipe(proc: &Path, fd: &std::ffi::OsStr) -> io::Result<(PathBuf, libc::c_int)> {
    let link = fs::read_link(proc.join("fd").join(fd))?;
    if !link.as_os_str().as_encoded_bytes().starts_with(b"pipe:[") {
        return Err(io::Error::other("descriptor is not an anonymous pipe"));
    }
    let info = fs::read_to_string(proc.join("fdinfo").join(fd))?;
    let flags = info
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .and_then(|flags| libc::c_int::from_str_radix(flags.trim(), 8).ok())
        .ok_or_else(|| io::Error::other("descriptor has no access mode"))?;
    Ok((link, flags & libc::O_ACCMODE))
}
