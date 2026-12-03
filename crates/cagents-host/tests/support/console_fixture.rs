use super::{
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

pub(super) const DAEMON_ENVIRONMENT: PrivateEnvironment = PrivateEnvironment {
    inherit_authority: false,
    claude_config: true,
    terminal: true,
    adopted_path: true,
};

impl PrivateHostFixture {
    pub(super) fn install_program(root: &Path, name: &str, script: &str) {
        let program = root.join("bin").join(name);
        fs::write(&program, script).unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }

    pub(super) fn with_programs_unstarted(install: impl FnOnce(&Path)) -> Self {
        let fixture = Self::new_unstarted(Options {
            daemon_environment: DAEMON_ENVIRONMENT,
            cli_environment: PrivateEnvironment {
                terminal: true,
                ..DEFAULT_CLI_ENVIRONMENT
            },
            readiness_timeout: Duration::from_secs(10),
            command_timeout: Duration::from_secs(20),
            // Explicit close includes the provider's interrupt/teardown budget.
            close_timeout: Duration::from_secs(80),
        });
        fs::create_dir(fixture.root.path().join("home/.claude")).unwrap();
        fixture.init_project("main", true);
        install(fixture.root.path());
        fixture
    }
}
