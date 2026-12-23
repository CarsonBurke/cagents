//! The order in which a conversation's commands reach its daemon.
use std::{
    collections::BTreeSet,
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

/// The line of commands given over one connection. Each waits for its answer
/// on a thread of its own, and nothing else says which of those threads
/// writes first.
#[derive(Default)]
pub(super) struct Places {
    line: Mutex<Line>,
    left: Condvar,
}

#[derive(Default)]
struct Line {
    next: u64,
    waiting: BTreeSet<u64>,
}

impl Places {
    /// Takes the next place in the line.
    pub(super) fn take(self: &Arc<Self>) -> Place {
        let mut line = self.line();
        let number = line.next;
        line.next += 1;
        line.waiting.insert(number);
        Place {
            places: self.clone(),
            number,
        }
    }

    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A command's place among those given over its connection. It is left once
/// the command is written, or when the command is given up. Its answer comes
/// later, and holds nobody up.
pub struct Place {
    places: Arc<Places>,
    number: u64,
}

impl Place {
    fn is_first(&self, line: &Line) -> bool {
        line.waiting.first() == Some(&self.number)
    }

    /// Waits until everything given earlier was written or given up.
    pub(super) fn reach(&self) {
        let line = self.places.line();
        drop(
            self.places
                .left
                .wait_while(line, |line| !self.is_first(line))
                .unwrap_or_else(|p| p.into_inner()),
        );
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.places.line().waiting.remove(&self.number);
        self.places.left.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command given up in the middle of the line lets nobody past those
    /// before it.
    #[test]
    fn a_place_is_reached_once_every_earlier_one_is_left() {
        let places = Arc::new(Places::default());
        let [message, given_up, stop] = std::array::from_fn(|_| places.take());
        let reached = |place: &Place| place.is_first(&places.line());

        message.reach();
        assert!(!reached(&stop));
        drop(given_up);
        assert!(!reached(&stop));
        drop(message);
        stop.reach();
        drop(stop);
        places.take().reach();
    }
}
