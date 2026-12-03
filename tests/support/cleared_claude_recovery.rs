use std::{collections::BTreeMap, fs, path::Path};

use crate::model::LaunchRecipe;

pub(super) const LAUNCHED_SESSION: &str = "a1b2c3d4-1111-4111-8111-123456789abc";

pub(super) fn launch(root: &Path) -> LaunchRecipe {
    let home = root.join("home");
    let config = root.join("claude-config");
    let work = root.join("work");
    for directory in [&home, &config, &work] {
        fs::create_dir(directory).unwrap();
    }

    LaunchRecipe {
        program: "claude".into(),
        arguments: vec!["--resume".into(), LAUNCHED_SESSION.into()],
        working_directory: work,
        environment: BTreeMap::from([
            ("HOME".into(), home.to_str().unwrap().into()),
            ("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into()),
        ]),
        unset_environment: Default::default(),
    }
}

/// The observation test verifies these exact bytes after /clear. The storage
/// test passes them through a reboot with the original launch still named.
pub(super) fn recognized_hint(launch: &LaunchRecipe) -> String {
    let recipe = serde_json::to_string(launch).unwrap();
    format!(r#"{{"version":2,"recipe":{recipe}}}"#)
}
