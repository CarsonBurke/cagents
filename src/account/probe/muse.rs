//! Asking Muse how its sign-in stands, and which models it offers, without
//! opening a session.
//!
//! Muse saves every session it opens, an empty one included, and lists it
//! among the reader's conversations, so the probe never starts `muse acp`.
//! `muse usage --json` says whether a login works and how much of its limits
//! is used, and takes no model turn, and Muse's own server says whose it is
//! (see [`super::sign_in`]);
//! the models are the ones Muse last fetched for its own pickers, from its
//! model catalog cache.
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::UNIX_EPOCH,
};

use serde::Deserialize;
use serde_json::Value;
use tokio::{io::AsyncReadExt, time::Instant};

use super::{
    Catalog, CatalogObservation, Group, Probed, UsageStatus, after_close, now_ms, sign_in,
};
use crate::{
    account::{self, Account, UsageSnapshot, UsageWindow, WindowKind},
    agent::Provider,
    chat::Model,
};

/// The most of Muse's complaint the probe reads; it is one line.
const STDERR_LIMIT: u64 = 64 * 1024;
/// How Muse says a command needs a login: "muse usage: not logged in: run
/// `muse login` first".
const NOT_LOGGED_IN: &str = "not logged in";
/// The catalog cache layout this reads. Another is left alone.
const CATALOG_SCHEMA: u64 = 3;
/// A catalog cache larger than this is not one.
const CATALOG_LIMIT: u64 = 4 * 1024 * 1024;

/// Probes the system Muse sign-in, and asks whose it is.
pub(super) async fn probe_muse(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    deadline: Instant,
) -> Result<(Probed, sign_in::Reading), String> {
    let program = program.to_str().ok_or("Muse's path is not text")?;
    let path = search_path.and_then(OsStr::to_str).unwrap_or_default();
    let program = PathBuf::from(Provider::Muse.subcommand_program(program, Path::new("/"), path));
    let muse = || {
        let mut command = super::command_with_path(account, &program, search_path);
        command.env("MUSE_NO_AUTO_UPDATE", "1");
        command
    };
    let mut command = muse();
    command.args(["usage", "--json"]).stderr(Stdio::piped());
    let mut group = Group::spawn(command).await?;
    let stdout = group.stdout()?;
    let stderr = group.child.stderr.take();
    let read = async {
        let (mut output, mut complaint) = (Vec::new(), Vec::new());
        let stdout = async {
            let mut stdout = stdout;
            stdout.read_to_end(&mut output).await
        };
        let stderr = async {
            match stderr {
                Some(stderr) => stderr
                    .take(STDERR_LIMIT)
                    .read_to_end(&mut complaint)
                    .await
                    .map(|_| ()),
                None => Ok(()),
            }
        };
        let (read, _) = tokio::join!(stdout, stderr);
        read.map(|_| (output, complaint))
            .map_err(|_| "Muse's output could not be read".to_owned())
    };
    let result = after_close(read.await, group.finish()).await;
    let (output, complaint) = result?;
    let observed_at = now_ms();
    let catalog = installed_catalog_at(observed_at).await;
    let probed = usage(&output, &complaint, observed_at, catalog)?;
    let reading = if probed.snapshot.status == UsageStatus::NeedsLogin {
        sign_in::Reading::Unknown
    } else {
        sign_in::muse(muse(), deadline).await
    };
    Ok((probed, reading))
}

/// The models Muse last fetched for its own pickers.
pub(super) async fn installed_catalog() -> Result<Option<CatalogObservation>, String> {
    Ok(installed_catalog_at(now_ms()).await)
}

async fn installed_catalog_at(observed_at: u64) -> Option<CatalogObservation> {
    tokio::task::spawn_blocking(move || {
        let data = data_home(&|name| std::env::var(name).ok())?;
        catalog(&data, observed_at)
    })
    .await
    .ok()
    .flatten()
}

/// What `muse usage --json` printed, and complained, means.
fn usage(
    output: &[u8],
    complaint: &[u8],
    observed_at: u64,
    catalog: Option<CatalogObservation>,
) -> Result<Probed, String> {
    let stderr = String::from_utf8_lossy(complaint);
    if stderr.contains(NOT_LOGGED_IN) {
        return Ok(Probed::state(
            UsageStatus::NeedsLogin,
            "Signed out of Muse",
            observed_at,
            catalog,
        ));
    }
    if let Some(diagnostic) = crate::agent::muse::wrapper_diagnostic(&stderr) {
        return Err(diagnostic.to_owned());
    }
    let report: Value = serde_json::from_slice(output)
        .map_err(|_| "Muse could not report its sign-in just now".to_owned())?;
    if !report["schemaVersion"].is_u64() {
        return Err("Muse printed something unexpected".into());
    }
    let allowance = &report["allowance"];
    let (windows, past) = windows(allowance, observed_at);
    // A login that works is shown, though its limits are not known: an
    // unavailable system account is taken for one not set up, and hidden.
    let (status, detail) = if !windows.is_empty() {
        (account::status_for(&windows, false, false), None)
    } else if past || report["reason"] == "server_sent_no_usage" {
        (UsageStatus::Ok, Some(account::MUSE_LIMITS_NOT_REPORTED_YET))
    } else if !allowance.is_null() {
        let unread = "cagents couldn't read the limits Muse reported.";
        (UsageStatus::Ok, Some(unread))
    } else if report["reason"] == "no_allowance" {
        // Why Muse refuses every turn.
        let none = "This Muse login has no subscription usage";
        (UsageStatus::Limited, Some(none))
    } else {
        (UsageStatus::Ok, Some("Muse hasn't said how much is used."))
    };
    let mut probed = Probed::state(status, detail.unwrap_or_default(), observed_at, catalog);
    probed.snapshot = UsageSnapshot {
        windows,
        detail: detail.map(str::to_owned),
        plan: allowance["tier"]
            .as_str()
            .map(str::trim)
            .filter(|tier| !tier.is_empty())
            .map(str::to_owned),
        ..probed.snapshot
    };
    Ok(probed)
}

/// The limits in an allowance: a short window and the week, each with the
/// percentage used, which may pass 100, and when it starts over. One that has
/// by `now`, in Unix milliseconds, is left out, as what was used of it says
/// nothing of the next; whether there was one is told as well.
fn windows(allowance: &Value, now: u64) -> (Vec<UsageWindow>, bool) {
    const FIVE_HOURS: u64 = 5 * 3_600;
    const WEEK: u64 = 7 * 86_400;
    let now = i64::try_from(now / 1_000).unwrap_or(i64::MAX);
    let past = |window: &UsageWindow| window.resets_at.is_some_and(|at| at <= now);
    let read = |field: &str, kind, label: &str, span| {
        let window = &allowance[field];
        let percent = window["usedPercent"].as_f64().filter(|used| *used >= 0.0)?;
        Some(UsageWindow {
            key: format!("muse:{field}"),
            kind,
            label: label.to_owned(),
            used: account::fraction(percent / 100.0),
            resets_at: window["resetsAtMs"]
                .as_i64()
                .filter(|at| *at > 0)
                .map(|at| at / 1_000),
            span_secs: Some(
                window["windowDurationMins"]
                    .as_u64()
                    .filter(|minutes| *minutes > 0)
                    .map_or(span, |minutes| minutes.saturating_mul(60)),
            ),
            binding: false,
        })
    };
    let (ended, windows): (Vec<_>, Vec<_>) = [
        read("window", WindowKind::Session, "Session", FIVE_HOURS),
        read("weekly", WindowKind::Weekly, "Weekly", WEEK),
    ]
    .into_iter()
    .flatten()
    .partition(past);
    (windows, !ended.is_empty())
}

/// Muse's data directory: `$XDG_DATA_HOME/muse`, by the base directory
/// spec, which ignores a relative value.
pub(super) fn data_home(environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    environment("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|data| data.is_absolute())
        .or_else(|| {
            environment("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".local/share"))
        })
        .map(|data| data.join("muse"))
}

/// The models Muse's own pickers offer, from the catalog it last fetched:
/// its newest readable cache with a known layout.
fn catalog(data: &Path, observed_at: u64) -> Option<CatalogObservation> {
    let directory = data.join("model-catalog");
    let mut candidates = fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata
                .is_file()
                .then(|| (metadata.modified().ok(), entry.path()))
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable();
    let (modified, cache) = candidates
        .into_iter()
        .rev()
        .find_map(|(modified, path)| Some((modified, read_catalog(&path)?)))?;
    // The list is as old as its file: Muse may not have run since, and a
    // conversation may have listed newer models. An unknown stamp or one
    // ahead of the probe's clock can seed an empty cache without replacing a
    // live reading.
    let catalog_at = modified
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .filter(|at| *at <= observed_at)
        .unwrap_or_default();
    observe_catalog(&cache.rows, catalog_at)
}

#[derive(Deserialize)]
struct CachedCatalog {
    schema_version: u64,
    rows: Vec<Value>,
}

fn read_catalog(path: &Path) -> Option<CachedCatalog> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > CATALOG_LIMIT {
        return None;
    }
    let bytes = crate::fs_safety::read_bounded(&mut file, CATALOG_LIMIT).ok()?;
    if bytes.len() as u64 > CATALOG_LIMIT {
        return None;
    }
    let cache: CachedCatalog = serde_json::from_slice(&bytes).ok()?;
    (cache.schema_version == CATALOG_SCHEMA).then_some(cache)
}

/// Hidden and contributor models are left out, as a Muse chat leaves them
/// out. The conversation offers its model's reasoning levels itself.
fn observe_catalog(rows: &[Value], observed_at: u64) -> Option<CatalogObservation> {
    let offered = |row: &&Value| {
        row["visibility"] == "visible"
            && row["model_id"]
                .as_str()
                .is_some_and(crate::agent::muse_offers_model)
    };
    let models: Vec<Model> = rows
        .iter()
        .filter(offered)
        .filter_map(|row| {
            let id = row["model_id"].as_str()?;
            Some(Model {
                id: id.to_owned(),
                label: row["display_label"].as_str().unwrap_or(id).to_owned(),
                reasoning: Vec::new(),
            })
        })
        .collect();
    let default_model = rows
        .iter()
        .filter(offered)
        .find(|row| row["is_default"] == true)
        .and_then(|row| row["model_id"].as_str())
        .map(str::to_owned);
    (!models.is_empty()).then(|| CatalogObservation {
        catalog: Catalog {
            models,
            observed_at,
            default_model,
            reasoning_defaults: Default::default(),
            effort_descriptions: Default::default(),
        },
        reasoning_observed_at: Some(Default::default()),
        probed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::FileTimes, time::Duration};

    fn save_catalog(path: &Path, seconds: u64, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
            .unwrap();
    }

    #[test]
    fn a_login_without_allowance_is_limited_and_a_missing_one_needs_signing_in() {
        let none = br#"{"allowance":null,"hint":null,"reason":"no_allowance","schemaVersion":1}"#;
        let probed = usage(none, b"", 7, None).unwrap();
        assert_eq!(probed.snapshot.status, UsageStatus::Limited);
        assert_eq!(
            probed.snapshot.detail.as_deref(),
            Some("This Muse login has no subscription usage")
        );
        let signed_out = usage(
            b"",
            b"muse usage: not logged in: run `muse login` first\n",
            7,
            None,
        )
        .unwrap();
        assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
        // Anything else is not a sign-in state at all.
        assert!(usage(b"", b"network unreachable", 7, None).is_err());
        assert!(usage(b"{}", b"", 7, None).is_err());
        let Err(missing_upstream) = usage(
            b"",
            b"/home/user/.local/bin/muse: exec: muse-upstream: not found\n",
            7,
            None,
        ) else {
            panic!("expected wrapper diagnostic for missing muse-upstream");
        };
        assert!(
            missing_upstream.contains("muse-upstream"),
            "{missing_upstream}"
        );
        let Err(bad_wrapper) = usage(b"", b"error: unexpected argument 'usage' found\n", 7, None)
        else {
            panic!("expected wrapper diagnostic for misplaced flag");
        };
        assert!(
            bad_wrapper.contains("before the subcommand"),
            "{bad_wrapper}"
        );
    }

    /// The fields are those in Muse 1.5.5's own schema and program.
    #[test]
    fn the_limits_of_a_login_are_read_once_muse_reports_them() {
        let read = |report: &str| usage(report.as_bytes(), b"", 7, None).unwrap().snapshot;
        let used = read(
            r#"{"schemaVersion":1,"reason":null,"hint":null,"allowance":{"tier":"plus",
                "window":{"usedPercent":42,"resetsAtMs":1800000000000,"windowDurationMins":300},
                "weekly":{"usedPercent":7,"resetsAtMs":1800500000000},
                "asOfMs":6,"source":"server"}}"#,
        );
        assert_eq!(used.status, UsageStatus::Ok);
        assert_eq!(used.plan.as_deref(), Some("plus"));
        assert_eq!(used.detail, None);
        let figures: Vec<_> = used
            .windows
            .iter()
            .map(|window| (window.kind, window.used, window.resets_at, window.span_secs))
            .collect();
        assert_eq!(
            figures,
            [
                (WindowKind::Session, 0.42, Some(1_800_000_000), Some(18_000)),
                (WindowKind::Weekly, 0.07, Some(1_800_500_000), Some(604_800)),
            ]
        );

        // Either limit can stop the login, and be passed.
        let spent = read(
            r#"{"schemaVersion":1,"allowance":{"window":{"usedPercent":3},
                "weekly":{"usedPercent":104,"resetsAtMs":1800500000000}}}"#,
        );
        assert_eq!(spent.status, UsageStatus::Limited);
        let absurd = read(r#"{"schemaVersion":1,"allowance":{"weekly":{"usedPercent":1e300}}}"#);
        assert!(absurd.windows[0].used.is_finite());

        // A login that works stays shown while its limits aren't known, and
        // says why: none came yet, or they came in a shape not seen before.
        for (report, why) in [
            (
                r#"{"schemaVersion":1,"allowance":null,"reason":"server_sent_no_usage"}"#,
                account::MUSE_LIMITS_NOT_REPORTED_YET,
            ),
            // What was used of a window that is over says nothing of this one.
            (
                r#"{"schemaVersion":1,"allowance":{"window":{"usedPercent":100,"resetsAtMs":1}}}"#,
                account::MUSE_LIMITS_NOT_REPORTED_YET,
            ),
            (
                r#"{"schemaVersion":1,"allowance":null,"reason":"another"}"#,
                "Muse hasn't said how much is used.",
            ),
            (
                r#"{"schemaVersion":1,"allowance":{"remaining":3},"reason":null}"#,
                "cagents couldn't read the limits Muse reported.",
            ),
        ] {
            let unknown = read(report);
            assert_eq!(unknown.status, UsageStatus::Ok);
            assert!(unknown.windows.is_empty());
            assert_eq!(unknown.detail.as_deref(), Some(why));
        }
    }

    #[test]
    fn the_catalog_offers_visible_models_without_contributor_ones() {
        let cache = br#"{"schema_version":3,"rows":[
            {"model_id":"muse-spark-1.3","display_label":"muse-spark-1.3","visibility":"visible","is_default":true},
            {"model_id":"muse-spark-1.3-contributor","visibility":"hidden","is_default":false},
            {"model_id":"muse-spark-1.2-contributor","visibility":"visible","is_default":false},
            {"model_id":"muse-image-1.0","display_label":"Muse Image","visibility":"hidden"},
            {"model_id":"muse-spark-1.2","visibility":"visible"}]}"#;
        let cache: CachedCatalog = serde_json::from_slice(cache).unwrap();
        let catalog = observe_catalog(&cache.rows, 9).unwrap();
        let ids: Vec<_> = catalog
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["muse-spark-1.3", "muse-spark-1.2"]);
        assert_eq!(catalog.default_model.as_deref(), Some("muse-spark-1.3"));
        assert!(
            catalog
                .models
                .iter()
                .all(|model| model.reasoning.is_empty())
        );
    }

    #[test]
    fn unreadable_catalogs_fall_back_to_the_latest_compatible_cache_at_its_file_age() {
        let data = tempfile::tempdir().unwrap();
        let directory = data.path().join("model-catalog");
        fs::create_dir(&directory).unwrap();
        let save =
            |name, seconds, bytes: &[u8]| save_catalog(&directory.join(name), seconds, bytes);
        save(
            "spark.json",
            1,
            br#"{"schema_version":3,"rows":[{"model_id":"muse-spark-1.2","visibility":"visible"}]}"#,
        );
        save(
            "wonder.json",
            2,
            br#"{"schema_version":3,"rows":[{"model_id":"muse-wonder-1.0","visibility":"visible"}]}"#,
        );
        save("unsupported.json", 3, br#"{"schema_version":4,"rows":[]}"#);
        save("truncated.json", 4, br#"{"schema_version":3,"rows":["#);
        let reading = catalog(data.path(), 5_000).unwrap();
        assert_eq!(reading.models[0].id, "muse-wonder-1.0");
        assert_eq!(reading.observed_at, 2_000);
        assert!(!reading.probed, "it gives way to what a conversation lists");

        // Reading the newest file now doesn't make its list new.
        save(
            "spark.json",
            5,
            br#"{"schema_version":3,"rows":[{"model_id":"muse-spark-1.2","visibility":"visible"}]}"#,
        );
        let reading = catalog(data.path(), 9_000).unwrap();
        assert_eq!(reading.models[0].id, "muse-spark-1.2");
        assert_eq!(reading.observed_at, 5_000);
        assert!(!reading.probed);

        // An empty compatible cache describes the current catalog and must
        // not resurrect models from a file it replaced.
        save("empty.json", 6, br#"{"schema_version":3,"rows":[]}"#);
        assert!(catalog(data.path(), 7_000).is_none());
    }

    #[test]
    fn a_fallback_dated_before_a_clock_rollback_cannot_replace_live_models() {
        let data = tempfile::tempdir().unwrap();
        let directory = data.path().join("model-catalog");
        fs::create_dir(&directory).unwrap();
        save_catalog(
            &directory.join("before-rollback.json"),
            6,
            br#"{"schema_version":3,"rows":[{"model_id":"muse-spark-1.2","visibility":"visible"}]}"#,
        );
        save_catalog(&directory.join("truncated.json"), 8, b"{");

        let now = 5_000;
        let fallback = catalog(data.path(), now).unwrap();
        assert_eq!(fallback.observed_at, 0);
        let live = observe_catalog(
            &[serde_json::json!({"model_id":"muse-wonder-1.0","visibility":"visible"})],
            4_000,
        )
        .unwrap();
        let mut catalogs = [(Provider::Muse, live)].into();
        assert!(!CatalogObservation::record(
            &mut catalogs,
            Provider::Muse,
            fallback,
            now,
        ));
        assert_eq!(catalogs[&Provider::Muse].models[0].id, "muse-wonder-1.0");
    }

    #[test]
    fn the_data_home_follows_the_base_directory_spec() {
        let environment = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            data_home(&environment(&[("HOME", "/h"), ("XDG_DATA_HOME", "/d")])),
            Some(PathBuf::from("/d/muse"))
        );
        assert_eq!(
            data_home(&environment(&[("HOME", "/h"), ("XDG_DATA_HOME", "rel")])),
            Some(PathBuf::from("/h/.local/share/muse"))
        );
    }
}
