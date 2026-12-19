//! Native Linux accessibility adapter diagnostics regression test.
//!
//! Kept in `cagents-ui-kit` rather than the root `cagents` crate so the shared
//! library does not depend on `accesskit_unix` or `iced_accessibility`.
use crate::diagnostics::{Event, Product, inspect_at, record};
use std::fs::File;
use std::path::PathBuf;
use std::time::Duration;

const TEST_STATE: &str = "CAGENTS_A11Y_DIAGNOSTICS_TEST_STATE";

fn missing_accessibility_bus_fixture(root: PathBuf) {
    use iced_accessibility::accesskit::{
        ActionHandler, ActionRequest, ActivationHandler, DeactivationHandler, TreeUpdate,
    };
    struct Inactive;
    impl ActivationHandler for Inactive {
        fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
            None
        }
    }
    impl ActionHandler for Inactive {
        fn do_action(&mut self, _request: ActionRequest) {}
    }
    impl DeactivationHandler for Inactive {
        fn deactivate_accessibility(&mut self) {}
    }
    // A completed retry demonstrates that the real context thread ran through
    // a failed connection, rather than merely being scheduled.
    let log_path = root.join("a11y.log");
    let log = File::create(&log_path).unwrap();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || log.try_clone().unwrap())
        .try_init()
        .unwrap();
    let _adapter = accesskit_unix::Adapter::new(Inactive, Inactive, Inactive);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let logged = std::fs::read_to_string(&log_path).unwrap();
        if logged.contains("The D-Bus session bus is still unreachable") {
            assert_eq!(
                logged
                    .matches("The D-Bus session bus is unreachable")
                    .count(),
                1
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "accessibility context did not retry the refused connection: {logged}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    record(Event::Ready);
    record(Event::Exit { success: true });
}

#[test]
fn subprocess_fixture() {
    let Some(path) = std::env::var_os(TEST_STATE) else {
        return;
    };
    crate::instance::install_panic_hook("cagents-ui");
    missing_accessibility_bus_fixture(PathBuf::from(path));
}

#[test]
fn missing_accessibility_bus_retries_without_recording_a_panic() {
    let root = tempfile::tempdir().unwrap();
    let missing_bus = format!("unix:path={}/no-session-bus", root.path().display());
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "accessibility_bus_tests::subprocess_fixture",
            "--nocapture",
        ])
        .env(TEST_STATE, root.path())
        .env("XDG_STATE_HOME", root.path())
        .env("DBUS_SESSION_BUS_ADDRESS", missing_bus)
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env("CAGENTS_LOCAL_DEBUG", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report = inspect_at(
        root.path()
            .join(crate::instance::storage_name())
            .join("diagnostics"),
    )
    .unwrap();
    let product = report
        .products
        .iter()
        .find(|p| p.product == Product::Ui)
        .unwrap();
    assert!(
        product.available && product.readable && !product.records.is_empty(),
        "diagnostic storage unavailable, unreadable, or empty: {product:?}; child stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        product
            .records
            .iter()
            .any(|r| matches!(r.event, Event::Startup))
    );
    assert!(
        product
            .records
            .iter()
            .any(|r| matches!(r.event, Event::Ready))
    );
    assert_eq!(
        product.last_observed.as_ref().unwrap().clean_shutdown,
        Some(true)
    );
    assert!(
        !product
            .records
            .iter()
            .any(|r| matches!(r.event, Event::Panic { .. }))
    );
}
