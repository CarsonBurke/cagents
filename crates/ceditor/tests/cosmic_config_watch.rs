use cosmic::cosmic_config::{Config, ConfigGet, ConfigSet};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn atomic_config_replacement_notifies_the_watcher() {
    let directory = tempfile::tempdir().unwrap();
    let config = Config::with_custom_path("config-watch-test", 1, directory.path().into()).unwrap();
    let key = "color_scheme";
    config.set(key, "light").unwrap();

    let (changed, changes) = mpsc::channel();
    let _watcher = config
        .watch(move |config, keys| {
            if keys.iter().any(|changed_key| changed_key == key) {
                let _ = changed.send(config.get::<String>(key));
            }
        })
        .unwrap();

    config.set(key, "dark").unwrap();

    let observed = changes
        .recv_timeout(Duration::from_secs(5))
        .expect("watcher should report the replaced config key")
        .expect("replaced config should be readable from the watcher callback");
    assert_eq!(observed, "dark");
}
