//! Device editor requests compare both text and its exact file incarnation.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{fs_safety::FileRevision, terminal_ipc::capabilities::Capability};

/// The named operation is required on every save, including the first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read {
        root: PathBuf,
        path: PathBuf,
    },
    Write {
        root: PathBuf,
        path: PathBuf,
        expected: String,
        revision: FileRevision,
        content: String,
    },
}

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: Capability = Capability::DeviceEditorFile;
    type Reply = Reply;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Reply {
    Read(Loaded),
    Saved(Saved),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Loaded {
    pub text: String,
    pub revision: Option<FileRevision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub revision: Option<FileRevision>,
    pub durability_error: Option<String>,
}

#[cfg(feature = "host")]
pub fn execute(request: Request) -> Result<Reply, String> {
    match request {
        Request::Read { root, path } => {
            let root = crate::fs_safety::Root::open(&root).map_err(|error| error.to_string())?;
            let (text, revision) = super::read_editor_text(&root, &path)?;
            Ok(Reply::Read(Loaded {
                text,
                revision: Some(revision),
            }))
        }
        Request::Write {
            root,
            path,
            expected,
            revision,
            content,
        } => super::write_editor_text(
            &root,
            &path,
            &expected,
            Some(revision),
            &content,
            crate::fs_safety::sync_directory,
        )
        .map(Reply::Saved),
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    #[test]
    fn an_external_replacement_with_identical_bytes_invalidates_the_editor_revision() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path().to_owned();
        let path = PathBuf::from("draft.txt");
        std::fs::write(root.join(&path), "original").unwrap();
        let Reply::Read(before) = execute(Request::Read {
            root: root.clone(),
            path: path.clone(),
        })
        .unwrap() else {
            panic!("the editor needs the current text and revision");
        };
        std::fs::write(root.join("replacement"), "original").unwrap();
        std::fs::rename(root.join("replacement"), root.join(&path)).unwrap();
        let refusal = execute(Request::Write {
            root: root.clone(),
            path: path.clone(),
            expected: before.text,
            revision: before.revision.unwrap(),
            content: "late edit".into(),
        })
        .unwrap_err();
        assert!(refusal.contains("file changed on the device"));
        assert_eq!(
            std::fs::read_to_string(root.join(path)).unwrap(),
            "original"
        );
    }
}
