//! The status bar's reading of how loaded this window's device is: its
//! processors, memory and home disk, each as a ring and a percentage.
//!
//! The daemon on the device sends a reading only when a figure shown here
//! moves, so a steady device redraws nothing.
use super::*;
use crate::device::{DeviceEndpoint, registry};
use crate::device_stats::{CRITICAL_PERCENT, DeviceStats, WARNING_PERCENT};
use crate::interaction::{RichTip, TipRow};
use cosmic::iced::futures::SinkExt;

/// What the window knows of its device's load.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DeviceLoad {
    /// No reading has arrived on the current connection yet.
    #[default]
    Waiting,
    Live(DeviceStats),
    /// The device is not reporting; the reason is shown on hover.
    Unavailable(String),
}

/// One figure as the bar draws it.
struct Gauge {
    label: &'static str,
    percent: Option<u8>,
}

/// How much a figure asks for attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Unknown,
    Normal,
    Warning,
    Critical,
}

impl Gauge {
    fn level(&self) -> Level {
        match self.percent {
            None => Level::Unknown,
            Some(percent) if percent >= CRITICAL_PERCENT => Level::Critical,
            Some(percent) if percent >= WARNING_PERCENT => Level::Warning,
            Some(_) => Level::Normal,
        }
    }

    /// The ring's tone: the default accent unless the figure is high.
    fn tone(&self) -> Option<design::Tone> {
        match self.level() {
            Level::Critical => Some(design::Tone::Themed(design::destructive_color)),
            Level::Warning => Some(design::Tone::Themed(design::warning_color)),
            Level::Normal | Level::Unknown => None,
        }
    }

    /// The figure beside the ring, in ordinary ink: the ring's tone already
    /// says a reading is high.
    fn text_class(&self) -> cosmic::theme::Text {
        match self.level() {
            Level::Critical | Level::Warning | Level::Normal => cosmic::theme::Text::Default,
            Level::Unknown => cosmic::theme::Text::Custom(design::muted_text),
        }
    }
}

fn gauges(load: &DeviceLoad) -> [Gauge; 3] {
    let stats = match load {
        DeviceLoad::Live(stats) => Some(stats),
        _ => None,
    };
    [
        Gauge {
            label: "CPU",
            percent: stats.and_then(|stats| stats.cpu).map(|cpu| cpu.percent),
        },
        Gauge {
            label: "RAM",
            percent: stats
                .and_then(|stats| stats.memory)
                .and_then(|memory| memory.percent()),
        },
        Gauge {
            label: "Disk",
            percent: stats
                .and_then(|stats| stats.disk)
                .and_then(|disk| disk.percent()),
        },
    ]
}

/// A size as people read one: gigabytes to a tenth below a hundred, whole
/// gigabytes below a thousand, and terabytes to a hundredth above.
fn size(bytes: u64) -> String {
    let gigabytes = bytes as f64 / 1e9;
    if gigabytes < 100.0 {
        format!("{gigabytes:.1} GB")
    } else if gigabytes < 999.5 {
        format!("{gigabytes:.0} GB")
    } else {
        format!("{:.2} TB", gigabytes / 1e3)
    }
}

/// The hover text: what each figure measures, in full, under the device's
/// name.
pub(super) fn detail(load: &DeviceLoad, device: &str) -> RichTip<'static> {
    let (title, device) = match device {
        "This device" => ("This computer".to_owned(), "this computer"),
        device => (device.to_owned(), device),
    };
    let stats = match load {
        DeviceLoad::Waiting => return RichTip::new(format!("Reading {device}'s load…")),
        DeviceLoad::Unavailable(reason) => return RichTip::new(reason.clone()),
        DeviceLoad::Live(stats) => stats,
    };
    let missing = |label: &'static str, why: &'static str| TipRow::new(label, why).secondary();
    RichTip::new(title).rows([
        match stats.cpu {
            Some(cpu) => TipRow::new("CPU", format!("{}%", cpu.percent)).detail(format!(
                "{} core{} · load average {:.1}",
                cpu.cores,
                if cpu.cores == 1 { "" } else { "s" },
                f64::from(cpu.load_centi) / 100.0
            )),
            None => missing("CPU", "measuring…"),
        },
        match stats.memory {
            Some(memory) => TipRow::new(
                "Memory",
                format!("{} of {}", size(memory.used), size(memory.total)),
            )
            .detail_maybe(
                (memory.swap_total > 0).then(|| format!("swap {}", size(memory.swap_used))),
            ),
            None => missing("Memory", "unavailable"),
        },
        match stats.disk {
            Some(disk) => TipRow::new(
                "Home disk",
                format!("{} of {}", size(disk.used), size(disk.total)),
            ),
            None => missing("Home disk", "unavailable"),
        },
    ])
}

impl Cagents {
    /// One connection per window watches its device while the status bar
    /// shows. Hiding the bar drops the subscription, which hangs up, and the
    /// daemon stops reading the device once no window watches.
    pub(super) fn device_load_subscription(&self) -> Subscription<Message> {
        if !self.settings.show_status_bar {
            return Subscription::none();
        }
        Subscription::run_with(registry().primary(), watch_load).map(Message::DeviceLoad)
    }

    /// The device's load for the status bar: read-only, beside the device
    /// chooser it describes. In a compact window the labels drop and the
    /// rings keep their order.
    pub(super) fn device_load_status(&self, compact: bool) -> Element<'_, Message> {
        let selected = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        let load = &self.device_ui.load;
        let items: Vec<Element<'_, Message>> = gauges(load)
            .into_iter()
            .map(|gauge| {
                let ring = match gauge.percent {
                    Some(percent) => crate::ui_controls::budget_radial_toned(
                        f32::from(percent) / 100.0,
                        gauge.tone(),
                    ),
                    // An empty ring: there is a figure here, just none known.
                    None => crate::ui_controls::budget_radial_toned(0.0, None),
                };
                let value = gauge
                    .percent
                    .map_or_else(|| "—".to_owned(), |percent| format!("{percent}%"));
                let mut parts = vec![ring];
                if !compact {
                    parts.push(
                        design::caption(gauge.label)
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into(),
                    );
                }
                parts.push(
                    design::caption(value)
                        .wrapping(cosmic::iced::widget::text::Wrapping::None)
                        .class(gauge.text_class())
                        .into(),
                );
                widget::row::with_children(parts)
                    .spacing(space::XXS * 2.0)
                    .align_y(Alignment::Center)
                    .into()
            })
            .collect();
        let detail = detail(load, super::device_ui::device_label(selected));
        crate::interaction::tooltip_above(
            crate::ui_controls::labelled(
                widget::container(
                    widget::row::with_children(items)
                        .spacing(space::S + space::XXS)
                        .align_y(Alignment::Center),
                )
                .padding(Padding::from([0.0, space::S])),
                detail.plain(),
            ),
            detail,
        )
    }
}

/// The device's readings, from a thread that holds the subscription's
/// connection and reconnects after the daemon or the device goes away.
fn watch_load(
    endpoint: &DeviceEndpoint<'static>,
) -> impl cosmic::iced::futures::Stream<Item = DeviceLoad> + use<> {
    let endpoint = *endpoint;
    cosmic::iced::stream::channel(2, async move |mut output| {
        let (sender, receiver) = async_channel::bounded(1);
        let link = Arc::new(Mutex::new(Link::default()));
        let held = link.clone();
        let spawned = std::thread::Builder::new()
            .name("cagents-device-load".into())
            .spawn(move || {
                let mut unavailable = false;
                while !lock(&held).closed {
                    let mut sent = Sent::Nothing;
                    let watched = watch(endpoint, &sender, &held, &mut sent);
                    unavailable &= sent == Sent::Nothing;
                    // A connection given up on must not stay open through the
                    // retry delay, where the daemon would keep sampling for it.
                    {
                        let mut link = lock(&held);
                        if let Some(hangup) = link.hangup.take() {
                            hangup.hang_up();
                        }
                        if link.closed {
                            break;
                        }
                    }
                    if let Err(error) = &watched {
                        tracing::debug!(%error, "the device's load is not reporting");
                    }
                    // A watch that was reporting keeps its last reading through
                    // one retry, so a daemon restart or update doesn't blank
                    // the bar, and a failure already shown isn't sent again,
                    // which would redraw the window for nothing.
                    if watched.is_err() && sent != Sent::Reading && !unavailable {
                        unavailable = true;
                        let device = endpoint
                            .profile()
                            .map_or("This computer", |device| device.name.as_str());
                        if sender
                            .send_blocking(DeviceLoad::Unavailable(format!(
                                "{device} isn't reporting its load. Retrying…"
                            )))
                            .is_err()
                        {
                            break;
                        }
                    }
                    std::thread::sleep(crate::daemon_health::retry_delay());
                }
            });
        if let Err(error) = spawned {
            let _ = output
                .send(DeviceLoad::Unavailable(format!(
                    "The device's load could not be watched: {error}"
                )))
                .await;
            return;
        }
        let _closed = CloseOnDrop(link);
        while let Ok(load) = receiver.recv().await {
            if output.send(load).await.is_err() {
                break;
            }
        }
    })
}

/// What the subscription and its thread share. Closing and publishing the
/// connection's hangup happen under one lock, so a subscription dropped while
/// the thread connects can never leave it blocked on a connection nobody
/// will end.
#[derive(Default)]
struct Link {
    closed: bool,
    hangup: Option<crate::control::Hangup>,
}

fn lock(link: &Mutex<Link>) -> std::sync::MutexGuard<'_, Link> {
    link.lock().unwrap_or_else(|p| p.into_inner())
}

/// What one connection has shown the window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    Nothing,
    Waiting,
    Reading,
}

/// Watches until the connection ends, recording in `sent` what the window
/// was shown.
fn watch(
    endpoint: DeviceEndpoint<'_>,
    sender: &async_channel::Sender<DeviceLoad>,
    link: &Mutex<Link>,
    sent: &mut Sent,
) -> Result<(), String> {
    // Never start a daemon merely to watch it; the window starts one when it
    // needs one, and this reconnects then.
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| error.to_string())?;
    let mut client =
        crate::control::ControlClient::connect(&socket).map_err(|error| error.to_string())?;
    {
        let mut link = lock(link);
        if link.closed {
            return Ok(());
        }
        link.hangup = Some(client.hangup().map_err(|error| error.to_string())?);
    }
    let (mut revision, stats) = client
        .watch_device_stats()
        .map_err(|error| error.to_string())?;
    let closed = |_| "the window closed".to_owned();
    sender
        .send_blocking(stats.map_or(DeviceLoad::Waiting, DeviceLoad::Live))
        .map_err(closed)?;
    *sent = if stats.is_some() {
        Sent::Reading
    } else {
        Sent::Waiting
    };
    loop {
        let (next, stats) = client
            .next_device_stats(revision)
            .map_err(|error| error.to_string())?;
        revision = next;
        sender
            .send_blocking(DeviceLoad::Live(stats))
            .map_err(closed)?;
        *sent = Sent::Reading;
    }
}

/// Ends the watch when the subscription goes: the window closed or hid its
/// status bar.
struct CloseOnDrop(Arc<Mutex<Link>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let mut link = lock(&self.0);
        link.closed = true;
        if let Some(hangup) = link.hangup.take() {
            hangup.hang_up();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_stats::{Cpu, Disk, Memory};

    fn reading(cpu: u8, memory: u64, disk: u64) -> DeviceLoad {
        DeviceLoad::Live(DeviceStats {
            cpu: Some(Cpu {
                percent: cpu,
                cores: 16,
                load_centi: 190,
            }),
            memory: Some(Memory {
                used: memory,
                total: 100,
                swap_used: 0,
                swap_total: 0,
            }),
            disk: Some(Disk {
                used: disk,
                total: 100,
            }),
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stats_watch_uses_the_endpoint_it_was_given() {
        use cagents::{
            device::test_support::ExistingOnlyDevice,
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
            terminal_ipc::{
                ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
                ServerResponse, read_frame, write_frame,
            },
        };
        use std::{
            fs,
            os::{fd::AsRawFd, unix::net::UnixListener},
            path::PathBuf,
            process::Command,
            thread,
            time::Duration,
        };

        const MARKER: &str = "CAGENTS_TEST_DEVICE_STATS_ENDPOINT";
        const TEST: &str = "app::device_load_ui::tests::stats_watch_uses_the_endpoint_it_was_given";
        const WAIT: Duration = Duration::from_secs(5);
        let Some(root) = std::env::var_os(MARKER).map(PathBuf::from) else {
            let root = cagents::test_fixture::tempdir().unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env_clear()
                .env(MARKER, root.path())
                .env("HOME", root.path())
                .env("XDG_RUNTIME_DIR", root.path())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr),
            );
            return;
        };
        let local = registry().primary();
        let (_device, remote_listener) = ExistingOnlyDevice::select(&root).unwrap();
        drop(remote_listener);
        assert!(registry().primary().is_remote());

        let socket = local.existing_socket_path().unwrap();
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let reading = reading(35, 40, 25);
        let DeviceLoad::Live(stats) = reading else {
            unreachable!()
        };
        let server = thread::spawn(move || {
            let mut poll = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll borrows the live listener for one bounded call.
            assert_eq!(
                unsafe { libc::poll(&mut poll, 1, WAIT.as_millis() as _) },
                1
            );
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(WAIT)).unwrap();
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("stats-client"),
                boot_id: BootId::new("stats-boot"),
                host_incarnation: HostIncarnation::new("stats-daemon"),
            };
            for (request, response) in [
                (
                    ClientRequest::Connect {
                        expected_host: None,
                        resume: Vec::new(),
                    },
                    ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                ),
                (
                    ClientRequest::WatchDeviceStats,
                    ServerResponse::DeviceStats {
                        revision: 1,
                        stats: Some(stats),
                    },
                ),
            ] {
                let frame: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert_eq!(frame.request, request);
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(frame.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
        });
        let (samples, readings) = async_channel::bounded(1);
        let mut sent = Sent::Nothing;
        let _ = watch(local, &samples, &Mutex::default(), &mut sent);
        server.join().unwrap();
        assert_eq!(readings.try_recv().unwrap(), reading);
    }

    #[test]
    fn pressure_turns_amber_then_red() {
        let levels = gauges(&reading(79, 80, 90)).map(|gauge| gauge.level());
        assert_eq!(levels, [Level::Normal, Level::Warning, Level::Critical]);
    }

    #[test]
    fn a_device_reading_updates_the_bar_without_projecting_the_workspace() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let before = crate::app::terminal_output_tests::projections();
        let load = reading(35, 40, 25);
        drop(app.update(Message::DeviceLoad(load.clone())));
        assert_eq!(app.device_ui.load, load);
        assert_eq!(crate::app::terminal_output_tests::projections(), before);
    }

    #[test]
    fn an_unknown_device_shows_no_figures() {
        for load in [DeviceLoad::Waiting, DeviceLoad::Unavailable("x".into())] {
            assert!(
                gauges(&load)
                    .iter()
                    .all(|gauge| gauge.level() == Level::Unknown)
            );
        }
        assert_eq!(
            detail(
                &DeviceLoad::Unavailable("fw16 isn't reporting".into()),
                "fw16"
            )
            .plain(),
            "fw16 isn't reporting"
        );
    }

    #[test]
    fn the_detail_names_every_figure() {
        let DeviceLoad::Live(mut stats) = reading(12, 58, 47) else {
            unreachable!()
        };
        stats.memory = Some(Memory {
            used: 9_300_000_000,
            total: 16_000_000_000,
            swap_used: 400_000_000,
            swap_total: 8_000_000_000,
        });
        stats.disk = Some(Disk {
            used: 238_000_000_000,
            total: 1_982_200_000_000,
        });
        assert_eq!(
            detail(&DeviceLoad::Live(stats), "This device").plain(),
            "This computer\nCPU: 12%, 16 cores · load average 1.9\n\
             Memory: 9.3 GB of 16.0 GB, swap 0.4 GB\nHome disk: 238 GB of 1.98 TB"
        );
        assert_eq!(
            detail(&DeviceLoad::Waiting, "This device").plain(),
            "Reading this computer's load…"
        );
    }
}
