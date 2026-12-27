//! One read of a device for everyone who asks the same at once.
//!
//! A window that opens asks for each of its drafts what the device's settings
//! say of it, and most drafts differ only in their channel.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

type Asked<Question, Answer> = (Question, Arc<OnceLock<Answer>>);

/// The questions being asked, each with its answer to come.
pub struct SharedReads<Question, Answer>(Mutex<Vec<Asked<Question, Answer>>>);

impl<Question: Eq, Answer: Clone> SharedReads<Question, Answer> {
    pub const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// What `read` answers, or what it is about to answer someone who asked
    /// the same and is still waiting. That one may have asked before the
    /// device last changed: [`Self::ask_afresh`] is for whoever has to see
    /// that. Blocks for the answer.
    pub fn ask(&self, question: Question, read: impl FnOnce() -> Answer) -> Answer {
        let answer = {
            let mut asked = self.asked();
            match asked.iter().find(|(other, _)| *other == question) {
                Some((_, answer)) => Arc::clone(answer),
                None => begin(&mut asked, question),
            }
        };
        self.wait(&answer, read)
    }

    /// What `read` answers now, whoever is still waiting for an answer to the
    /// same. Nobody who asks from here on gets that older answer.
    pub fn ask_afresh(&self, question: Question, read: impl FnOnce() -> Answer) -> Answer {
        let answer = {
            let mut asked = self.asked();
            // Those already waiting for it hold it themselves.
            asked.retain(|(other, _)| *other != question);
            begin(&mut asked, question)
        };
        self.wait(&answer, read)
    }

    fn asked(&self) -> MutexGuard<'_, Vec<Asked<Question, Answer>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self, answer: &Arc<OnceLock<Answer>>, read: impl FnOnce() -> Answer) -> Answer {
        answer
            .get_or_init(|| {
                let read = read();
                // Whoever asks from here on is told what the device says then.
                // The question may be another read's by now, which stays.
                self.asked()
                    .retain(|(_, other)| !Arc::ptr_eq(other, answer));
                read
            })
            .clone()
    }
}

impl<Question: Eq, Answer: Clone> Default for SharedReads<Question, Answer> {
    fn default() -> Self {
        Self::new()
    }
}

fn begin<Question, Answer>(
    asked: &mut Vec<Asked<Question, Answer>>,
    question: Question,
) -> Arc<OnceLock<Answer>> {
    let answer = Arc::default();
    asked.push((question, Arc::clone(&answer)));
    answer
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

    type Reads = SharedReads<&'static str, u8>;
    type Ask = fn(&Reads, &dyn Fn() -> u8) -> u8;

    /// Asks through `ask` for a read that says when it began, and answers
    /// `value` once told to.
    fn held(
        reads: &Reads,
        ask: Ask,
        value: u8,
    ) -> (
        impl FnOnce() -> u8 + Send + '_,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
    ) {
        let (reading, started) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let asking = move || {
            ask(reads, &|| {
                reading.send(()).unwrap();
                finished.recv().unwrap();
                value
            })
        };
        (asking, started, finish)
    }

    #[test]
    fn asking_afresh_joins_nobody_and_is_joined_by_those_after_it() {
        let reads = &Reads::new();
        std::thread::scope(|scope| {
            let (ask, started, finish_old) = held(reads, |reads, read| reads.ask("mode", read), 1);
            let old = scope.spawn(ask);
            started.recv().unwrap();
            let (ask, started, finish_new) =
                held(reads, |reads, read| reads.ask_afresh("mode", read), 2);
            let new = scope.spawn(ask);
            started.recv().unwrap();
            // The earlier read's end leaves the later one to be joined.
            finish_old.send(()).unwrap();
            assert_eq!(old.join().unwrap(), 1);
            let joined = scope.spawn(|| reads.ask("mode", || panic!("it is being read")));
            while Arc::strong_count(&reads.0.lock().unwrap()[0].1) < 3 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            finish_new.send(()).unwrap();
            assert_eq!(new.join().unwrap(), 2);
            assert_eq!(joined.join().unwrap(), 2);
        });
        assert!(reads.0.lock().unwrap().is_empty());
    }

    #[test]
    fn nobody_joins_a_read_older_than_one_asked_afresh_that_has_ended() {
        let reads = &Reads::new();
        std::thread::scope(|scope| {
            let (ask, started, finish_old) = held(reads, |reads, read| reads.ask("mode", read), 1);
            let old = scope.spawn(ask);
            started.recv().unwrap();
            assert_eq!(reads.ask_afresh("mode", || 2), 2);
            assert!(reads.0.lock().unwrap().is_empty());
            let (ask, started, finish_next) = held(reads, |reads, read| reads.ask("mode", read), 3);
            let next = scope.spawn(ask);
            started.recv().unwrap();
            // The old read's end leaves the next one's place alone.
            finish_old.send(()).unwrap();
            assert_eq!(old.join().unwrap(), 1);
            assert_eq!(reads.0.lock().unwrap().len(), 1);
            finish_next.send(()).unwrap();
            assert_eq!(next.join().unwrap(), 3);
        });
        assert!(reads.0.lock().unwrap().is_empty());
    }
}
