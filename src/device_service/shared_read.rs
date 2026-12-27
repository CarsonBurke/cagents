//! One read of a device for everyone who asks the same at once.
//!
//! A window that opens asks for each of its drafts what the device's settings
//! say of it, and most drafts differ only in their channel.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

type Asked<Question, Answer> = (Question, Arc<OnceLock<Answer>>);

/// The questions being asked, each with its answer to come.
pub struct SharedReads<Question, Answer>(Mutex<Vec<Asked<Question, Answer>>>);

impl<Question: Clone + Eq, Answer: Clone> SharedReads<Question, Answer> {
    pub const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// What `read` answers, or what it is about to answer someone who asked
    /// the same and is still waiting. That one may have asked before the
    /// device last changed, so this is for reads nobody makes to see a change
    /// they have just made. Blocks for the answer.
    pub fn ask(&self, question: Question, read: impl FnOnce() -> Answer) -> Answer {
        let lock = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let answer = {
            let mut asked = lock();
            match asked.iter().find(|(other, _)| *other == question) {
                Some((_, answer)) => answer.clone(),
                None => {
                    let answer = Arc::default();
                    asked.push((question.clone(), Arc::clone(&answer)));
                    answer
                }
            }
        };
        answer
            .get_or_init(|| {
                let answer = read();
                // Whoever asks from here on is told what the device says then.
                lock().retain(|(other, _)| *other != question);
                answer
            })
            .clone()
    }
}

impl<Question: Clone + Eq, Answer: Clone> Default for SharedReads<Question, Answer> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    #[test]
    fn everyone_waiting_for_the_same_gets_one_answer_and_the_next_asks_again() {
        let reads = &SharedReads::new();
        let asked = &AtomicUsize::new(0);
        let (reading, started) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                reads.ask("skills", || {
                    asked.fetch_add(1, Ordering::Relaxed);
                    reading.send(()).unwrap();
                    finished.recv().unwrap();
                    1
                })
            });
            started.recv().unwrap();
            let joined: Vec<_> = (0..3)
                .map(|_| scope.spawn(|| reads.ask("skills", || panic!("it is being read"))))
                .collect();
            // Another question doesn't wait for that one.
            assert_eq!(reads.ask("model", || 2), 2);
            // The list, the reader and everyone who joined hold the answer.
            while Arc::strong_count(&reads.0.lock().unwrap()[0].1) < 2 + joined.len() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            finish.send(()).unwrap();
            assert_eq!(first.join().unwrap(), 1);
            for joined in joined {
                assert_eq!(joined.join().unwrap(), 1);
            }
        });
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert_eq!(reads.ask("skills", || 3), 3);
    }
}
