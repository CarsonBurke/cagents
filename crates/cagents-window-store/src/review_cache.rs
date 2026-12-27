//! SQLite and cross-store persistence tests for [`cagents::review_cache`].
//!
//! Shared cache data types, [`Store`], and [`JsonStore`] stay in
//! [`cagents::review_cache`] so UI crates without SQLite (`cagents-ui-kit`,
//! `cagents-ui-settings`, `cagents-ui-transcript`) never depend on
//! `cagents-window-store`.

pub use cagents::review_cache::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::{Oid, RepoPath};

    fn store_for_lane(directory: &std::path::Path, lane: &str) -> Box<dyn Store> {
        match lane {
            "sqlite" => Box::new(
                crate::persistence::StateStore::open(
                    directory.join("state.sqlite3"),
                    crate::model::BootId::new("same-boot"),
                )
                .unwrap(),
            ),
            "json" => Box::new(JsonStore::new(directory.join("review.json"))),
            _ => panic!("unknown cache lane"),
        }
    }

    #[test]
    fn what_was_viewed_is_kept_in_both_stores_and_absent_from_older_records() {
        for lane in ["sqlite", "json"] {
            let directory = tempfile::tempdir().unwrap();
            let store = store_for_lane(directory.path(), lane);
            let mut snapshot = fixture();
            snapshot.viewed_at = vec![ViewedAt {
                head: Oid::parse("d".repeat(40)).unwrap(),
                merge_base: snapshot.range.merge_base.clone(),
                // Listed by an earlier head only, which a cache may hold.
                paths: vec![RepoPath::parse("src/gone.rs").unwrap()],
            }];
            store.save(&snapshot, &WriteOrder::fixture(1)).unwrap();
            let kept = store.load(&snapshot.key).unwrap().unwrap();
            assert_eq!(kept.viewed_at, snapshot.viewed_at, "{lane}");
        }
        let mut older = serde_json::to_value(fixture()).unwrap();
        older.as_object_mut().unwrap().remove("viewed_at").unwrap();
        let older: Snapshot = serde_json::from_value(older).unwrap();
        assert_eq!(older, fixture());
    }

    #[test]
    fn crossprocess_cache_writes_keep_the_newer_capture_in_both_stores() {
        use std::{
            io::Write,
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        const ROLE: &str = "CAGENTS_REVIEW_CACHE_ORDER_ROLE";
        const DIRECTORY: &str = "CAGENTS_REVIEW_CACHE_ORDER_DIRECTORY";
        const LANE: &str = "CAGENTS_REVIEW_CACHE_ORDER_LANE";
        const NAME: &str =
            "review_cache::tests::crossprocess_cache_writes_keep_the_newer_capture_in_both_stores";
        if let Some(role) = std::env::var_os(ROLE) {
            let directory = std::path::PathBuf::from(std::env::var_os(DIRECTORY).unwrap());
            let store = store_for_lane(&directory, &std::env::var(LANE).unwrap());
            let mut snapshot = fixture();
            let order = WriteOrder::capture().unwrap();
            if role == "old" {
                snapshot.saved_ms = 200; // Wall time deliberately moves backwards in the newer writer.
                snapshot.files[0].viewed = true;
                std::fs::write(
                    directory.join("old-ready"),
                    order.clock_observation().1.to_string(),
                )
                .unwrap();
                let mut release = [0];
                std::io::Read::read_exact(&mut std::io::stdin(), &mut release).unwrap();
            } else {
                assert_eq!(role, "new");
                let earlier: u64 = std::fs::read_to_string(directory.join("old-ready"))
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(order.clock_observation().1 > earlier);
                snapshot.saved_ms = 100;
                snapshot.files[0].viewed = false;
            }
            store.save(&snapshot, &order).unwrap();
            if role == "new" {
                std::fs::write(directory.join("new-saved"), "committed").unwrap();
            }
            return;
        }
        for lane in ["sqlite", "json"] {
            let directory = tempfile::tempdir().unwrap();
            let child = |role| {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", NAME, "--nocapture"])
                    .env(ROLE, role)
                    .env(DIRECTORY, directory.path())
                    .env(LANE, lane);
                command
            };
            let mut old = child("old").stdin(Stdio::piped()).spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !directory.path().join("old-ready").exists() {
                if Instant::now() >= deadline || old.try_wait().unwrap().is_some() {
                    let _ = old.kill();
                    let _ = old.wait();
                    panic!("old process did not capture its snapshot");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let newer = child("new").status().unwrap();
            assert!(
                directory.path().join("new-saved").exists(),
                "new child must execute its exact test and commit"
            );
            old.stdin.take().unwrap().write_all(&[1]).unwrap();
            let older = old.wait().unwrap();
            assert!(newer.success() && older.success());
            let store = store_for_lane(directory.path(), lane);
            let snapshot = store.load(&fixture().key).unwrap().unwrap();
            assert_eq!(
                snapshot.saved_ms, 100,
                "{lane}: later capture survives clock rollback"
            );
            assert!(
                !snapshot.files[0].viewed,
                "{lane}: late old writer was refused"
            );
        }
    }

    #[test]
    fn boot_order_bounds_equal_ticks_and_legacy_epochs_in_both_stores() {
        for lane in ["sqlite", "json"] {
            let directory = tempfile::tempdir().unwrap();
            let store = store_for_lane(directory.path(), lane);
            let mut snapshot = fixture();
            let legacy = WriteOrder::fixture_with_epoch(uuid::Uuid::new_v4().to_string(), 99);
            store.save(&snapshot, &legacy).unwrap();
            snapshot.files[0].viewed = false;
            let first = WriteOrder::fixture(10);
            store.save(&snapshot, &first).unwrap();
            let saved = snapshot.clone();
            snapshot.files[0].viewed = true;
            store.save(&snapshot, &first).unwrap();
            assert_eq!(
                store.load(&snapshot.key).unwrap(),
                Some(saved.clone()),
                "equal ticks keep committed state"
            );
            drop(store);
            let store = store_for_lane(directory.path(), lane);
            store.save(&snapshot, &WriteOrder::fixture(9)).unwrap();
            assert_eq!(
                store.load(&snapshot.key).unwrap(),
                Some(saved),
                "restart preserves same-boot order"
            );
            let next_boot = WriteOrder::fixture_with_epoch("boottime-v1:next-boot", 1);
            store.save(&snapshot, &next_boot).unwrap();
            assert_eq!(
                store.load(&snapshot.key).unwrap(),
                Some(snapshot),
                "new boot accepts its reset clock"
            );
        }
    }
}
