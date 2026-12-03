//! A terminal's graphical session, for a daemon started at boot: the user
//! manager's display, desktop and agent variables in place of the daemon's
//! (see [`crate::session_environment`]).
use portable_pty::CommandBuilder;

/// Sets the session variables on `command` from the user manager, when this
/// daemon was started at boot. Unchanged when the user manager cannot say;
/// a variable the launch sets or unsets itself is the launch's.
pub(super) fn refresh(command: &mut CommandBuilder, launch: &crate::model::LaunchRecipe) {
    if let Some(session) = crate::session_environment::from_user_manager() {
        apply(command, &not_the_launchs(session, launch));
    }
}

/// `session` without the variables `launch` sets or unsets itself.
pub(super) fn not_the_launchs(
    session: Vec<(String, String)>,
    launch: &crate::model::LaunchRecipe,
) -> Vec<(String, String)> {
    session
        .into_iter()
        .filter(|(name, _)| {
            !launch.environment.contains_key(name) && !launch.unset_environment.contains(name)
        })
        .collect()
}

/// Each session variable the user manager has, in place of the daemon's.
///
/// One it lacks keeps the daemon's value: a daemon started at boot has none,
/// so a terminal after a logout gets none either, while a replacement an
/// update started from a login keeps what that login gave it.
pub(super) fn apply(command: &mut CommandBuilder, session: &[(String, String)]) {
    for (name, value) in session {
        command.env(name, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_launch_keeps_the_variables_it_sets_or_unsets() {
        let launch = crate::model::LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: [("DISPLAY".to_owned(), ":5".to_owned())].into(),
            unset_environment: ["SSH_AUTH_SOCK".to_owned()].into(),
        };
        assert_eq!(
            not_the_launchs(
                pairs(&[
                    ("DISPLAY", ":0"),
                    ("SSH_AUTH_SOCK", "/run/agent"),
                    ("WAYLAND_DISPLAY", "wayland-1"),
                ]),
                &launch
            ),
            pairs(&[("WAYLAND_DISPLAY", "wayland-1")])
        );
    }

    #[test]
    fn the_session_variables_follow_the_user_manager() {
        let mut command = CommandBuilder::new("/bin/sh");
        command.env("DISPLAY", ":9");
        command.env("SSH_AUTH_SOCK", "/run/old-agent");
        command.env("PATH", "/usr/bin");
        apply(
            &mut command,
            &pairs(&[
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("DISPLAY", ":0"),
                ("XDG_CURRENT_DESKTOP", "niri"),
            ]),
        );
        let get = |name: &str| command.get_env(name).and_then(|value| value.to_str());
        assert_eq!(get("DISPLAY"), Some(":0"));
        assert_eq!(get("WAYLAND_DISPLAY"), Some("wayland-1"));
        assert_eq!(get("XDG_CURRENT_DESKTOP"), Some("niri"));
        // The user manager has none: the daemon's own stays.
        assert_eq!(get("SSH_AUTH_SOCK"), Some("/run/old-agent"));
        assert_eq!(get("PATH"), Some("/usr/bin"));
    }
}
