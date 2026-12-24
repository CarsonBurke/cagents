use super::*;
use std::io::Cursor;

use cagents::{
    model::{
        BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalId,
        TerminalOutputActivity,
    },
    terminal::{
        CellSnapshot, CellText, Rgb, ScrollSnapshot,
        ipc::{PROTOCOL_VERSION, ServerEnvelope, ServerMessage, read_frame, write_frame},
    },
};

#[test]
fn scroll_only_deltas_survive_the_wire_without_replacing_grid_rows() {
    let base = grid(1, &["ab"]);
    let next = RenderSnapshot {
        generation: 2,
        scroll: ScrollSnapshot {
            total: 100,
            offset: 40,
            len: 1,
            alternate_screen: false,
            mouse_tracking: true,
            bracketed_paste: false,
            pruned: 0,
        },
        ..base.clone()
    };
    let delta = TerminalSnapshot::diff(&next, &base);
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &delta).unwrap();
    let wire: TerminalSnapshot = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    let applied = apply_snapshot(wire, Some(&base)).unwrap();
    assert_eq!(applied.scroll, next.scroll);
    assert!(Arc::ptr_eq(&applied.lines[0], &base.lines[0]));
    assert_eq!(
        apply_snapshot(TerminalSnapshot::full(&next), None)
            .unwrap()
            .scroll,
        next.scroll
    );
}

fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(session),
        boot_id: BootId::new(boot),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}
#[test]
fn activity_survives_full_and_unchanged_row_delta_snapshots() {
    let mut base = grid(1, &["ab"]);
    base.activity = Some(TerminalOutputActivity {
        sequence: 10,
        last_output_at_unix_ms: 100,
    });
    let full = TerminalSnapshot::full(&base);
    let restored = apply_snapshot(full, None).unwrap();
    assert_eq!(restored.activity, base.activity);
    let next = RenderSnapshot {
        generation: 2,
        activity: Some(TerminalOutputActivity {
            sequence: 11,
            last_output_at_unix_ms: 101,
        }),
        ..base.clone()
    };
    let delta = TerminalSnapshot::diff(&next, &restored);
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &delta).unwrap();
    let wire: TerminalSnapshot = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    let applied = apply_snapshot(wire, Some(&restored)).unwrap();
    assert_eq!(applied.activity, next.activity);
    assert_eq!(applied.lines, restored.lines);
}

#[test]
fn a_repaint_round_trips_through_the_binary_codec() {
    let snapshot = grid(7, &["ab", "cd"]);
    let wire = TerminalSnapshot::full(&snapshot);
    let mut bytes = Vec::new();
    write_frame(
        &mut bytes,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: proof("session", "boot", "incarnation"),
            message: ServerMessage::Snapshot {
                terminal_id: TerminalId::new(),
                snapshot: wire.clone(),
            },
        },
    )
    .unwrap();
    let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    let ServerMessage::Snapshot {
        snapshot: decoded, ..
    } = decoded.message
    else {
        panic!("expected a snapshot");
    };
    assert_eq!(decoded, wire);
    assert_eq!(apply_snapshot(decoded, None).unwrap(), snapshot);
}

#[test]
fn a_delta_carries_only_the_rows_whose_arc_changed() {
    let base = grid(7, &["ab", "cd"]);
    // Rebuild row 1 only, exactly as `VisualResources::capture` does for a
    // row Ghostty marked dirty, and share row 0's `Arc`.
    let mut lines = base.lines.as_ref().to_vec();
    lines[1] = Arc::new(row("ef"));
    let next = RenderSnapshot {
        generation: 8,
        lines: lines.into(),
        ..base.clone()
    };

    let delta = TerminalSnapshot::diff(&next, &base);
    let SnapshotContent::Delta {
        base_generation,
        rows,
    } = &delta.content
    else {
        panic!("expected a delta");
    };
    assert_eq!(*base_generation, 7);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].index, 1);

    let applied = apply_snapshot(delta, Some(&base)).unwrap();
    assert_eq!(applied, next);
    // The unchanged row must be shared, not rebuilt: that sharing is the
    // entire point of sending a delta.
    assert!(Arc::ptr_eq(&applied.lines[0], &base.lines[0]));
}

#[test]
fn an_unapplicable_delta_is_rejected_rather_than_misapplied() {
    let base = grid(7, &["ab", "cd"]);
    let mut lines = base.lines.as_ref().to_vec();
    lines[1] = Arc::new(row("ef"));
    let next = RenderSnapshot {
        generation: 8,
        lines: lines.into(),
        ..base.clone()
    };
    let delta = TerminalSnapshot::diff(&next, &base);

    assert!(matches!(
        apply_snapshot(delta.clone(), None),
        Err(SnapshotApplyError::BaseMismatch { expected: 7, .. })
    ));

    let stale = RenderSnapshot {
        generation: 6,
        ..base.clone()
    };
    assert!(matches!(
        apply_snapshot(delta.clone(), Some(&stale)),
        Err(SnapshotApplyError::BaseMismatch {
            expected: 7,
            actual: 6
        })
    ));

    let resized = RenderSnapshot {
        columns: 3,
        ..base.clone()
    };
    assert!(matches!(
        apply_snapshot(delta, Some(&resized)),
        Err(SnapshotApplyError::DimensionsChanged)
    ));
}

#[test]
fn a_resize_or_detach_forces_a_full_repaint() {
    let base = grid(7, &["ab", "cd"]);
    let resized = grid(8, &["abc", "def"]);
    assert!(matches!(
        TerminalSnapshot::diff(&resized, &base).content,
        SnapshotContent::Full { .. }
    ));

    let detached = RenderSnapshot {
        generation: 8,
        detached: true,
        ..base.clone()
    };
    assert!(matches!(
        TerminalSnapshot::diff(&detached, &base).content,
        SnapshotContent::Full { .. }
    ));
}

fn row(text: &str) -> RowSnapshot {
    RowSnapshot {
        wrapped: false,
        hyperlinks: Vec::new(),
        cells: text
            .chars()
            .map(|character| CellSnapshot {
                text: CellText::new(&character.to_string()),
                ..CellSnapshot::default()
            })
            .collect(),
    }
}

fn grid(generation: u64, rows: &[&str]) -> RenderSnapshot {
    RenderSnapshot {
        generation,
        activity: None,
        columns: rows.first().map_or(0, |first| first.chars().count() as u16),
        rows: rows.len() as u16,
        foreground: Rgb::default(),
        background: Rgb::default(),
        cursor: None,
        scroll: ScrollSnapshot::default(),
        lines: rows
            .iter()
            .map(|text| Arc::new(row(text)))
            .collect::<Vec<_>>()
            .into(),
        detached: false,
    }
}
