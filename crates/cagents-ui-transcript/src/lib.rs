//! The chat pane's rendering leaves: Markdown, the prose documents rows share
//! and the transcript's other text, tool titles, patches, folds and hovers,
//! images and the composer's attachments, the order copies reach the
//! clipboard in, and the widgets that lay the transcript out (its virtualized
//! column, its retained rows and its reading column, generic over the message
//! type).
//! They name neither the application's state nor its messages, so the
//! application (`cagents-ui`) composes them without this crate depending on
//! it: editing the application does not recompile them, and their tests
//! build without it.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

// These modules name the shared library's modules and the kit's from this
// crate's root, as they did when they were the application's.
use cagents::*;
pub use cagents_pull_request_signals as pull_request_signals;
use cagents_ui_kit::{
    design, diff_view, editor_history, interaction, repository_widget, sidebar, text_selection,
    ui_controls, workspace_widget,
};

pub mod chat_stage;
pub mod chat_ui;

cagents::test_binary_setup!();

/// Live heap bytes for measurements that ask what a structure really holds.
/// Counting is off unless a measurement turns it on, so ordinary tests pay one
/// relaxed load per allocation.
#[cfg(test)]
pub(crate) mod test_heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

    static COUNTING: AtomicBool = AtomicBool::new(false);
    static LIVE: AtomicIsize = AtomicIsize::new(0);

    pub(crate) struct Counting;

    fn count(bytes: isize) {
        if COUNTING.load(Ordering::Relaxed) {
            LIVE.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    // SAFETY: every call is forwarded unchanged to the system allocator.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc(layout) };
            if !pointer.is_null() {
                count(layout.size() as isize);
            }
            pointer
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc_zeroed(layout) };
            if !pointer.is_null() {
                count(layout.size() as isize);
            }
            pointer
        }
        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            unsafe { System.dealloc(pointer, layout) };
            count(-(layout.size() as isize));
        }
        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let moved = unsafe { System.realloc(pointer, layout, size) };
            if !moved.is_null() {
                count(size as isize - layout.size() as isize);
            }
            moved
        }
    }

    pub(crate) fn start() {
        LIVE.store(0, Ordering::Relaxed);
        COUNTING.store(true, Ordering::Relaxed);
    }

    pub(crate) fn live() -> isize {
        LIVE.load(Ordering::Relaxed)
    }

    pub(crate) fn stop() {
        COUNTING.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[global_allocator]
static TEST_HEAP: test_heap::Counting = test_heap::Counting;

#[cfg(test)]
mod tests {
    /// A headless `cosmic::Renderer` with the application's tests' 14 px
    /// default text, so a test moved here measures text as it did there.
    /// With no graphics device it falls back to tiny-skia.
    pub(crate) fn headless_renderer() -> cosmic::Renderer {
        use cosmic::iced::advanced::renderer::Headless;
        use cosmic::iced::{Font, Pixels};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("executor")
            .block_on(cosmic::Renderer::new(
                Font::default(),
                Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("a headless renderer")
    }
}
