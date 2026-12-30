//! Does several things at once that each mostly wait.
//!
//! No window shows anything until every session is back, and each spends most
//! of its time waiting for its own helper or provider to answer. Files flushed
//! at the same time share most of what a file system writes for that.

use std::{
    convert::Infallible,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

/// Subprocess relaunches run up to this many at once.
const TRY_AT_ONCE: usize = 4;
/// IPC adoptions and loss checks wait on their own helpers, so more can run
/// side by side without saturating CPU.
const EACH_AT_ONCE: usize = 8;

/// Runs `work` for each item, up to [`TRY_AT_ONCE`] at a time and started in
/// order, and returns the results in the items' order.
///
/// After an error nothing more is started. What already runs is finished
/// before this returns the error of the earliest item, so the caller never
/// undoes a restore that is still under way.
pub(super) fn try_each<T: Sync, R: Send, E: Send>(
    items: &[T],
    work: impl Fn(&T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    run_bounded(items, TRY_AT_ONCE, work)
}

/// [`try_each`] for items that each settle their own failure, so that none
/// keeps another from being started. Runs up to [`EACH_AT_ONCE`] at a time.
pub(in crate::host) fn each<T: Sync, R: Send>(
    items: &[T],
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let Ok(results) = run_bounded(items, EACH_AT_ONCE, |item| Ok::<_, Infallible>(work(item)));
    results
}

fn run_bounded<T: Sync, R: Send, E: Send>(
    items: &[T],
    limit: usize,
    work: impl Fn(&T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let run = || {
        let mut finished = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else {
                break;
            };
            let result = work(item);
            if result.is_err() {
                failed.store(true, Ordering::Relaxed);
            }
            finished.push((index, result));
        }
        finished
    };
    let caller = thread::current();
    // Tells what they work for, except on the thread that began the process.
    let name = caller
        .name()
        .filter(|name| *name != "main")
        .unwrap_or("cagents-helper");
    let mut finished = thread::scope(|scope| {
        // This thread works too, so one item needs no other, and a thread
        // that cannot be had costs only time.
        let others: Vec<_> = (1..limit.min(items.len()))
            .filter_map(|_| {
                thread::Builder::new()
                    .name(name.into())
                    .spawn_scoped(scope, run)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "fewer than wanted run side by side");
                    })
                    .ok()
            })
            .collect();
        let mut finished = run();
        for other in others {
            match other.join() {
                Ok(more) => finished.extend(more),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        finished
    });
    finished.sort_unstable_by_key(|(index, _)| *index);
    finished.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, Mutex};

    #[test]
    fn several_run_at_once_and_answer_in_order() {
        let items: Vec<usize> = (0..TRY_AT_ONCE * 3).collect();
        // Passes only when this many are under way together.
        let together = Barrier::new(TRY_AT_ONCE);
        let running = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let results = try_each(&items, |item| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            together.wait();
            running.fetch_sub(1, Ordering::SeqCst);
            Ok::<_, ()>(item * 2)
        });
        let expected: Vec<usize> = items.iter().map(|item| item * 2).collect();
        assert_eq!(results, Ok(expected));
        assert_eq!(most.load(Ordering::SeqCst), TRY_AT_ONCE);
    }

    #[test]
    fn each_runs_eight_workers_while_try_each_caps_at_four() {
        let try_items: Vec<usize> = (0..EACH_AT_ONCE * 2).collect();
        let try_together = Barrier::new(TRY_AT_ONCE);
        let try_running = AtomicUsize::new(0);
        let try_most = AtomicUsize::new(0);
        let try_results = try_each(&try_items, |&item| {
            let now = try_running.fetch_add(1, Ordering::SeqCst) + 1;
            try_most.fetch_max(now, Ordering::SeqCst);
            try_together.wait();
            try_running.fetch_sub(1, Ordering::SeqCst);
            Ok::<_, ()>(item)
        });
        assert_eq!(try_results, Ok(try_items.clone()));
        assert_eq!(try_most.load(Ordering::SeqCst), 4);

        let each_together = Barrier::new(EACH_AT_ONCE);
        let each_running = AtomicUsize::new(0);
        let each_most = AtomicUsize::new(0);
        let each_results = each(&try_items, |&item| {
            let now = each_running.fetch_add(1, Ordering::SeqCst) + 1;
            each_most.fetch_max(now, Ordering::SeqCst);
            each_together.wait();
            each_running.fetch_sub(1, Ordering::SeqCst);
            item * 3
        });
        let expected: Vec<usize> = try_items.iter().map(|item| item * 3).collect();
        assert_eq!(each_results, expected);
        assert_eq!(each_most.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn a_slow_item_keeps_none_of_the_others_waiting() {
        let items: Vec<usize> = (0..EACH_AT_ONCE * 3).collect();
        let (finished, others) = std::sync::mpsc::channel();
        let others = Mutex::new(others);
        let results = each(&items, |&item| {
            if item == 0 {
                // Answers only once every other item has.
                let others = others.lock().unwrap();
                for _ in 1..items.len() {
                    others
                        .recv_timeout(std::time::Duration::from_secs(30))
                        .expect("the others waited for the slow one");
                }
            } else {
                finished.send(item).unwrap();
            }
            item
        });
        assert_eq!(results, items);
    }

    #[test]
    fn one_item_runs_on_the_calling_thread() {
        let caller = thread::current().id();
        assert_eq!(
            try_each(&[()], |()| Ok::<_, ()>(thread::current().id())),
            Ok(vec![caller])
        );
        assert_eq!(try_each(&[], |(): &()| Ok::<(), ()>(())), Ok(Vec::new()));
        assert_eq!(each(&[()], |()| thread::current().id()), vec![caller]);
        assert_eq!(each(&[], |(): &()| ()), Vec::new());
    }

    #[test]
    fn an_error_starts_nothing_more_and_waits_for_what_runs() {
        let items: Vec<usize> = (0..TRY_AT_ONCE * 3).collect();
        let together = Barrier::new(TRY_AT_ONCE);
        let ended = Mutex::new(Vec::new());
        let result = try_each(&items, |&item| {
            assert!(item < TRY_AT_ONCE, "item {item} was started after an error");
            together.wait();
            ended.lock().unwrap().push(item);
            // Every one of the first round fails, so none goes on to another.
            Err::<(), _>(item)
        });
        assert_eq!(result, Err(0), "the earliest item's error is the answer");
        let mut ended = ended.into_inner().unwrap();
        ended.sort_unstable();
        assert_eq!(ended, (0..TRY_AT_ONCE).collect::<Vec<_>>());
    }
}
