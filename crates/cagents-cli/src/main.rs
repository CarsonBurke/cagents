cagents::stamp_version!();

#[cfg(test)]
cagents::refuse_filtered_test_run!();

// No panic hook or file subscriber here: `cagents` is a short-lived foreground
// CLI whose stdout and stderr belong to the invoking terminal, so its panics
// and errors already reach the person who typed the command. The UI and the
// daemon install both (see `instance::install_panic_hook`) because their
// spawners redirect those descriptors to /dev/null.
fn main() -> std::process::ExitCode {
    // The process a window belongs to, in its program's environment.
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|mode| mode == "keep-window")
    {
        return keep_window();
    }
    #[cfg(target_os = "linux")]
    restore_terminal_runtime();
    // A provider's hook waits on this; it neither starts nor routes anything.
    if cagents::agent_execution::terminal_hook::entry() {
        return std::process::ExitCode::SUCCESS;
    }
    // A native Claude chat's scheduling tools: cagents keeps its schedule.
    if cagents::agent_execution::schedule::entry() {
        return std::process::ExitCode::SUCCESS;
    }
    // SAFETY: first statements of main, before any thread exists. A daemon or
    // window this command starts inherits its environment.
    unsafe {
        cagents::account::detach_inherited_selections();
        cagents::agent::detach_session_environment();
    }
    cagents_cli::run_from(std::env::args_os())
}

/// `cagents keep-window PROGRAM ARGUMENTS…`: what `cagents-ui` turns into, so that its window
/// outlives it. Where that can't be, the program goes on by itself.
#[cfg(target_os = "linux")]
fn keep_window() -> std::process::ExitCode {
    // Nobody may be there to read it, and the window opens all the same.
    let say = |what: std::fmt::Arguments<'_>| {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{what}");
    };
    let mut arguments = std::env::args_os().skip(2);
    let Some(program) = arguments.next() else {
        say(format_args!("keep-window is for cagents-ui to use"));
        return std::process::ExitCode::from(2);
    };
    let arguments: Vec<_> = arguments.collect();
    let once = &cagents::instance::UI_LAUNCH_ENVIRONMENT;
    // Once this version's folder is gone, nothing tells where it was.
    static INSTALL: std::sync::OnceLock<cagents::install::Install> = std::sync::OnceLock::new();
    if let Ok((install, _)) = cagents::install::Install::of_running() {
        let _ = INSTALL.set(install);
    }
    // SAFETY: this process has no other thread.
    let kept = unsafe {
        cagents_window_keeper::run(program.clone(), arguments.clone(), once, |gone| {
            let name = gone.file_name()?.to_str()?;
            Some(INSTALL.get()?.current().ok()?.program(name))
        })
    };
    match kept {
        Ok(status) => std::process::ExitCode::from(status as u8),
        Err(error) => {
            say(format_args!("cagents window keeper: {error}"));
            let error = cagents_window_keeper::step_aside(program, arguments);
            say(format_args!("cagents window keeper: {error}"));
            std::process::ExitCode::FAILURE
        }
    }
}

/// Provider tool shells can drop XDG variables while keeping the terminal's
/// conversation socket. The terminal puts that socket beside its daemon, so it
/// identifies the runtime even for a named development instance with a private
/// runtime root. The report listener can be gone after daemon recovery.
#[cfg(target_os = "linux")]
fn restore_terminal_runtime() {
    use std::{
        env, fs,
        os::unix::fs::MetadataExt,
        path::{Component, Path, PathBuf},
    };

    if env::var_os("XDG_RUNTIME_DIR").is_some_and(|path| Path::new(&path).is_absolute()) {
        return;
    }
    let Some(report) = env::var_os("CAGENTS_CONVERSATION_SOCKET").map(PathBuf::from) else {
        return;
    };
    if !report.is_absolute()
        || report.components().any(|part| part == Component::ParentDir)
        || report
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("report-"))
            .is_none_or(|id| id.len() != 32 || uuid::Uuid::try_parse(id).is_err())
    {
        return;
    }
    let Some(directory) = report.parent() else {
        return;
    };
    if !directory.ends_with(cagents::instance::runtime_subdirectory())
        || cagents::secure_file::reject_symlink_components(directory).is_err()
        || !fs::symlink_metadata(directory).is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.uid() == cagents::daemon::current_uid()
                && metadata.mode() & 0o077 == 0
        })
    {
        return;
    }
    if let Some(runtime) = directory.parent() {
        // SAFETY: called at the start of main, before any threads, so all
        // CLI paths and any matched process they launch use the same runtime.
        unsafe { env::set_var("XDG_RUNTIME_DIR", runtime) };
    }
}
