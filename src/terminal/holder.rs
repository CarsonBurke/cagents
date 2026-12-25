//! Discovery evidence for terminal holders. Only process identities go to disk;
//! recipes and transient execution settings stay in the holder's memory.

#[cfg(any(feature = "host", test, feature = "test-support"))]
use serde::{Deserialize, Serialize};

pub mod cleanup;

pub use crate::daemon::holder_registry::{Process, Record};
#[cfg(any(feature = "host", test, feature = "test-support"))]
use crate::model::{BootId, TerminalId, TerminalSession};

#[cfg(feature = "host")]
pub fn directory() -> Result<std::path::PathBuf, String> {
    crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Terminal)
}

pub use crate::daemon::holder_registry::socket;
#[cfg(feature = "host")]
pub use crate::daemon::holder_registry::{execution_record, typed};

#[cfg(feature = "host")]
pub fn evidence(socket: &std::path::Path) -> Result<Option<Record>, String> {
    crate::daemon::holder_registry::evidence(socket, crate::daemon::holder_registry::Kind::Terminal)
}

#[cfg(all(feature = "host", any(test, feature = "test-support")))]
pub fn discover(directory: &std::path::Path, boot: &BootId) -> Result<Vec<Record>, String> {
    crate::daemon::holder_registry::discover(
        directory,
        boot,
        crate::daemon::holder_registry::Kind::Terminal,
    )
}

#[cfg(any(feature = "host", test, feature = "test-support"))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recovery {
    pub source: TerminalSession,
    pub previous_sources: Vec<TerminalSession>,
    pub relaunches: Vec<super::ipc::UpgradeRelaunch>,
    pub options: super::TerminalSpawnOptions,
    pub execution_environment: Option<super::ipc::ChatExecutionEnvironment>,
    /// The actual restart recipe retained by this original holder. It must
    /// survive adoption even when the published source is a fresh/shell tuple.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_recipe: Option<crate::model::LaunchRecipe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_history: Option<crate::upgrade::handoff::TerminalHistory>,
    /// What the terminal was allowed when it started, which a daemon that
    /// takes it over can't read again: its agent can have edited the settings.
    /// Absent from an earlier version's holder and for a program that is no
    /// agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_ceiling: Option<crate::agent_execution::permission::LaunchedCeiling>,
}

#[cfg(any(feature = "host", test, feature = "test-support"))]
impl Recovery {
    #[cfg(feature = "host")]
    pub fn compact_history(mut self) -> Result<Self, String> {
        if self.archived_history.is_none() && self.previous_sources.len() > 1 {
            let store = crate::upgrade::handoff::Store::discover()?;
            let archived =
                store.archive_holder_history(&self.previous_sources, &self.relaunches)?;
            let immediate = self.previous_sources.pop().expect("checked history length");
            self.previous_sources.clear();
            self.previous_sources.push(immediate);
            self.relaunches.clear();
            self.archived_history = Some(archived);
        }
        Ok(self)
    }

    #[cfg(feature = "host")]
    pub fn transfer_history_from(mut self, current: &Self) -> Result<Self, String> {
        let Some(prior) = &current.archived_history else {
            return self.compact_history();
        };
        if self.source == current.source {
            self.previous_sources.clone_from(&current.previous_sources);
            self.relaunches.clear();
            self.archived_history.clone_from(&current.archived_history);
            return Ok(self);
        }
        let immediate = self
            .previous_sources
            .pop()
            .filter(|source| *source == current.source)
            .ok_or("The proposed terminal owner lacks its exact immediate source")?;
        let store = crate::upgrade::handoff::Store::discover()?;
        self.archived_history = Some(store.extend_holder_history(prior, &immediate)?);
        self.previous_sources.clear();
        self.previous_sources.push(immediate);
        self.relaunches.clear();
        Ok(self)
    }

    #[cfg(feature = "host")]
    pub fn preserves_history(&self, current: &Self) -> Result<bool, String> {
        if let (Some(reference), Some(prior)) = (&self.archived_history, &current.archived_history)
        {
            let unchanged = reference == prior
                && self.source.same_ownership(&current.source)
                && self.previous_sources.len() == current.previous_sources.len()
                && self
                    .previous_sources
                    .iter()
                    .zip(&current.previous_sources)
                    .all(|(next, known)| next.same_ownership(known));
            if unchanged || self.source == current.source {
                return Ok(unchanged);
            }
            let store = crate::upgrade::handoff::Store::observe_existing()?
                .ok_or("The terminal holder lineage store is missing")?;
            let immediate = self
                .previous_sources
                .last()
                .ok_or("The terminal holder lineage is missing its immediate source")?;
            return Ok(immediate.same_ownership(&current.source)
                && store.verifies_holder_edge(reference, prior, immediate)?);
        }

        // One migration from a legacy inline holder or an old rollback
        // reader still has the fixed size limit of its original protocol.
        let next = self.clone().with_history()?;
        let current = current.clone().with_history()?;
        Ok(current.previous_sources.iter().all(|known| {
            next.previous_sources
                .iter()
                .any(|source| source.same_ownership(known))
        }))
    }

    #[cfg(feature = "host")]
    pub fn with_history(mut self) -> Result<Self, String> {
        if let Some(reference) = self.archived_history.take() {
            let store = crate::upgrade::handoff::Store::observe_existing()?
                .ok_or("The terminal holder lineage store is missing")?;
            let (sources, relaunches) = store.read_terminal_history(&reference)?;
            if self.previous_sources.len() != 1
                || sources.last() != self.previous_sources.first()
                || sources.iter().any(|source| {
                    source.id != self.source.id
                        || source.continuity.live_proof().is_none_or(|proof| {
                            !proof.is_complete()
                                || self
                                    .source
                                    .continuity
                                    .live_proof()
                                    .is_none_or(|owner| proof.boot_id != owner.boot_id)
                        })
                })
                || relaunches.iter().any(|accepted| {
                    accepted.source != self.source && !sources.contains(&accepted.source)
                })
            {
                return Err(
                    "Archived terminal lineage differs from the holder's issued edge".into(),
                );
            }
            self.previous_sources = sources;
            self.relaunches = relaunches;
        }
        Ok(self)
    }

    #[cfg(feature = "host")]
    pub fn legacy_history(
        &self,
        record: &Record,
    ) -> Result<Option<Option<crate::upgrade::handoff::TerminalHistory>>, String> {
        crate::upgrade::handoff::Store::read_holder_lineage_binding(
            record,
            cleanup::digest(&self.source)?,
        )
    }

    #[cfg(feature = "host")]
    pub fn bind_legacy_history(&self, record: &Record) -> Result<(), String> {
        crate::upgrade::handoff::Store::discover()?.write_holder_lineage_binding(
            record,
            cleanup::digest(&self.source)?,
            &self.archived_history,
        )
    }

    pub fn validate(&self, boot: &BootId, terminal: TerminalId) -> Result<(), String> {
        let proof = self
            .source
            .continuity
            .live_proof()
            .filter(|proof| proof.is_complete() && &proof.boot_id == boot)
            .ok_or("holder has no complete ownership proof for this boot")?;
        if self.source.id != terminal
            || self.previous_sources.len() > 1024
            || self.archived_history.is_some()
                && (self.previous_sources.len() != 1 || !self.relaunches.is_empty())
            || self.previous_sources.iter().any(|source| {
                source.id != terminal
                    || source
                        .continuity
                        .live_proof()
                        .is_none_or(|old| !old.is_complete() || old.boot_id != proof.boot_id)
            })
        {
            return Err("holder has inconsistent terminal lineage".into());
        }
        if let Some(recipe) = &self.execution_recipe
            && crate::upgrade::exact_conversation(recipe).is_none()
        {
            return Err("holder has inconsistent exact restart execution".into());
        }
        Ok(())
    }
}
