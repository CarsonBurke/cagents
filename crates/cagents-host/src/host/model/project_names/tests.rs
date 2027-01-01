use super::*;
use crate::model::ProjectKind;

fn open(name: &str) -> ModelEdit {
    ModelEdit::OpenProject {
        repository: "/repo".into(),
        name: name.into(),
        kind: ProjectKind::Git,
    }
}

fn registry() -> (Registry, std::path::PathBuf, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    registry.apply(&open("repo")).unwrap();
    (registry, path, directory)
}

fn shown(registry: &Registry) -> String {
    registry.model().unwrap().projects[0].name.clone()
}

fn rename(registry: &mut Registry, name: &str) -> DeltaApplied {
    registry.rename_project(Path::new("/repo"), name).unwrap().1
}

#[test]
fn a_given_name_outlasts_opening_the_project_again_and_closing_it() {
    let (mut registry, _, _directory) = registry();
    let before = registry.model().unwrap().sequence;
    let named = rename(&mut registry, "Field notes");
    assert!(named.changed);
    assert_eq!(named.receipt.sequence, before + 1);
    assert_eq!(named.receipt.effects.projects[0].name, "Field notes");
    assert_eq!(shown(&registry), "Field notes");

    // A window that knows only the folder opens it again.
    let repeated = registry.apply_delta(&open("repo")).unwrap();
    assert!(!repeated.changed);
    assert_eq!(shown(&registry), "Field notes");
    registry
        .apply(&ModelEdit::ReopenProject {
            repository: "/repo".into(),
            name: "repo".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    assert_eq!(shown(&registry), "Field notes");

    registry
        .apply(&ModelEdit::CloseProject {
            repository: "/repo".into(),
        })
        .unwrap();
    assert!(registry.model().unwrap().projects.is_empty());
    registry
        .apply(&ModelEdit::ReopenProject {
            repository: "/repo".into(),
            name: "repo".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    assert_eq!(shown(&registry), "Field notes");
}

#[test]
fn a_project_called_as_its_folder_again_stays_so() {
    let (mut registry, _, _directory) = registry();
    rename(&mut registry, "Notes");
    assert!(rename(&mut registry, "repo").changed);
    assert!(!rename(&mut registry, "repo").changed);

    // A window that was away says the name it last heard.
    registry.apply(&open("Notes")).unwrap();
    assert_eq!(shown(&registry), "repo");
}

#[test]
fn only_an_open_project_is_renamed() {
    let (mut registry, _, _directory) = registry();
    let sequence = registry.model().unwrap().sequence;
    let refused = registry.rename_project(Path::new("/other"), "Notes");
    assert!(matches!(refused, Err(EditError::ChangeRefused(_))));
    assert_eq!(registry.model().unwrap().sequence, sequence);
}

/// A release that doesn't know of given names takes the one a window says.
#[test]
fn a_name_an_older_release_replaced_returns() {
    let (mut registry, path, _directory) = registry();
    rename(&mut registry, "Field notes");
    registry
        .db
        .execute_batch(
            "UPDATE projects SET name = 'repo';
             UPDATE last_opened SET build = 'another';",
        )
        .unwrap();
    let sequence = registry.model().unwrap().sequence;
    drop(registry);

    let registry = Registry::at(&path).unwrap();
    assert_eq!(shown(&registry), "Field notes");
    assert!(
        registry.model().unwrap().sequence > sequence,
        "windows read it again"
    );
}
