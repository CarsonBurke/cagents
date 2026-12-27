//! Reads and changes which projects chats here trust, for a window on another
//! computer. Chats read the same settings as they start, by the same rule.

use super::*;
use crate::{
    device_service::project_trust::{Answers, InForce, Reply, Request, v1},
    host::{
        agent_execution::{
            registry,
            terminals::{Guardrail, admit_person_only},
        },
        chat::trust::readable,
    },
    project_trust,
    settings::{self, AppSettings},
    workspace_model::ModelProject,
};
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

/// Linux and macOS take no longer path.
const MAX_PATH_BYTES: usize = 4096;

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<Request>(frame)?;
    let reply = carry_out(host, client_id, request)?;
    super::reply::<Request>(frame, proof, reply, Vec::new())
}

/// As [`answer`], for a window that predates a project without an answer.
pub(super) fn answer_v1(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let v1::Request(request) = payload(frame)?;
    let reply = carry_out(host, client_id, request)?;
    super::reply::<v1::Request>(frame, proof, reply.into(), Vec::new())
}

fn carry_out(
    host: &SharedHost,
    client_id: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    // Before the baseline, which admits an agent with Full approvals.
    admit_person_only(host, client_id, Guardrail::ProjectTrust)?;
    let gate = control_gate(host);
    let shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceTrust {
            request: crate::device_trust::Request::Links,
        },
    )?;
    let refused =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    // Before a change, which is answered with them.
    let projects = projects(host).map_err(refused)?;
    let settings = crate::instance::settings_path()
        .ok_or_else(|| "This account has no configuration directory.".to_owned())
        .and_then(|path| apply(&path, request))
        .map_err(refused)?;
    // Looking at the folders can take a while, and changes nothing.
    drop(shared);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    Ok(answers(settings, &projects, home.as_deref()))
}

/// The projects the person added. A daemon that keeps none has none.
fn projects(host: &SharedHost) -> Result<Vec<ModelProject>, String> {
    let Ok(registry) = registry(host) else {
        return Ok(Vec::new());
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    registry.projects().map_err(|error| error.to_string())
}

fn answers(settings: Option<AppSettings>, projects: &[ModelProject], home: Option<&Path>) -> Reply {
    let Some(settings) = settings else {
        return Reply::Unusable;
    };
    let folders: BTreeSet<_> = projects
        .iter()
        .map(|project| project.repository.to_string_lossy().into_owned())
        .chain(settings.project_trust.keys().cloned())
        .collect();
    Reply::Answers(Answers {
        automatic: settings.trust_projects_in_chats,
        projects: folders
            .into_iter()
            .map(|folder| {
                let (trusted, off_with) =
                    project_trust::listed(Path::new(&folder), projects, home, &settings);
                let off_with = off_with.map(|other| other.to_string_lossy().into_owned());
                (folder, InForce { trusted, off_with })
            })
            .collect(),
    })
}

/// Carries `request` out on the settings file at `path`, and returns what it
/// says then. `None` when that can't be used.
fn apply(path: &Path, request: Request) -> Result<Option<AppSettings>, String> {
    match request {
        Request::Read => Ok(readable(settings::read_file(path))),
        Request::SetAutomatic(automatic) => change(path, |settings| {
            settings.trust_projects_in_chats = automatic;
        }),
        Request::SetProject { project, trusted } => {
            if !is_full_path(&project) {
                return Err(
                    "A project is named by its full path, without “.” or “..” in it.".into(),
                );
            }
            change(path, |settings| {
                settings.project_trust.insert(project, trusted);
            })
        }
    }
}

/// Whether `project` is written as chats look it up and the list has it. An
/// answer under another spelling of the path would be listed and do nothing.
fn is_full_path(project: &str) -> bool {
    let path = Path::new(project);
    // Leaves out what a path can be written without, but for "..".
    let plain: PathBuf = path.components().collect();
    project.len() <= MAX_PATH_BYTES
        && path.is_absolute()
        && plain.as_os_str() == path.as_os_str()
        && !path.components().any(|part| part == Component::ParentDir)
        && !project.contains('\0')
}

fn change(
    path: &Path,
    change: impl FnOnce(&mut AppSettings),
) -> Result<Option<AppSettings>, String> {
    settings::change_file(path, readable, change).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProjectKind;
    use std::fs;

    /// Without projects, only the folders answered for are listed.
    fn apply(path: &Path, request: Request) -> Result<Reply, String> {
        super::apply(path, request).map(|settings| answers(settings, &[], None))
    }

    fn in_force(trusted: bool) -> InForce {
        InForce {
            trusted: Some(trusted),
            off_with: None,
        }
    }

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let version = settings::SETTINGS_SCHEMA_VERSION;
        fs::write(&path, format!("schema_version = {version}\n{text}")).unwrap();
        (directory, path)
    }

    fn set(project: &str, trusted: bool) -> Request {
        Request::SetProject {
            project: project.into(),
            trusted,
        }
    }

    #[test]
    fn an_answer_changes_nothing_else_in_the_file() {
        let (_directory, path) = file(
            "terminal_font_size = 15.0\ntrust_projects_in_chats = false\n\
             future_preference = \"kept\"\n\n[project_trust]\n\"/a\" = true\n\"/b\" = false\n",
        );
        let answers = |automatic, projects: &[(&str, bool)]| {
            Ok(Reply::Answers(Answers {
                automatic,
                projects: projects
                    .iter()
                    .map(|(project, trusted)| ((*project).to_owned(), in_force(*trusted)))
                    .collect(),
            }))
        };
        assert_eq!(
            apply(&path, Request::Read),
            answers(false, &[("/a", true), ("/b", false)])
        );
        assert_eq!(
            apply(&path, set("/a", false)),
            answers(false, &[("/a", false), ("/b", false)])
        );
        let all = [("/a", false), ("/b", false), ("/c", true)];
        assert_eq!(apply(&path, set("/c", true)), answers(false, &all));
        assert_eq!(
            apply(&path, Request::SetAutomatic(true)),
            answers(true, &all)
        );
        assert_eq!(apply(&path, Request::Read), answers(true, &all));
        assert_eq!(settings::load(&path).unwrap().terminal_font_size, 15.0);
        let written: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.get("future_preference"), Some(&"kept".into()));
    }

    #[test]
    fn a_computer_without_a_settings_file_answers_as_its_chats_start() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cagents/settings.toml");
        let defaults = Answers {
            automatic: true,
            projects: Default::default(),
        };
        assert_eq!(apply(&path, Request::Read), Ok(Reply::Answers(defaults)));
        assert!(!path.exists());
        apply(&path, set("/a", false)).unwrap();
        let saved = settings::load(&path).unwrap();
        assert_eq!(saved.trusts_project(Path::new("/a")), Some(false));
    }

    #[test]
    fn every_project_is_answered_for_with_what_its_chats_go_by() {
        let directory = tempfile::tempdir().unwrap();
        let outer = fs::canonicalize(directory.path()).unwrap().join("outer");
        let [inner, kept] = ["inner", "kept"].map(|name| outer.join(name));
        for folder in [&inner, &kept] {
            fs::create_dir_all(folder).unwrap();
        }
        let project = |repository: &Path| ModelProject {
            repository: repository.into(),
            name: "example".into(),
            kind: ProjectKind::Folder,
            ordinal: 0,
        };
        let settings = AppSettings {
            project_trust: [
                (outer.to_string_lossy().into_owned(), false),
                (kept.to_string_lossy().into_owned(), true),
                ("/gone/on".to_owned(), true),
            ]
            .into(),
            ..AppSettings::default()
        };
        let projects = [inner.as_path(), &kept, Path::new("/gone/unanswered")].map(project);
        let Reply::Answers(said) = answers(Some(settings), &projects, None) else {
            panic!("the settings can be used");
        };
        let off_with_outer = InForce {
            trusted: Some(false),
            off_with: Some(outer.to_string_lossy().into_owned()),
        };
        let expected = [
            (outer.as_path(), in_force(false)),
            // Off with the folder around it, though trusting is automatic.
            (inner.as_path(), off_with_outer),
            // Its own yes holds there.
            (kept.as_path(), in_force(true)),
            (Path::new("/gone/on"), in_force(true)),
            (Path::new("/gone/unanswered"), in_force(true)),
        ]
        .map(|(folder, answer)| (folder.to_string_lossy().into_owned(), answer));
        assert_eq!(said.projects, std::collections::BTreeMap::from(expected));
    }

    /// It is neither trusted nor off, and only a window that has no word for
    /// that is told off.
    #[test]
    fn a_project_nobody_answered_for_is_said_to_be_unanswered() {
        let directory = tempfile::tempdir().unwrap();
        let folder = fs::canonicalize(directory.path()).unwrap();
        let project = ModelProject {
            repository: folder.clone(),
            name: "example".into(),
            kind: ProjectKind::Folder,
            ordinal: 0,
        };
        let settings = AppSettings {
            trust_projects_in_chats: false,
            ..AppSettings::default()
        };
        let reply = answers(Some(settings), &[project], None);
        let folder = folder.to_string_lossy().into_owned();
        let unanswered = InForce {
            trusted: None,
            off_with: None,
        };
        assert_eq!(
            reply,
            Reply::Answers(Answers {
                automatic: false,
                projects: [(folder.clone(), unanswered)].into(),
            })
        );
        let off = v1::InForce {
            trusted: false,
            off_with: None,
        };
        assert_eq!(
            v1::Reply::from(reply),
            v1::Reply::Answers(v1::Answers {
                automatic: false,
                projects: [(folder, off)].into(),
            })
        );
        assert_eq!(v1::Reply::from(Reply::Unusable), v1::Reply::Unusable);
    }

    #[test]
    fn answers_that_cannot_be_used_are_neither_guessed_nor_replaced() {
        for text in [
            "trust_projects_in_chats = \"no\"",
            "project_trust = false",
            "[project_trust]\n\"/a\" = \"no\"",
            "trust_projects_in_chats = ",
        ] {
            let (_directory, path) = file(text);
            let before = fs::read(&path).unwrap();
            for request in [Request::Read, Request::SetAutomatic(false), set("/b", true)] {
                assert_eq!(apply(&path, request), Ok(Reply::Unusable), "{text}");
            }
            assert_eq!(fs::read(&path).unwrap(), before, "{text}");
        }
        // Another setting's value is no matter here.
        let (_directory, path) = file("sidebar_worktrees = 7");
        assert!(matches!(
            apply(&path, Request::SetAutomatic(false)),
            Ok(Reply::Answers(_))
        ));
    }

    #[test]
    fn a_project_is_named_by_its_full_path() {
        let (_directory, path) = file("");
        let before = fs::read(&path).unwrap();
        let long = format!("/{}", "a".repeat(MAX_PATH_BYTES));
        for project in [
            "",
            "project",
            "../project",
            "/work/../project",
            "/work/..",
            "/work/./project",
            "/work/.",
            "/work//project",
            "//work",
            "/work/",
            "/work\0",
            &long,
        ] {
            for trusted in [true, false] {
                let refused = apply(&path, set(project, trusted));
                assert!(refused.is_err(), "{project:?}: {refused:?}");
            }
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        for project in ["/work/..project", "/work/.git", "/work/a project"] {
            assert!(apply(&path, set(project, false)).is_ok(), "{project}");
        }
    }
}
