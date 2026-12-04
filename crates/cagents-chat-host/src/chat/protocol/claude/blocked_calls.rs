//! Calls Claude Code's permission check blocked. Its advisory is the only
//! record of a block whose result is just the reason, such as "Pushing needs
//! your approval", and the transcript does not keep it.
use super::{ScopedId, saved};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

#[derive(Debug, Deserialize, Serialize)]
struct Blocked {
    /// The call that started the subagent making this call, if one did.
    parent: Option<String>,
    id: String,
}

impl saved::Fact for Blocked {
    const KIND: &'static str = saved::BLOCKED_CALLS;
    const LABEL: &'static str = "Claude blocked call";
    fn validate_scope(scope: &str) -> Result<(), String> {
        super::validate_id(scope)
    }
    fn identity(&self) -> String {
        serde_json::json!([self.parent, self.id]).to_string()
    }
}

pub(super) fn save(
    root: &Path,
    session: &str,
    call: &ScopedId,
    source: Option<&saved::Source>,
) -> io::Result<()> {
    saved::save(
        root,
        session,
        &Blocked {
            parent: call.parent.clone(),
            id: call.id.clone(),
        },
        source,
    )
}

pub(super) fn load(root: &Path, session: &str) -> io::Result<Vec<ScopedId>> {
    Ok(saved::load::<Blocked>(root, session)?
        .into_iter()
        .map(|call| ScopedId::new(call.parent.as_deref(), &call.id))
        .collect())
}
