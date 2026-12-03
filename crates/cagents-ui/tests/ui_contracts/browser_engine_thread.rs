use cagents::runtime_state::{enter_browser_engine_thread, on_browser_engine_thread};

#[test]
fn browser_self_shutdown_guard_is_owned_by_its_thread() {
    // Entering the engine is permanent for the life of the calling thread.
    std::thread::spawn(|| {
        assert!(!on_browser_engine_thread());
        enter_browser_engine_thread();
        assert!(on_browser_engine_thread());
        std::thread::spawn(|| {
            assert!(!on_browser_engine_thread());
            enter_browser_engine_thread();
            assert!(on_browser_engine_thread());
        })
        .join()
        .unwrap();
        assert!(on_browser_engine_thread());
    })
    .join()
    .unwrap();
    assert!(!on_browser_engine_thread());
}
