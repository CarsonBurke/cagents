use std::borrow::Cow;

use iced_winit::dnd_cache::{DndAction, DndDestinationRectangle, DndRectanglesCache, Rectangle};

fn rect(id: u128, x: f64, y: f64, actions: DndAction) -> DndDestinationRectangle {
    DndDestinationRectangle {
        id,
        rectangle: Rectangle {
            x,
            y,
            width: 300.0,
            height: 200.0,
        },
        mime_types: vec![Cow::Borrowed("text/uri-list")],
        actions,
        preferred: DndAction::Copy,
    }
}

#[test]
fn skips_initial_empty_and_identical_registrations() {
    let mut cache = DndRectanglesCache::new();

    // Initial empty -> empty skips registration.
    assert!(cache.update(Vec::new()).is_none());
    assert_eq!(cache.capacity(), 0);

    // First non-empty registration is emitted and cached.
    let first = vec![rect(1, 10.0, 20.0, DndAction::Copy)];
    let emitted = cache.update(first.clone()).expect("initial registration");
    assert_eq!(emitted.len(), 1);
    assert_eq!(cache.capacity(), 1);

    // Identical list on subsequent frames is skipped.
    assert!(cache.update(first).is_none());
}

#[test]
fn emits_on_geometry_action_mime_or_empty_change_and_after_clear() {
    let mut cache = DndRectanglesCache::new();
    let base = rect(1, 10.0, 20.0, DndAction::Copy);
    assert!(cache.update(vec![base.clone()]).is_some());

    // Position change triggers update.
    let moved = rect(1, 12.0, 20.0, DndAction::Copy);
    assert!(cache.update(vec![moved.clone()]).is_some());
    assert!(cache.update(vec![moved]).is_none());

    // Action change triggers update.
    let refused = rect(1, 12.0, 20.0, DndAction::empty());
    assert!(cache.update(vec![refused.clone()]).is_some());
    assert!(cache.update(vec![refused.clone()]).is_none());

    // MIME type change triggers update.
    let mut extra_mime = refused;
    extra_mime.mime_types.push(Cow::Borrowed("text/plain"));
    assert!(cache.update(vec![extra_mime.clone()]).is_some());
    assert!(cache.update(vec![extra_mime.clone()]).is_none());

    // Clearing the cache forces the next identical frame to re-register.
    cache.clear();
    assert!(cache.update(vec![extra_mime]).is_some());

    // Transition back to empty emits once to clear platform state, then skips.
    let cleared = cache.update(Vec::new()).expect("clear registration");
    assert!(cleared.is_empty());
    assert!(cache.update(Vec::new()).is_none());
}
