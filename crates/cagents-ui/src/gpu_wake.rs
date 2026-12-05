use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cosmic::iced::wgpu::Backends;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};

/// Wakes AMD render nodes while the daemon and workspace start. RADV can open
/// any of them during adapter discovery, which blocks on runtime resume.
/// Drop the returned sender when the first window opens or startup fails.
pub fn start() -> Option<Sender<()>> {
    let iced_backend = std::env::var("ICED_BACKEND").ok();
    if !prefers_vulkan(iced_backend.as_deref(), Backends::from_env())
        || [
            "VK_DRIVER_FILES",
            "VK_ICD_FILENAMES",
            "VK_ADD_DRIVER_FILES",
            "VK_LOADER_DRIVERS_SELECT",
            "VK_LOADER_DRIVERS_DISABLE",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }

    let (pending, stop) = crossbeam_channel::bounded(0);
    let worker = std::thread::Builder::new()
        .name("gpu-wake".into())
        .spawn(move || {
            let nodes =
                autosuspending_amdgpu_nodes(Path::new("/sys/class/drm"), Path::new("/dev/dri"));
            prepare_nodes(nodes, stop, open_node);
        });
    if let Err(error) = worker {
        tracing::debug!(%error, "Could not start GPU resume");
        return None;
    }
    Some(pending)
}

struct RenderNode {
    path: PathBuf,
    refresh_every: Option<Duration>,
}

fn prepare_nodes(
    mut nodes: Vec<RenderNode>,
    stop: Receiver<()>,
    open: impl FnMut(&Path) -> std::io::Result<()> + Clone + Send + 'static,
) {
    let Some(last) = nodes.pop() else {
        return;
    };
    // A driver can spend seconds resuming one node. Its open must not
    // consume the refresh interval of another node.
    for node in nodes {
        let node_stop = stop.clone();
        let open = open.clone();
        let worker = std::thread::Builder::new()
            .name("gpu-wake-node".into())
            .spawn(move || prepare_node(node, node_stop, open));
        if let Err(error) = worker {
            tracing::debug!(%error, "Could not start a render node worker");
        }
    }
    prepare_node(last, stop, open);
}

fn prepare_node(
    node: RenderNode,
    stop: Receiver<()>,
    mut open: impl FnMut(&Path) -> std::io::Result<()>,
) {
    while stop.try_recv() == Err(TryRecvError::Empty) {
        // The driver puts its runtime PM reference before open returns.
        // Refresh the deadline with another open when restore runs long.
        let (Ok(()), Some(interval)) = (open(&node.path), node.refresh_every) else {
            break;
        };
        if stop.recv_timeout(interval) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
}

fn open_node(path: &Path) -> std::io::Result<()> {
    let started = Instant::now();
    let result = fs::File::open(path).map(drop);
    tracing::debug!(
        node = %path.display(),
        elapsed_ms = started.elapsed().as_millis(),
        error = result.as_ref().err().map(tracing::field::display),
        "Prepared an AMD GPU render node for Vulkan"
    );
    result
}

fn refresh_interval(autosuspend_delay_ms: &str) -> Option<Duration> {
    let delay_ms: u32 = autosuspend_delay_ms.trim().parse().ok()?;
    // Very short delays cannot reliably be extended by a userspace timer.
    // Keep the one-time wake for such nodes and for unknown delays.
    (delay_ms >= 500).then(|| Duration::from_millis(u64::from(delay_ms / 2)))
}

fn prefers_vulkan(iced_backend: Option<&str>, wgpu_backends: Option<Backends>) -> bool {
    let first = iced_backend.and_then(|candidates| {
        candidates
            .split(',')
            .find(|candidate| !candidate.is_empty())
    });
    first.is_none_or(|backend| backend == "wgpu")
        && wgpu_backends.is_none_or(|backends| backends.contains(Backends::VULKAN))
}

fn autosuspending_amdgpu_nodes(sysfs: &Path, devices: &Path) -> Vec<RenderNode> {
    let Ok(entries) = fs::read_dir(sysfs) else {
        return Vec::new();
    };

    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let index = name.to_str()?.strip_prefix("renderD")?;
            if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }

            let device = entry.path().join("device");
            let driver = fs::read_link(device.join("driver")).ok()?;
            if driver.file_name()? != "amdgpu" {
                return None;
            }

            let power = device.join("power");
            let automatic = fs::read_to_string(power.join("control"))
                .is_ok_and(|control| control.trim() == "auto");
            let suspended = || {
                fs::read_to_string(power.join("runtime_status"))
                    .is_ok_and(|status| status.trim() == "suspended")
            };
            if !automatic && !suspended() {
                return None;
            }
            let refresh_every = if automatic {
                fs::read_to_string(power.join("autosuspend_delay_ms"))
                    .ok()
                    .as_deref()
                    .and_then(refresh_interval)
            } else {
                None
            };
            Some(RenderNode {
                path: devices.join(name),
                refresh_every,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn resume_follows_the_preferred_renderer_and_wgpu_backend() {
        assert!(prefers_vulkan(None, None));
        assert!(prefers_vulkan(Some(",wgpu,tiny-skia"), None));
        assert!(prefers_vulkan(
            Some(""),
            Some(Backends::VULKAN | Backends::GL)
        ));
        assert!(!prefers_vulkan(Some("tiny-skia,wgpu"), None));
        assert!(!prefers_vulkan(None, Some(Backends::GL)));
        assert!(!prefers_vulkan(Some("wgpu"), Some(Backends::empty())));
    }

    #[test]
    fn resume_targets_amd_nodes_with_runtime_power_management() {
        let root = tempfile::tempdir().unwrap();
        let sysfs = root.path().join("drm");
        let devices = root.path().join("dri");
        for (name, driver, control, status) in [
            ("card0", "amdgpu", "auto", "suspended"),
            ("renderD128", "amdgpu", "auto", "suspended"),
            ("renderD129", "amdgpu", "on", "active"),
            ("renderD130", "nvidia", "auto", "suspended"),
            ("renderD131", "amdgpu", "auto", "active"),
            ("renderD132", "amdgpu", "auto", "suspending"),
            ("renderD133", "amdgpu", "on", "unsupported"),
            ("renderD134", "amdgpu", "", "suspended"),
            ("renderD-other", "amdgpu", "auto", "suspended"),
        ] {
            let device = sysfs.join(name).join("device");
            fs::create_dir_all(device.join("power")).unwrap();
            symlink(
                Path::new("/sys/bus/pci/drivers").join(driver),
                device.join("driver"),
            )
            .unwrap();
            if !control.is_empty() {
                fs::write(device.join("power/control"), format!("{control}\n")).unwrap();
            }
            fs::write(device.join("power/runtime_status"), format!("{status}\n")).unwrap();
            fs::write(device.join("power/autosuspend_delay_ms"), "5000\n").unwrap();
        }
        fs::create_dir_all(sysfs.join("renderD135")).unwrap();

        let mut nodes = autosuspending_amdgpu_nodes(&sysfs, &devices);
        nodes.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            nodes
                .iter()
                .map(|node| node.path.clone())
                .collect::<Vec<_>>(),
            ["renderD128", "renderD131", "renderD132", "renderD134"].map(|name| devices.join(name))
        );
        assert_eq!(
            nodes
                .iter()
                .map(|node| node.refresh_every)
                .collect::<Vec<_>>(),
            [
                Some(Duration::from_millis(2500)),
                Some(Duration::from_millis(2500)),
                Some(Duration::from_millis(2500)),
                None
            ]
        );
        assert!(autosuspending_amdgpu_nodes(&root.path().join("missing"), &devices).is_empty());
    }

    #[test]
    fn refresh_requires_an_autosuspend_delay_long_enough_to_extend() {
        assert_eq!(
            refresh_interval("5000\n"),
            Some(Duration::from_millis(2500))
        );
        for delay in ["-1", "0", "20", "unknown"] {
            assert_eq!(refresh_interval(delay), None);
        }
    }

    #[test]
    fn refreshes_successful_nodes_until_the_window_opens() {
        let (pending, stop) = crossbeam_channel::bounded(0);
        let mut pending = Some(pending);
        let node = RenderNode {
            path: "refresh".into(),
            refresh_every: Some(Duration::ZERO),
        };
        let mut opened = 0;
        prepare_node(node, stop, |_| {
            opened += 1;
            if opened == 2 {
                drop(pending.take());
            }
            Ok(())
        });
        assert_eq!(opened, 2);
    }

    #[test]
    fn failed_and_one_shot_opens_do_not_repeat() {
        let (_pending, stop) = crossbeam_channel::bounded(0);
        for (refresh_every, outcome) in [
            (Some(Duration::ZERO), Err(std::io::ErrorKind::NotFound)),
            (None, Ok(())),
        ] {
            let node = RenderNode {
                path: "render".into(),
                refresh_every,
            };
            let mut opened = 0;
            prepare_node(node, stop.clone(), |_| {
                opened += 1;
                assert_eq!(opened, 1);
                outcome.map_err(std::io::Error::from)
            });
            assert_eq!(opened, 1);
        }
    }

    #[test]
    fn an_open_blocked_on_one_node_does_not_delay_another_nodes_refresh() {
        let (pending, stop) = crossbeam_channel::bounded(0);
        let (release, blocked) = crossbeam_channel::bounded::<()>(0);
        let (slow_opened, slow_started) = crossbeam_channel::bounded(0);
        let (fast_opened, fast_progress) = crossbeam_channel::bounded(0);
        let nodes = [
            RenderNode {
                path: "slow".into(),
                refresh_every: None,
            },
            RenderNode {
                path: "fast".into(),
                refresh_every: Some(Duration::from_millis(1)),
            },
        ];
        let worker = std::thread::spawn(move || {
            prepare_nodes(nodes.into(), stop, move |node| {
                if node == Path::new("slow") {
                    let _ = slow_opened.send(());
                    let _ = blocked.recv();
                } else {
                    let _ = fast_opened.send(());
                }
                Ok(())
            });
        });

        let timeout = Duration::from_secs(5);
        slow_started.recv_timeout(timeout).unwrap();
        fast_progress.recv_timeout(timeout).unwrap();
        fast_progress.recv_timeout(timeout).unwrap();
        drop(pending);
        drop(release);
        drop(fast_progress);
        worker.join().unwrap();
    }
}
