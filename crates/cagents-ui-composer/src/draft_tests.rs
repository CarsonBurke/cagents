use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use cagents::chat::PromptMode;
use cagents::model::CardId;
use cagents_ui_kit::editor_history::TextChange;
use cosmic::widget::text_editor::{Cursor, Position};

use crate::admission::{
    Admission, AppliedInput, Choice, ClipboardContent, ClipboardReply, Mutation, Receipt,
    RetryReason, Settled, Target,
};

fn target() -> Target {
    Target {
        card: CardId::new(),
        generation: 0,
    }
}

fn point(column: usize) -> Position {
    Position { line: 0, column }
}

fn caret() -> Cursor {
    Cursor {
        position: point(0),
        selection: None,
    }
}

fn insert(position: Position, text: &str) -> TextChange {
    TextChange {
        start: position,
        inserted: text.into(),
        removed: String::new(),
        removed_breaks: Vec::new(),
        inserted_breaks: Vec::new(),
    }
}

fn keep_caret(caret: Cursor, _: &TextChange) -> Option<Cursor> {
    Some(caret)
}

#[test]
fn a_send_while_the_chooser_is_open_does_not_follow_the_selection() {
    let mut draft = Admission::new(target());
    let chooser = draft.open_chooser(caret(), ()).unwrap();
    assert!(!draft.defer_send(PromptMode::Send, 0));
    let Choice::Stage(files) = draft.chooser_answered(chooser.ticket.clone(), true) else {
        panic!("selected files can stage");
    };
    assert!(matches!(
        draft.chooser_answered(chooser.ticket, false),
        Choice::Stale
    ));
    assert_eq!(
        draft.finish(
            Receipt::Files(files),
            |_| Ok(AppliedInput::AttachmentsOnly),
            keep_caret
        ),
        Settled::Applied {
            cleanup: Default::default(),
            ready: None
        },
    );
}

#[test]
fn exact_portal_receipt_still_releases_the_gate_after_editor_replacement() {
    let original = target();
    let mut draft = Admission::new(original);
    let cancelled = draft.open_chooser(caret(), ()).unwrap().ticket;
    let cleanup = draft.mutate(Mutation::Replace(original), keep_caret);
    assert_eq!(cleanup.cancelled, [cancelled.id()]);
    assert!(draft.chooser_open());
    assert!(draft.open_chooser(caret(), ()).is_none());
    assert!(matches!(
        draft.chooser_answered(cancelled.clone(), true),
        Choice::Revoked
    ));

    let current = draft.open_chooser(caret(), ()).unwrap().ticket;
    assert!(matches!(
        draft.chooser_answered(cancelled, true),
        Choice::Stale
    ));
    assert!(draft.chooser_open());
    assert!(matches!(
        draft.chooser_answered(current, false),
        Choice::Cancelled
    ));
    assert!(!draft.chooser_open());
}

struct Lease(Arc<AtomicBool>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn cancelling_a_staging_bookmark_does_not_wait_for_its_reply() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut draft = Admission::new(target());
    let old = draft.paste(caret(), Lease(cancelled.clone())).ticket;
    assert!(draft.defer_send(PromptMode::Send, 0));

    let cleanup = draft.mutate(Mutation::Text(&insert(point(0), "replacement")), |_, _| {
        None
    });
    assert_eq!(cleanup.cancelled, [old.id()]);
    assert_eq!(cleanup.retry.unwrap(), RetryReason::InsertionMoved);
    assert!(cancelled.load(Ordering::Relaxed));
    assert!(!draft.staging_contains(old.id()));
    assert_eq!(draft.staging_count(), 0);
    assert!(!draft.defer_send(PromptMode::Send, 0));

    let new = draft
        .drop_files(caret(), Lease(Arc::new(AtomicBool::new(false))))
        .ticket;
    assert!(draft.defer_send(PromptMode::Queue, 0));
    assert!(matches!(
        draft.clipboard_answered(old, ClipboardContent::ReadText),
        ClipboardReply::Stale
    ));
    let Settled::Applied {
        ready: Some(send), ..
    } = draft.finish(
        Receipt::Files(new),
        |_| Ok(AppliedInput::AttachmentsOnly),
        keep_caret,
    )
    else {
        panic!("the stale reply cannot consume the current queued Send")
    };
    assert_eq!(draft.resume_deferred(send), Some(PromptMode::Queue));
}

#[test]
fn the_latest_mode_wins_while_the_same_input_is_staging() {
    let mut draft = Admission::new(target());
    let input = draft.drop_files(caret(), ()).ticket;
    assert!(draft.defer_send(PromptMode::Steer, 7));
    assert!(draft.defer_send(PromptMode::Queue, 0));
    assert_eq!(draft.staging_count(), 1);
    let Settled::Applied {
        ready: Some(send), ..
    } = draft.finish(
        Receipt::Files(input),
        |_| Ok(AppliedInput::AttachmentsOnly),
        keep_caret,
    )
    else {
        panic!("the input releases the latest explicit action");
    };
    assert!(!draft.defer_send(PromptMode::Steer, 8));
    assert_eq!(draft.resume_deferred(send), Some(PromptMode::Queue));
}

#[test]
fn an_image_receipt_releases_only_one_intent_for_its_original_turn() {
    let mut draft = Admission::new(target());
    let paste = draft.paste(caret(), ()).ticket;
    let ClipboardReply::SaveImage(image) =
        draft.clipboard_answered(paste.clone(), ClipboardContent::SaveImage)
    else {
        panic!("the clipboard supplies an image");
    };
    assert_eq!(draft.image_saves(), 1);
    assert!(draft.defer_send(PromptMode::Steer, 7));
    let Settled::Applied {
        ready: Some(send), ..
    } = draft.finish(
        Receipt::Image(image.clone()),
        |_| Ok(AppliedInput::AttachmentsOnly),
        keep_caret,
    )
    else {
        panic!("the image settles the input");
    };
    assert_eq!(draft.image_saves(), 0);
    assert_eq!(draft.ready_mode(&send), Some(PromptMode::Steer));
    assert_eq!(draft.ready_steer_turn(&send), Some(7));
    assert_eq!(draft.resume_deferred(send), Some(PromptMode::Steer));
    assert_eq!(
        draft.finish(
            Receipt::Image(image),
            |_| panic!("duplicate receipt"),
            keep_caret
        ),
        Settled::Stale
    );
    assert!(!draft.has_pending_send());
}

#[test]
fn the_chooser_invalidates_an_unconsumed_ready_send() {
    let mut draft = Admission::new(target());
    let files = draft.drop_files(caret(), ()).ticket;
    assert!(draft.defer_send(PromptMode::Send, 0));
    let Settled::Applied {
        ready: Some(send), ..
    } = draft.finish(
        Receipt::Files(files),
        |_| Ok(AppliedInput::AttachmentsOnly),
        keep_caret,
    )
    else {
        panic!("files settled the pending input");
    };
    let chooser = draft.open_chooser(caret(), ()).unwrap();
    assert_eq!(chooser.retry, Some(RetryReason::OpenedChooser));
    assert!(matches!(
        draft.chooser_answered(chooser.ticket, false),
        Choice::Cancelled
    ));
    assert_eq!(draft.resume_deferred(send), None);
}

#[test]
fn same_caret_inputs_keep_initiation_order_regardless_of_completion_order() {
    for reversed in [false, true] {
        let mut draft = Admission::new(target());
        let mut pending = [
            (draft.drop_files(caret(), ()).ticket, "first"),
            (draft.drop_files(caret(), ()).ticket, "second"),
        ];
        if reversed {
            pending.reverse();
        }
        let mut buffer = String::new();
        for (ticket, text) in pending {
            assert_eq!(
                draft.finish(
                    Receipt::Files(ticket),
                    |cursor| {
                        buffer.insert_str(cursor.position.column, text);
                        Ok(AppliedInput::Text(insert(cursor.position, text)))
                    },
                    keep_caret
                ),
                Settled::Applied {
                    cleanup: Default::default(),
                    ready: None
                }
            );
        }
        assert_eq!(buffer, "firstsecond");
    }
}
