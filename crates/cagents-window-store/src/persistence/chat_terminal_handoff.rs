//! Resolve a replacement before entering the SQLite write transaction. The
//! daemon can still prove the transition after the original window disconnects.
use super::*;

impl StateStore {
    /// Save a window snapshot and consult the daemon only if a corrupt chat's
    /// normalized terminal owner would otherwise prevent an exact handoff.
    #[cfg(feature = "ui")]
    pub fn save_window_workspace(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        adoptions: &[TerminalPaneAdoption],
        restorations: &[TerminalPaneRestoration],
    ) -> Result<WorkspaceCommit> {
        use crate::control::{ControlClient, ControlError, IO_TIMEOUT};
        use std::time::Instant;

        let mut connection = None;
        self.save_workspace_resolving_handoffs(
            state,
            base,
            adoptions,
            restorations,
            |card, source, terminal| {
                let connected = connection.get_or_insert_with(|| {
                    let deadline = Instant::now() + IO_TIMEOUT;
                    let socket = crate::terminal::existing_daemon_socket_path().ok()?;
                    let stream =
                        crate::control::connect_control_socket(&socket, IO_TIMEOUT).ok()?;
                    let client = ControlClient::from_stream_with_deadline(stream, deadline).ok()?;
                    Some((client, deadline))
                });
                let Some((client, deadline)) = connected else {
                    return false;
                };
                match client.verify_chat_terminal_handoff(card, source, terminal, *deadline) {
                    Ok(()) => true,
                    Err(ControlError::Remote { .. }) => false,
                    Err(_) => {
                        *connected = None;
                        false
                    }
                }
            },
        )
    }

    pub(super) fn save_workspace_resolving_handoffs(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        adoptions: &[TerminalPaneAdoption],
        restorations: &[TerminalPaneRestoration],
        mut verify: impl FnMut(CardId, TerminalId, &TerminalSession) -> bool,
    ) -> Result<WorkspaceCommit> {
        let handoffs = self
            .unreadable_chat_handoff_candidates(state, base)?
            .into_iter()
            .filter(|(card, source, terminal)| verify(*card, *source, terminal))
            .map(|(card, source, _)| (card, source))
            .collect();
        self.save_workspace_with_terminal_panes_and_recovery(
            state,
            base,
            adoptions,
            restorations,
            None,
            &handoffs,
        )
    }

    fn unreadable_chat_handoff_candidates<'a>(
        &self,
        state: &'a WorkspaceState,
        base: SnapshotBase<'_>,
    ) -> Result<Vec<(CardId, TerminalId, &'a TerminalSession)>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let unrestored = &inner.offered_cards.unrestored;
        if unrestored.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = inner.connection.prepare_cached(
            "SELECT r.terminal_id, c.content_json
             FROM cards c JOIN terminal_recipes r USING (card_id)
             WHERE c.card_id = ?1 AND c.workspace_id = ?2 AND c.generation = ?3
               AND c.kind_tag = 'chat' AND r.terminal_id != ?4",
        )?;
        let workspace = state.id.to_string();
        let mut candidates = Vec::new();
        for card in &state.cards {
            let CardKind::Terminal(terminal) = &card.kind else {
                continue;
            };
            let Some(row) = unrestored.get(&card.id).filter(|row| {
                row.workspace == state.id && base.cards.get(&card.id) == Some(&row.generation)
            }) else {
                continue;
            };
            let evidence = query
                .query_row(
                    params![
                        card.id.to_string(),
                        workspace,
                        u64_to_i64(row.generation, "card generation")?,
                        terminal.id.to_string(),
                    ],
                    |row| Ok((column_bytes(row, 0)?, nullable_chat_content(row, 1)?)),
                )
                .optional()?;
            if let Some((source, content)) = evidence
                && ChatHandoffSource::decode(&content).is_none()
                && let Some(source) = std::str::from_utf8(&source)
                    .ok()
                    .and_then(|id| id.parse().ok())
            {
                candidates.push((card.id, source, terminal));
            }
        }
        Ok(candidates)
    }
}
