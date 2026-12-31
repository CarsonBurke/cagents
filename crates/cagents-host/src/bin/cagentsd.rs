use cagents_host::supervisor;

fn command() -> clap::Command {
    clap::Command::new("cagentsd")
        .version(cagents::version())
        .about("Run the cagents terminal and conversation daemon. Prefer `cagents daemon start`.")
        .arg(
            clap::Arg::new("await-update-handoff")
                .long("await-update-handoff")
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("supervised")
                .long(supervisor::SUPERVISED.trim_start_matches("--"))
                .hide(true)
                .conflicts_with("await-update-handoff")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("beside-another")
                .long(supervisor::BESIDE_ANOTHER.trim_start_matches("--"))
                .hide(true)
                .requires("supervised")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("stored-schema")
                .long("stored-schema")
                .help(
                    "Print the schema of the shared-model store on disk, or nothing if there is \
                     none, then exit. Refuses while a daemon runs.",
                )
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("downgrade-store")
                .long("downgrade-store")
                .value_name("SCHEMA")
                .help(
                    "Convert the shared-model store back to SCHEMA for an older daemon, then exit. \
                     Refuses while a daemon runs.",
                )
                .value_parser(clap::value_parser!(u32)),
        )
        .arg(
            // The service starts this by itself; see `host::next_version`.
            clap::Arg::new("prepare-update")
                .long(cagents_host::host::next_version::PREPARE.trim_start_matches("--"))
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            // A service that is about to take over asks this.
            clap::Arg::new("taken-back")
                .long(cagents_host::host::next_version::TAKEN_BACK.trim_start_matches("--"))
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("from")
                .long("from")
                .value_name("FOLDER")
                .value_parser(clap::value_parser!(std::path::PathBuf))
                .requires("prepare-update")
                .hide(true),
        )
        .arg(
            clap::Arg::new("first")
                .long("first")
                .value_name("VERSION")
                .requires("prepare-update")
                .hide(true),
        )
        .arg(
            clap::Arg::new("base-only")
                .long("base-only")
                .requires("prepare-update")
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            // How a version tries itself on copies of what is saved here.
            clap::Arg::new("start-in")
                .long("start-in")
                .value_name("DIR")
                .value_parser(clap::value_parser!(std::path::PathBuf))
                .hide(true),
        )
        .arg(
            clap::Arg::new("try-out")
                .long("try-out")
                .value_name("DIR")
                .help(
                    "Say in one line of JSON whether this version can use what is saved here, \
                     tried on copies in DIR, which must be empty, then exit. The daemon that \
                     runs goes on, and the copies stay for --back.",
                )
                .value_parser(clap::value_parser!(std::path::PathBuf)),
        )
        .arg(
            clap::Arg::new("back")
                .long("back")
                .requires("try-out")
                .action(clap::ArgAction::SetTrue)
                .help("Try the copies in DIR as another version left them there"),
        )
        .arg(
            clap::Arg::new("ceditor-notifications")
                .long(cagents::instance::CEDITOR_NOTIFICATION_ARGUMENT.trim_start_matches("--"))
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            // Development fixtures only; see docs/fixture-workspace.md.
            clap::Arg::new("development-seed-workspace")
                .long(cagents_fixture_workspace::SEED_FLAG.trim_start_matches("--"))
                .value_name("PLAN")
                .value_parser(clap::value_parser!(std::path::PathBuf))
                .hide(true),
        )
}

cagents::stamp_version!();

fn main() -> std::process::ExitCode {
    let began = std::time::Instant::now();
    if let Some(code) = cagents::account::probe::run_probe_launcher() {
        return code;
    }
    if cagents::model::agent_recovery::reports::hook_entry() {
        return std::process::ExitCode::SUCCESS;
    }
    if let Some(code) = cagents::file_read::hook() {
        return code;
    }
    cagents::heap::return_large_blocks();
    if let Some(result) = cagents_host::host::run_retained_actor_helper() {
        return match result {
            Ok(code) => code,
            Err(error) => {
                eprintln!("cagents retained actor: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if let Some(code) = supervisor::run_if_requested() {
        return code;
    }
    // SAFETY: helper mode returned above; no thread exists. Every
    // terminal and conversation this daemon starts inherits its environment.
    unsafe {
        cagents::account::detach_inherited_selections();
        cagents::agent::detach_session_environment();
    }
    cagents::heap::share_arenas();
    if let Some(result) = cagents_host::host::run_upgrade_inspection_helper() {
        return match result {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cagents source inspection: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if let Some(result) = cagents_host::host::run_automation_helper() {
        return match result {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cagents precheck: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // Informational flags exit before opening runtime state or taking its
    // daemon lease; the store maintenance flags below hold the lease only for
    // maintenance and never serve. Internal precheck owners keep their
    // separate entrypoint.
    let matches = command().get_matches();
    // A fixture seed writes the stores and exits; it never serves.
    if let Some(plan) = matches.get_one::<std::path::PathBuf>("development-seed-workspace") {
        return match cagents_host::host::seed_fixture_workspace(plan) {
            Ok(summary) => {
                println!("{summary}");
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("cagentsd: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // Before anything looks for a directory of the person's or asks their
    // shell: it keeps to the copies and to itself.
    if let Some(directory) = matches.get_one::<std::path::PathBuf>("start-in") {
        return match cagents_host::host::start_in(directory) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cagentsd: {error}");
                error.exit_code().into()
            }
        };
    }
    // A rate limit the daemon meets pauses the windows and the agents on
    // the account too, and theirs pause the daemon.
    cagents::github::polling::share_cooldowns();
    if matches.get_flag("prepare-update") {
        // The service started it, and has nobody to read what it prints. A
        // panic hook would also record the start of a service.
        let _trace_writer =
            cagents::diagnostics::install_daemon_tracing("cagentsd=info,cagents=info,warn");
        return cagents_host::host::next_version::prepare(
            matches
                .get_one::<std::path::PathBuf>("from")
                .map(std::path::PathBuf::as_path),
            matches.get_flag("base-only"),
            matches.get_one::<String>("first").map(String::as_str),
        );
    }
    if matches.get_flag("taken-back") {
        if let Some(why) = cagents_host::host::next_version::taken_back() {
            println!("{}", why.replace('\n', " "));
        }
        return std::process::ExitCode::SUCCESS;
    }
    if let Some(directory) = matches.get_one::<std::path::PathBuf>("try-out") {
        let outcome = if matches.get_flag("back") {
            cagents_host::host::try_back(directory)
        } else {
            cagents_host::host::try_out(directory)
        };
        println!("{outcome}");
        return if outcome.ok {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        };
    }
    if matches.get_flag("stored-schema") {
        return match cagents_host::host::stored_schema() {
            Ok(schema) => {
                if let Some(schema) = schema {
                    println!("{schema}");
                }
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("cagentsd: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if let Some(&target) = matches.get_one::<u32>("downgrade-store") {
        return match cagents_host::host::downgrade_store(target) {
            Ok(Some(from)) => {
                println!("converted the shared-model store from schema {from} to {target}");
                std::process::ExitCode::SUCCESS
            }
            Ok(None) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cagentsd: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // SAFETY: entry is still single-threaded after every helper and
    // maintenance flag returned above. Debug builds read and strip the
    // torture-fault environment variables before any child process or thread
    // starts.
    let torture_fault_warning = unsafe { cagents_host::host::init_torture_fault_from_env() };
    // SAFETY: entry is still single-threaded. An update's replacement is
    // started from the updating window's environment, not this daemon's, so
    // it reads the shell here too, within the time its predecessor waits for
    // it to park.
    unsafe { cagents::account::probe::login_path::adopt() };
    let standby = if matches.get_flag("await-update-handoff") {
        // SAFETY: the daemon has not initialized admission or started threads.
        match unsafe {
            cagents::daemon::standby::await_activation(|| {
                let _ = cagents_daemon_process::process_scope::enroll_current_process();
            })
        } {
            Ok(standby) => Some(standby),
            Err(error) => {
                eprintln!("cagentsd: replacement daemon activation: {error}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let supervision = if matches.get_flag("supervised") {
        match supervisor::Supervision::from_supervisor(matches.get_flag("beside-another"), began) {
            Ok(supervision) => supervision,
            Err(error) => {
                eprintln!("cagentsd: go on after the daemon that ended: {error}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        supervisor::Supervision::from_environment()
    };
    // SAFETY: entry is still single-threaded. After the maintenance flags,
    // whose answers and refusals belong on the caller's stderr, and before
    // admission, so a refused start is in the development log too.
    unsafe { cagents::instance::redirect_development_daemon_log() };
    // A fixture's fixed device load must be well formed, or the daemon would
    // have to show nothing, or this computer's own load, in its place.
    if let Err(error) = cagents::device_stats::development_reading() {
        eprintln!("cagentsd: {error}");
        return std::process::ExitCode::FAILURE;
    }
    // SAFETY: entry is still single-threaded; helper-only mode returned above.
    let admission = match unsafe {
        cagents_host::host::prepare_daemon_admission(
            #[cfg(target_os = "macos")]
            standby.as_ref(),
            supervision,
        )
    } {
        Ok(admission) => admission,
        Err(error) => {
            if let Some(standby) = &standby {
                standby.failed(&error);
            }
            eprintln!("cagentsd: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let admission = admission.with_update_standby(standby);
    // Both of these precede runtime startup: the daemon is spawned with stdout and stderr
    // on /dev/null, so without a durable sink a panic in the process that owns
    // every user PTY leaves nothing to diagnose, and `RUST_LOG` is inert.
    cagents::instance::install_panic_hook("cagentsd");
    let _trace_writer =
        cagents::diagnostics::install_daemon_tracing("cagentsd=info,cagents=info,warn");
    if let Some(reason) = torture_fault_warning {
        tracing::warn!("{reason}");
    }
    tracing::info!(version = cagents::version(), "starting cagentsd");
    // The work board polls every active worktree's status.
    cagents::repository::PrivateIndexes::enable();
    // The background service's sessions to devices go through SSH connections
    // it shares with windows and commands, and it may start them.
    cagents::device::lead_shared_ssh_masters();
    match cagents_host::host::run(admission) {
        Ok(()) => {
            cagents::diagnostics::record(cagents::diagnostics::Event::Exit { success: true });
            std::process::ExitCode::SUCCESS
        }
        // Returning `Result` from `main` renders this with `Debug`, which
        // wraps the message in its error variant and escapes the quotes
        // around the socket path. Someone running the daemon by hand to find
        // out why it will not start has to read the text.
        Err(error) => {
            cagents::instance::report_startup_failure();
            cagents::diagnostics::record(cagents::diagnostics::Event::Exit { success: false });
            eprintln!("cagentsd: {error}");
            error.exit_code().into()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn informational_flags_exit_before_daemon_startup() {
        for (argument, kind) in [
            ("--help", clap::error::ErrorKind::DisplayHelp),
            ("--version", clap::error::ErrorKind::DisplayVersion),
        ] {
            let error = super::command()
                .try_get_matches_from(["cagentsd", argument])
                .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(error.exit_code(), 0);
        }
    }

    #[test]
    fn preparing_an_update_is_asked_for_by_its_own_name() {
        let parse = |arguments: &[&str]| {
            super::command().try_get_matches_from([&["cagentsd"][..], arguments].concat())
        };
        let prepare = cagents_host::host::next_version::PREPARE;
        let options = ["--from", "/some/folder", "--first", "0.2.21", "--base-only"];
        let matches = parse(&[&[prepare][..], &options].concat()).unwrap();
        assert!(matches.get_flag("prepare-update") && matches.get_flag("base-only"));
        for serving in [&options[..2], &options[2..4], &options[4..]] {
            assert!(parse(serving).is_err());
        }
    }

    #[test]
    fn only_a_supervisor_starts_a_service_beside_another() {
        let parse = |arguments: &[&str]| {
            super::command().try_get_matches_from([&["cagentsd"][..], arguments].concat())
        };
        let (supervised, beside) = (
            crate::supervisor::SUPERVISED,
            crate::supervisor::BESIDE_ANOTHER,
        );
        assert!(parse(&[beside]).is_err());
        assert!(!parse(&[supervised]).unwrap().get_flag("beside-another"));
        let editor = cagents::instance::CEDITOR_NOTIFICATION_ARGUMENT;
        let matches = parse(&[supervised, beside, editor]).unwrap();
        assert!(matches.get_flag("supervised") && matches.get_flag("beside-another"));
    }

    #[test]
    fn unknown_arguments_cannot_silently_start_the_daemon() {
        let error = super::command()
            .try_get_matches_from(["cagentsd", "--unknown"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_ne!(error.exit_code(), 0);
    }

    #[test]
    fn ceditor_launcher_mode_remains_accepted_and_hidden() {
        let matches = super::command()
            .try_get_matches_from(["cagentsd", cagents::instance::CEDITOR_NOTIFICATION_ARGUMENT])
            .unwrap();
        assert!(matches.get_flag("ceditor-notifications"));
        assert!(
            !super::command()
                .render_help()
                .to_string()
                .contains("--ceditor-notifications")
        );
        assert!(super::command().try_get_matches_from(["cagentsd"]).is_ok());
    }
}
