//! Resolve wire snapshots against a client's previously published grid.

use std::sync::Arc;

use cagents::terminal::{
    RenderSnapshot, RowSnapshot,
    ipc::{SnapshotContent, TerminalSnapshot, WireRowDelta},
};

/// Why a receiver could not apply a delta and needs a full repaint instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotApplyError {
    /// The receiver's current generation is not the delta's base.
    BaseMismatch { expected: u64, actual: u64 },
    /// The grid was resized, so row indices do not refer to the same rows.
    DimensionsChanged,
    /// A row index is outside the advertised grid.
    RowOutOfRange { index: u16, rows: u16 },
}

/// Resolves this repaint against the receiver's current snapshot.
///
/// Applying a delta clones the row pointer list and replaces the changed
/// entries, so an unchanged row costs one atomic increment instead of a
/// full row rebuild.
pub fn apply_snapshot(
    snapshot: TerminalSnapshot,
    current: Option<&RenderSnapshot>,
) -> Result<RenderSnapshot, SnapshotApplyError> {
    let TerminalSnapshot {
        generation,
        activity,
        columns,
        rows,
        foreground,
        background,
        cursor,
        scroll,
        content,
        detached,
    } = snapshot;
    let lines = match content {
        SnapshotContent::Full { lines } => lines
            .into_iter()
            .map(|row| Arc::new(RowSnapshot::from(row)))
            .collect::<Vec<_>>(),
        SnapshotContent::Delta {
            base_generation,
            rows: changed,
        } => {
            let base = current.ok_or(SnapshotApplyError::BaseMismatch {
                expected: base_generation,
                actual: 0,
            })?;
            if base.generation != base_generation {
                return Err(SnapshotApplyError::BaseMismatch {
                    expected: base_generation,
                    actual: base.generation,
                });
            }
            if base.columns != columns || base.rows != rows {
                return Err(SnapshotApplyError::DimensionsChanged);
            }
            let mut lines = base.lines.as_ref().to_vec();
            for WireRowDelta { index, row } in changed {
                let slot = lines
                    .get_mut(usize::from(index))
                    .ok_or(SnapshotApplyError::RowOutOfRange { index, rows })?;
                *slot = Arc::new(RowSnapshot::from(row));
            }
            lines
        }
    };

    Ok(RenderSnapshot {
        generation,
        activity,
        columns,
        rows,
        foreground: foreground.into(),
        background: background.into(),
        cursor: cursor.map(Into::into),
        scroll,
        lines: lines.into(),
        detached,
    })
}

#[cfg(test)]
mod tests;
