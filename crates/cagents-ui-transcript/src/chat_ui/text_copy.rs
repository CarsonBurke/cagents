//! The order in which copies reach the clipboard, and what a copy control
//! shows.
//!
//! Every surface's copy takes a turn in one process-wide order: starting a
//! copy supersedes older ones, including reads still in flight, and a copy
//! checks it is still the newest when the shell writes to the clipboard.
use crate::design;
use cagents::chat;
use cagents_ui_kit::interaction;
use cagents_ui_kit::ui_controls::{FadeText, Icon};
use cosmic::app::Task;
use cosmic::{Element, iced};
use iced::runtime::clipboard::WriteResult;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// What a copy control shows: ready to copy, that it just copied, or why it
/// didn't. Pressing it again is how a refused copy is retried.
#[derive(Debug, Clone, Default)]
pub enum CopyState {
    #[default]
    Ready,
    Copied,
    Refused(Arc<str>),
}

impl CopyState {
    pub fn icon(&self) -> Icon {
        match self {
            Self::Ready => Icon::Copy,
            Self::Copied => Icon::Check,
            Self::Refused(_) => Icon::Warning,
        }
    }

    /// Whether the control has something to say, and so stays in view while
    /// it says it.
    pub fn is_telling(&self) -> bool {
        !matches!(self, Self::Ready)
    }

    /// The control's accessible name: `ready` until a copy is made from it,
    /// then what that copy did. Why one didn't is in [`Self::said`].
    pub fn label(&self, ready: &'static str) -> &'static str {
        match self {
            Self::Ready => ready,
            Self::Copied => "Copied",
            Self::Refused(_) => "Copy again",
        }
    }

    /// What the control says beside itself: that it copied, or why it
    /// didn't. Text is announced as it appears, so a reader who can't see the
    /// icon change hears it too.
    pub fn said<Message: 'static>(&self) -> Option<Element<'static, Message>> {
        match self {
            Self::Ready => None,
            Self::Copied => Some(
                design::caption("Copied")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            ),
            // One line, in the control's own row: a refusal that wrapped
            // would draw over the text it was copying in a narrow pane. The
            // whole of it is in the tooltip.
            Self::Refused(refusal) => Some(interaction::tooltip(
                FadeText::caption(refusal.to_string())
                    .class(cosmic::theme::Text::Custom(design::warning_text)),
                refusal.to_string(),
            )),
        }
    }
}

/// Whether the text `captured` copies can still be read from `current`: the
/// same cache, scope, token and revision, holding at least as many bytes.
/// Text appended since the capture keeps it valid; a rewrite does not.
pub fn compatible(captured: &chat::TextCopySource, current: &chat::TextCopySource) -> bool {
    captured.cache == current.cache
        && captured.scope == current.scope
        && captured.token == current.token
        && captured.revision == current.revision
        && captured.bytes <= current.bytes
}

/// All production UI surfaces share one clipboard intent context. An
/// [`Intent`] owns its context, so its task and clipboard action never depend
/// on thread-local state.
#[derive(Clone, Debug, Default)]
struct Context {
    clipboard: Order,
    /// The primary selection's own order: selecting text supersedes what was
    /// selected before it and never a copy.
    primary: Order,
}

/// Which of the writes to one place is the newest.
#[derive(Clone, Debug, Default)]
struct Order(Arc<AtomicU64>);

impl Order {
    fn advance(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn is_current(&self, intent: u64) -> bool {
        self.0.load(Ordering::Relaxed) == intent
    }
}

fn current_context() -> Context {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(context) = TEST_CONTEXT.with(|slot| slot.borrow().clone()) {
        return context;
    }
    static PROCESS: std::sync::OnceLock<Context> = std::sync::OnceLock::new();
    PROCESS.get_or_init(Context::default).clone()
}

/// Supersedes every copy in flight. Call it before any clipboard write that
/// does not go through an [`Intent`], so an older read cannot overwrite it.
pub fn invalidate() {
    current_context().clipboard.advance();
}

/// A copy whose clipboard contents are produced later, off the UI thread.
/// Starting one supersedes older copies, and any newer copy (including a
/// widget's own selection copy) supersedes it.
#[derive(Clone, Debug)]
pub struct Intent {
    order: Order,
    intent: u64,
}

impl Intent {
    pub fn begin() -> Self {
        Self::next_in(current_context().clipboard)
    }

    /// Text for the primary selection, which a middle click pastes: only
    /// selecting more text supersedes it, and it supersedes no copy.
    pub fn begin_primary() -> Self {
        Self::next_in(current_context().primary)
    }

    fn next_in(order: Order) -> Self {
        let intent = order.advance();
        Self { order, intent }
    }

    /// Whether nothing has started since this one in its order.
    pub fn is_current(&self) -> bool {
        self.order.is_current(self.intent)
    }

    /// Makes `text` what a middle click pastes, if this is still the newest
    /// selection.
    pub fn write_primary<Message: Send + 'static>(self, text: String) -> Task<Message> {
        if self.is_current() {
            iced::runtime::clipboard::write_primary(text).map(cosmic::Action::App)
        } else {
            Task::none()
        }
    }

    /// Writes already resolved text if this is still the newest copy when
    /// the windowing shell writes to the clipboard.
    pub fn write_literal<Message: Send + 'static>(self, text: String) -> Task<Message> {
        iced::runtime::clipboard::write_if(text, move || self.is_current()).map(cosmic::Action::App)
    }

    /// Writes `text` as [`Self::write_literal`] does, and produces what became
    /// of it. A write that a newer copy superseded produces nothing.
    pub fn write_reported(&self, text: String) -> iced::Task<WriteResult> {
        let intent = self.clone();
        iced::runtime::clipboard::write_if_result(text, move || intent.is_current())
    }

    /// Writes `contents` as [`Self::write_reported`] does text.
    pub fn write_data(
        &self,
        contents: impl iced::clipboard::mime::AsMimeTypes + Send + Sync + 'static,
    ) -> iced::Task<WriteResult> {
        let intent = self.clone();
        iced::runtime::clipboard::write_data_if_result(contents, move || intent.is_current())
    }

    /// Defers making a string from `text` until the task is polled.
    fn write_shared<Message: Send + 'static>(self, text: Arc<str>) -> Task<Message> {
        iced::Task::done(()).then(move |_| {
            if self.is_current() {
                self.clone().write_literal(text.to_string())
            } else {
                Task::none()
            }
        })
    }

    /// Checks the source when the task is polled and the copy order again when
    /// the shell writes, then hands `written` the outcome. If the source
    /// changed, `stale` handles the read as if the change had come first.
    pub fn write_text<Message: Send + 'static>(
        self,
        text: String,
        authority_is_current: impl Fn() -> bool + Send + 'static,
        stale: impl FnOnce(String) -> Message + Send + 'static,
        written: impl FnMut(WriteResult) -> Message + Send + 'static,
    ) -> Task<Message> {
        let mut pending = Some((text, stale, written));
        iced::Task::done(()).then(move |_| {
            let Some((text, stale, mut written)) = pending.take() else {
                return Task::none();
            };
            if !self.is_current() {
                Task::none()
            } else if authority_is_current() {
                self.write_reported(text)
                    .map(move |result| cosmic::Action::App(written(result)))
            } else {
                cosmic::task::message(stale(text))
            }
        })
    }
}

/// Writes `text` as a new copy, superseding older ones. The caller retains
/// immutable shared text, never a view-time `String`, and the string is made
/// only when the copy task is polled.
pub fn write_shared_literal<Message: Send + 'static>(text: Arc<str>) -> Task<Message> {
    Intent::begin().write_shared(text)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_CONTEXT: std::cell::RefCell<Option<Context>> = const { std::cell::RefCell::new(None) };
}

/// Restores, when dropped, the copy order [`isolated_context`] replaced. It
/// cannot move to another thread.
#[cfg(any(test, feature = "test-support"))]
pub struct TestContext {
    previous: Option<Context>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Gives this thread its own copy order until the guard is dropped. Scope only
/// UI event entry points; asynchronous work keeps the context its intent
/// captured.
#[cfg(any(test, feature = "test-support"))]
pub fn isolated_context() -> TestContext {
    TestContext {
        previous: TEST_CONTEXT.with(|slot| slot.replace(Some(Context::default()))),
        _thread: std::marker::PhantomData,
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestContext {
    fn drop(&mut self) {
        TEST_CONTEXT.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each state names itself to a reader who can't see its icon.
    #[test]
    fn a_copy_control_names_what_its_copy_did() {
        assert_eq!(CopyState::Ready.label("Copy this block"), "Copy this block");
        assert!(CopyState::Ready.said::<()>().is_none() && !CopyState::Ready.is_telling());
        assert_eq!(CopyState::Copied.label("Copy this block"), "Copied");
        assert!(CopyState::Copied.said::<()>().is_some() && CopyState::Copied.is_telling());
        let refused = CopyState::Refused(chat::TEXT_COPY_UNAVAILABLE.into());
        assert_eq!(refused.label("Copy this block"), "Copy again");
        assert_eq!(refused.icon(), Icon::Warning);
        assert!(refused.said::<()>().is_some() && refused.is_telling());
    }

    #[test]
    fn appended_prefix_is_valid_but_rewrite_scope_and_cache_changes_are_not() {
        let captured = chat::TextCopySource {
            cache: uuid::Uuid::new_v4(),
            scope: chat::TextCopyScope::Conversation,
            token: 1,
            revision: 2,
            bytes: 300 * 1024,
        };
        let mut current = captured.clone();
        current.bytes += 15;
        assert!(compatible(&captured, &current));
        current.revision += 1;
        assert!(!compatible(&captured, &current));
        current = captured.clone();
        current.scope = chat::TextCopyScope::Subagent {
            id: "same-id".into(),
        };
        assert!(!compatible(&captured, &current));
        current = captured.clone();
        current.cache = uuid::Uuid::new_v4();
        assert!(!compatible(&captured, &current));
        current = captured.clone();
        current.bytes -= 1;
        assert!(!compatible(&captured, &current));
    }

    #[test]
    fn isolated_contexts_do_not_cancel_each_other_and_captured_context_survives_thread_change() {
        use iced::futures::StreamExt;
        let _scope = isolated_context();
        let first = Intent::begin();
        {
            let _other_scope = isolated_context();
            invalidate();
            assert!(first.is_current());
        }
        let task: Task<()> = first.clone().write_text(
            "first context source".into(),
            || true,
            |_| unreachable!("the source is current"),
            |_| (),
        );
        let copied = std::thread::spawn(move || {
            // This thread has no injected context. The task must use its
            // captured first context rather than the process default.
            iced::futures::executor::block_on(async {
                let mut effects = iced::runtime::task::into_stream(task).unwrap();
                match effects.next().await {
                    Some(iced::runtime::Action::Clipboard(
                        iced::runtime::clipboard::Action::WriteIf {
                            contents,
                            is_current,
                            ..
                        },
                    )) => is_current().then_some(contents),
                    _ => None,
                }
            })
        })
        .join()
        .unwrap();
        assert_eq!(copied.as_deref(), Some("first context source"));
        invalidate();
        assert!(
            !first.is_current(),
            "the restored shared UI context must cancel its own request"
        );
    }

    #[test]
    fn a_newer_copy_cancels_text_already_queued_for_the_clipboard() {
        use iced::futures::StreamExt;
        use iced::runtime::{Action, clipboard};
        let _scope = isolated_context();
        let shared: Task<()> = write_shared_literal("older".into());
        let poll = |task| {
            iced::futures::executor::block_on(
                iced::runtime::task::into_stream(task).unwrap().next(),
            )
        };
        let shared = poll(shared);
        let read: Task<()> = Intent::begin().write_text(
            "older read".into(),
            || true,
            |_| unreachable!("the source is current"),
            |_| (),
        );
        let read = poll(read);
        invalidate();
        for effect in [shared, read] {
            let Some(Action::Clipboard(clipboard::Action::WriteIf { is_current, .. })) = effect
            else {
                panic!("the task must queue a guarded clipboard action");
            };
            assert!(!is_current());
        }
    }

    #[test]
    fn a_selection_supersedes_the_one_before_it_and_no_copy() {
        let _scope = isolated_context();
        let copy = Intent::begin();
        let first = Intent::begin_primary();
        let second = Intent::begin_primary();
        assert!(copy.is_current() && !first.is_current());
        invalidate();
        assert!(!copy.is_current() && second.is_current());
        let task: Task<()> = first.write_primary("older".into());
        assert!(iced::runtime::task::into_stream(task).is_none());
    }

    #[test]
    fn a_source_that_changed_hands_its_read_to_stale() {
        use iced::futures::StreamExt;
        let _scope = isolated_context();
        let task: Task<String> = Intent::begin().write_text(
            "read".into(),
            || false,
            |text| format!("stale: {text}"),
            |_| unreachable!("a stale read is not written"),
        );
        let effects = iced::futures::executor::block_on(
            iced::runtime::task::into_stream(task)
                .unwrap()
                .collect::<Vec<_>>(),
        );
        assert!(matches!(
            effects.as_slice(),
            [iced::runtime::Action::Output(cosmic::Action::App(text))] if text == "stale: read"
        ));
    }
}
