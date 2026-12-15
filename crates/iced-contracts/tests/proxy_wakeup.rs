use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use iced_graphics::Shell;
use iced_winit::Proxy;
use iced_winit::runtime::{Action, window};

// A background raster image upload in iced_wgpu finishes off the main thread
// and calls `Shell::request_redraw` (or `Shell::invalidate_layout`), which
// routes through `Proxy::send_action` outside the backpressured proxy worker.
// Without waking the native event loop, an idle window stayed blank until an
// unrelated OS event arrived (#3518).
#[test]
fn shell_request_redraw_queues_redraw_all_and_wakes_event_loop() {
    let wakeups = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakeups);
    let (proxy, mut actions) = Proxy::<()>::test_pair(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });

    let shell = Shell::new(proxy);
    shell.request_redraw();

    assert_eq!(wakeups.load(Ordering::SeqCst), 1);
    assert!(matches!(
        actions.try_next(),
        Some(Action::Window(window::Action::RedrawAll))
    ));
}

#[test]
fn shell_invalidate_layout_queues_relayout_all_and_wakes_event_loop() {
    let wakeups = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakeups);
    let (proxy, mut actions) = Proxy::<()>::test_pair(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });

    let shell = Shell::new(proxy);
    shell.invalidate_layout();

    assert_eq!(wakeups.load(Ordering::SeqCst), 1);
    assert!(matches!(
        actions.try_next(),
        Some(Action::Window(window::Action::RelayoutAll))
    ));
}

#[test]
fn direct_proxy_send_wakes_event_loop() {
    let wakeups = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakeups);
    let (proxy, mut actions) = Proxy::<u32>::test_pair(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });

    proxy.send(42);

    assert_eq!(wakeups.load(Ordering::SeqCst), 1);
    assert!(matches!(actions.try_next(), Some(Action::Output(42))));
}
