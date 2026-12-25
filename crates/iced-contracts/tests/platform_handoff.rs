use std::cell::Cell;

use iced_winit::futures::futures::channel::mpsc;
use iced_winit::handoff::hand_over;

// The SCTK thread queued an update for the shell on every turn of its loop,
// even one that read nothing for it. The shell ran them all inside one winit
// callback, so a starting window handled dozens of updates before its first
// redraw was delivered.
#[test]
fn a_turn_that_read_nothing_leaves_the_shell_alone() {
    let (sender, mut queue) = mpsc::unbounded::<u8>();
    let wakes = Cell::new(0);

    hand_over(&sender, [], || wakes.set(wakes.get() + 1));

    assert_eq!(wakes.get(), 0);
    assert!(queue.try_recv().is_err(), "an empty turn queued something");
}

// The wake is what brings the update, so it has to come once everything the
// turn read is queued. An earlier one could be spent on part of it.
#[test]
fn a_turn_wakes_the_shell_once_after_all_it_read() {
    let (sender, mut queue) = mpsc::unbounded::<u8>();
    let wakes = Cell::new(0);

    hand_over(&sender, [1, 2, 3], || {
        wakes.set(wakes.get() + 1);
        for expected in 1..=3 {
            assert_eq!(queue.try_recv().ok(), Some(expected));
        }
    });

    assert_eq!(wakes.get(), 1);
    assert!(queue.try_recv().is_err());
}

// A retired shell needs no wake.
#[test]
fn a_closed_shell_is_not_woken() {
    let (sender, queue) = mpsc::unbounded::<u8>();
    drop(queue);

    hand_over(&sender, [1], || panic!("woke a closed shell"));
}
