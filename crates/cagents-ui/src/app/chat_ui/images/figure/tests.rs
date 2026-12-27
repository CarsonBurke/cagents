use super::*;
use cosmic::iced::advanced::{Layout, Shell, clipboard as native_clipboard, layout, widget::Tree};
use cosmic::iced::{Event, Rectangle, Size, mouse};

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::write_buffer_with_format(
        &mut std::io::Cursor::new(&mut bytes),
        &vec![90; (width * height * 4) as usize],
        width,
        height,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .unwrap();
    bytes
}

fn origin(root: &Path) -> Origin {
    Origin {
        root: root.to_owned(),
        child: false,
        device: None,
    }
}

fn handle(width: u32, height: u32) -> iced::widget::image::Handle {
    iced::widget::image::Handle::from_rgba(width, height, vec![0; (width * height * 4) as usize])
}

fn uri(text: &str) -> markdown::Uri {
    Arc::from(text)
}

fn ready(path: &str) -> Outcome {
    Outcome::Ready {
        handle: handle(2, 1),
        path: Some(path.into()),
        stamp: Some(Stamp {
            modified: None,
            len: 1,
        }),
    }
}

#[test]
fn an_image_names_the_file_a_link_in_the_answer_would_open() {
    let root = Path::new("/work");
    for (url, child, file) in [
        ("docs/x.png", false, Some("/work/docs/x.png")),
        ("./docs/../x.png", false, Some("/work/x.png")),
        ("my%20mockup.png", false, Some("/work/my mockup.png")),
        ("x.png?raw=1#top", false, Some("/work/x.png")),
        ("file:///var/tmp/a%20b.png", true, Some("/var/tmp/a b.png")),
        ("/abs/x.png", true, Some("/abs/x.png")),
        ("docs/x.png", true, None),
    ] {
        assert_eq!(
            located(url, root, child),
            file.map(PathBuf::from),
            "{url} in a child conversation: {child}"
        );
        if let Some(file) = file {
            let opened = crate::document_link::resolve(
                if child {
                    Path::new("/.chat")
                } else {
                    Path::new("/work/.chat")
                },
                url,
            );
            assert!(
                matches!(opened, Ok(crate::document_link::DocumentLink::Local { path, .. }) if path == Path::new(file)),
                "Open image source opens the file previewed for {url}"
            );
        }
    }
    assert_eq!(located("docs/x.png", Path::new("relative"), false), None);
}

#[test]
fn a_local_image_is_read_once_then_only_checked_until_its_file_changes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mockup.png");
    let budget = Budget::new(1024, 1024);
    let read = |url: &str, known| super::read(url, origin(directory.path()), known, None, &budget);
    std::fs::write(&path, png(3, 2)).unwrap();
    let Outcome::Ready {
        handle,
        path: shown,
        stamp,
    } = read("mockup.png", None)
    else {
        panic!("a readable image decodes");
    };
    assert_eq!(
        shown,
        Some(path.clone()),
        "a relative path is shown joined to the root"
    );
    assert!(matches!(
        handle,
        iced::widget::image::Handle::Rgba {
            width: 3,
            height: 2,
            ..
        }
    ));
    assert!(matches!(
        read(path.to_str().unwrap(), stamp),
        Outcome::Unchanged
    ));
    std::fs::write(&path, png(4, 4)).unwrap();
    assert!(
        matches!(read(path.to_str().unwrap(), stamp), Outcome::Ready { .. }),
        "a file rewritten under the same name is decoded again"
    );
}

#[test]
fn images_that_cannot_be_shown_say_why() {
    let directory = tempfile::tempdir().unwrap();
    let budget = Budget::new(1024, 1024);
    let read = |url: &str, origin, known| super::read(url, origin, known, None, &budget);
    std::fs::write(directory.path().join("notes.png"), b"not an image").unwrap();
    let reason = |path: &str, origin: Origin| match read(path, origin, None) {
        Outcome::Failed { reason, .. } => reason,
        _ => panic!("{path} should not decode"),
    };
    assert_eq!(
        reason("missing.png", self::origin(directory.path())),
        Reason::Missing
    );
    match read("missing.png", self::origin(directory.path()), None) {
        Outcome::Failed { detail, .. } => assert_eq!(
            detail,
            directory.path().join("missing.png").display().to_string(),
            "a missing file's tip names the file it looked for"
        ),
        _ => panic!("missing.png should not decode"),
    }
    assert_eq!(
        reason("notes.png", self::origin(directory.path())),
        Reason::NotImage
    );
    assert_eq!(
        reason(".", self::origin(directory.path())),
        Reason::NotImage,
        "a directory is not an image"
    );
    let child = Origin {
        child: true,
        ..self::origin(directory.path())
    };
    assert_eq!(reason("notes.png", child), Reason::Unavailable);
    let Outcome::Failed { stamp, .. } = read("notes.png", origin(directory.path()), None) else {
        panic!("notes.png should not decode");
    };
    assert!(
        matches!(
            read("notes.png", origin(directory.path()), stamp),
            Outcome::Unchanged
        ),
        "a file that is not an image is read again only once it changes"
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_image_is_retried_after_permissions_change_without_a_content_change() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mockup.png");
    let budget = Budget::new(1024, 1024);
    let read = |known| super::read("mockup.png", origin(directory.path()), known, None, &budget);
    std::fs::write(&path, png(3, 2)).unwrap();
    let before = std::fs::metadata(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    // An elevated test process can read a mode-000 file; that environment
    // cannot exercise permission recovery.
    if std::fs::read(&path).is_ok() {
        return;
    }
    let Outcome::Failed { stamp, .. } = read(None) else {
        panic!("the unreadable image reports its failed read");
    };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert_eq!(before.len(), after.len());
    assert!(
        matches!(read(stamp), Outcome::Ready { .. }),
        "read errors retry even when the file's content stamp is unchanged"
    );
}

#[test]
fn a_file_read_defers_until_the_decoder_has_room() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("mockup.png"), png(3, 2)).unwrap();
    let budget = Budget::new(1024, 1024);
    let read = || super::read("mockup.png", origin(directory.path()), None, None, &budget);

    let decoder = budget.block_decoder();
    assert!(matches!(read(), Outcome::Deferred(_)));
    drop(decoder);
    assert!(matches!(read(), Outcome::Ready { .. }));
}

#[test]
fn a_preview_redraws_only_when_what_it_draws_changes() {
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let before = figures.version();
    let request = figures.begin(id, false, false).expect("first sight loads");
    assert!(request.known.is_none());
    assert_eq!(figures.version(), before, "loading draws as not loaded");
    assert!(
        figures.begin(id, false, false).is_none(),
        "one load at a time"
    );
    assert!(
        figures.begin(id, true, false).is_none(),
        "a child transcript names its own images"
    );
    // An answer to an older request is stale.
    figures.complete(id, request.attempt.wrapping_sub(1), ready("/x.png"));
    assert_eq!(figures.version(), before);
    figures.complete(id, request.attempt, ready("/x.png"));
    let shown = figures.version();
    assert_ne!(shown, before);
    assert!(
        figures.begin(id, false, false).is_none(),
        "a preview just checked is trusted"
    );
    if let State::Ready { checked, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *checked -= REVALIDATE;
    }
    let check = figures
        .begin(id, false, false)
        .expect("seen again later, its file is checked");
    assert!(check.known.is_some());
    figures.complete(id, check.attempt, Outcome::Unchanged);
    assert_eq!(
        figures.version(),
        shown,
        "an unchanged file redraws nothing"
    );
}

#[test]
fn another_devices_preview_is_not_rechecked_without_a_stamp() {
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, true).unwrap();
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: handle(1, 1),
            path: Some("/x.png".into()),
            stamp: None,
        },
    );
    if let State::Ready { checked, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *checked -= REVALIDATE_DEVICE;
    }
    assert!(figures.begin(id, false, true).is_none());
    figures.turn_finished();
    assert!(
        figures.begin(id, false, true).is_none(),
        "a device that reports no stamps is never asked again"
    );
}

fn stamp(len: u64) -> Stamp {
    Stamp {
        len,
        modified: Some(Duration::from_secs(1_700_000_000)),
    }
}

/// Shows a device image read under `stamp`, as a first load would.
fn shown_on_device(figures: &Figures, url: &str, stamp: Stamp) -> u64 {
    let id = figures.store().id(Key {
        url: uri(url),
        child: false,
    });
    let request = figures.begin(id, false, true).unwrap();
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: handle(1, 1),
            path: Some(url.into()),
            stamp: Some(stamp),
        },
    );
    id
}

#[test]
fn a_device_preview_is_checked_after_a_while_or_once_a_turn_finishes() {
    let figures = Figures::default();
    let id = shown_on_device(&figures, "/x.png", stamp(1));
    assert!(
        figures.begin(id, false, true).is_none(),
        "seeing a device image again soon asks its daemon nothing"
    );
    if let State::Ready { checked, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *checked -= REVALIDATE;
    }
    assert!(
        figures.begin(id, false, true).is_none(),
        "a device image is checked less often than a local one"
    );
    let sight = figures.store().entries[&id].sight;
    let version = figures.version();
    figures.turn_finished();
    assert_ne!(
        figures.store().entries[&id].sight,
        sight,
        "an image in view asks again when a turn finishes"
    );
    assert_ne!(figures.version(), version);
    let request = figures
        .begin(id, false, true)
        .expect("a finished turn has the image checked however recently it was");
    assert_eq!(request.known, Some(stamp(1)));
    assert!(
        figures.begin(id, false, true).is_none(),
        "one check at a time"
    );
    assert!(matches!(
        figures.complete(id, request.attempt, Outcome::Unchanged),
        Next::Nothing
    ));
    assert!(
        figures.begin(id, false, true).is_none(),
        "an unchanged file is trusted again"
    );
    if let State::Ready { checked, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *checked -= REVALIDATE_DEVICE;
    }
    assert!(figures.begin(id, false, true).is_some());
}

fn device(root: &Path) -> Origin {
    Origin {
        device: Some("fixture-device".into()),
        ..origin(root)
    }
}

fn probe(id: u64, url: &str, known: Option<Stamp>) -> Probe {
    Probe {
        id,
        request: Request {
            url: uri(url),
            attempt: 1,
            known,
        },
    }
}

#[test]
fn a_device_is_asked_about_every_image_in_one_request_and_only_changed_files_are_read() {
    use crate::device_service::{Operation, Reply, Unanswered};
    let probes = vec![
        probe(1, "same.png", Some(stamp(1))),
        probe(2, "/abs/rewritten.png", Some(stamp(1))),
        probe(3, "new.png", None),
        probe(4, "missing.png", Some(stamp(1))),
    ];
    let mut asked = Vec::new();
    let found = super::found(probes.clone(), &device(Path::new("/work")), |operation| {
        asked.push(operation.clone());
        let Operation::ImageStamps { paths, .. } = operation else {
            panic!("only stamps are asked for");
        };
        Ok(Reply::ImageStamps(
            paths
                .iter()
                .map(|path| match path.to_str().unwrap() {
                    "/work/same.png" => Some(stamp(1)),
                    "/abs/rewritten.png" => Some(stamp(2)),
                    "/work/new.png" => Some(stamp(3)),
                    _ => None,
                })
                .collect(),
        ))
    });
    assert_eq!(
        asked,
        vec![Operation::ImageStamps {
            root: "/work".into(),
            paths: vec![
                "/work/same.png".into(),
                "/abs/rewritten.png".into(),
                "/work/new.png".into(),
                "/work/missing.png".into(),
            ],
        }],
        "one request names every image, resolved as reading them would be"
    );
    let found: Vec<_> = found
        .into_iter()
        .map(|probed| (probed.id, probed.found))
        .collect();
    assert_eq!(
        found,
        vec![
            (1, Found::Unchanged),
            (2, Found::Read(Some(stamp(2)))),
            (3, Found::Read(Some(stamp(3)))),
            // Reading says why the file can't be shown.
            (4, Found::Read(None)),
        ]
    );

    // An older device is not asked, and its images are read as before.
    let found = super::found(probes.clone(), &device(Path::new("/work")), |_| {
        Err(Unanswered::Outdated(String::new()))
    });
    assert!(found.iter().all(|probed| probed.found == Found::Read(None)));

    // A device that can't be reached, or answers something else, keeps what
    // is shown, and has what isn't read and asked about again later.
    for answer in [
        Err(Unanswered::Unreached("gone".into())),
        Ok(Reply::ImageStamps(Vec::new())),
    ] {
        let found = super::found(probes.clone(), &device(Path::new("/work")), |_| {
            answer.clone()
        });
        let found: Vec<_> = found
            .into_iter()
            .map(|probed| (probed.id, probed.found))
            .collect();
        assert_eq!(
            found,
            vec![
                (1, Found::Unchanged),
                (2, Found::Unchanged),
                (3, Found::Unanswered),
                (4, Found::Unchanged),
            ]
        );
    }
}

#[test]
fn a_device_image_read_without_its_stamp_is_asked_about_again() {
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, true).unwrap();
    figures.unstamped(id, request.attempt, true);
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: handle(1, 1),
            path: Some("/x.png".into()),
            stamp: None,
        },
    );
    assert!(figures.begin(id, false, true).is_none());
    figures.turn_finished();
    let request = figures
        .begin(id, false, true)
        .expect("an image its device couldn't stamp is asked about again");
    assert_eq!(request.known, None);
    figures.unstamped(id, request.attempt, false);
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: handle(1, 1),
            path: Some("/x.png".into()),
            stamp: Some(stamp(1)),
        },
    );
    assert!(!figures.store().entries[&id].unstamped);
    figures.turn_finished();
    assert_eq!(
        figures.begin(id, false, true).unwrap().known,
        Some(stamp(1)),
        "once stamped it is checked as any other"
    );
}

#[test]
fn a_device_preview_shown_without_a_stamp_stays_shown_when_its_device_cant_say() {
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, true).unwrap();
    assert!(
        !figures.shown(id, request.attempt),
        "a first load shows nothing yet"
    );
    figures.unstamped(id, request.attempt, true);
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: handle(1, 1),
            path: Some("/x.png".into()),
            stamp: None,
        },
    );
    figures.turn_finished();
    let request = figures.begin(id, false, true).unwrap();
    assert!(figures.shown(id, request.attempt));
    figures.complete(id, request.attempt, Outcome::Unchanged);
    assert!(matches!(
        figures.store().entries[&id].state,
        State::Ready { .. }
    ));
    assert!(
        figures.store().entries[&id].unstamped,
        "and is asked about again"
    );
}

#[test]
fn a_look_again_dropped_while_hidden_is_taken_again_once_shown() {
    let figures = Figures::default();
    figures.sync(Path::new("/work"), Some("fixture-device"), None, true);
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, true).unwrap();
    figures.complete(
        id,
        request.attempt,
        Outcome::Failed {
            reason: Reason::Missing,
            detail: String::new(),
            stamp: None,
        },
    );
    if let State::Failed { at, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *at -= RETRY;
    }
    let dropped = figures.begin(id, false, true).unwrap();
    figures.sync(Path::new("/work"), Some("fixture-device"), None, false);
    figures.sync(Path::new("/work"), Some("fixture-device"), None, true);
    assert!(matches!(
        figures.complete(id, dropped.attempt, Outcome::Unchanged),
        Next::Nothing
    ));
    assert!(
        figures.begin(id, false, true).is_some(),
        "the image is looked at again once shown"
    );
}

#[test]
fn a_check_under_way_when_a_turn_finishes_is_asked_again() {
    let figures = Figures::default();
    let id = shown_on_device(&figures, "/x.png", stamp(1));
    figures.turn_finished();
    let early = figures.begin(id, false, true).unwrap();
    figures.turn_finished();
    assert!(
        matches!(
            figures.complete(id, early.attempt, Outcome::Unchanged),
            Next::Nothing
        ),
        "what was found before the turn's last write is dropped"
    );
    let request = figures
        .begin(id, false, true)
        .expect("the image is checked again after the turn");
    assert_ne!(request.attempt, early.attempt);
    assert_eq!(request.known, Some(stamp(1)));
}

#[test]
fn a_long_transcript_asks_a_device_in_bounded_requests() {
    use crate::device_service::{MAX_IMAGE_STAMPS, Operation, Reply};
    let probes: Vec<_> = (0..MAX_IMAGE_STAMPS as u64 + 3)
        .map(|id| probe(id, &format!("/abs/{id}.png"), None))
        .collect();
    let mut sizes = Vec::new();
    let found = super::found(probes, &device(Path::new("/work")), |operation| {
        let Operation::ImageStamps { paths, .. } = operation else {
            panic!("only stamps are asked for");
        };
        sizes.push(paths.len());
        Ok(Reply::ImageStamps(
            paths
                .iter()
                .map(|path| {
                    let id: u64 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
                    Some(stamp(id))
                })
                .collect(),
        ))
    });
    assert_eq!(sizes, vec![MAX_IMAGE_STAMPS, 3]);
    assert!(
        found
            .iter()
            .all(|probed| probed.found == Found::Read(Some(stamp(probed.id))))
    );
}

#[test]
fn a_child_conversations_relative_image_is_not_asked_about() {
    let child = Origin {
        child: true,
        ..device(Path::new("/work"))
    };
    let mut asked = Vec::new();
    let found = super::found(
        vec![probe(1, "docs/x.png", None), probe(2, "/abs/x.png", None)],
        &child,
        |operation| {
            asked.push(operation);
            Ok(crate::device_service::Reply::ImageStamps(vec![Some(
                stamp(1),
            )]))
        },
    );
    assert_eq!(
        asked,
        vec![crate::device_service::Operation::ImageStamps {
            root: "/work".into(),
            paths: vec!["/abs/x.png".into()],
        }]
    );
    assert_eq!(found[0].found, Found::Read(None));
    assert_eq!(found[1].found, Found::Read(Some(stamp(1))));
}

#[test]
fn gathered_images_leave_out_requests_overtaken_since() {
    let figures = Figures::default();
    let id = shown_on_device(&figures, "/x.png", stamp(1));
    figures.turn_finished();
    let request = figures.begin(id, false, true).unwrap();
    assert!(
        figures.gather(Probe { id, request }),
        "the first schedules the request"
    );
    let other = shown_on_device(&figures, "/y.png", stamp(1));
    figures.turn_finished();
    let request = figures.begin(other, false, true).unwrap();
    assert!(!figures.gather(Probe { id: other, request }));
    // Another device forgets what was read before.
    figures.sync(Path::new("/work"), Some("other"), None, true);
    figures.sync(Path::new("/work"), Some("fixture-device"), None, true);
    assert!(figures.gathered().is_empty());
    assert!(figures.gathered().is_empty(), "taken once");
}

#[test]
fn previews_beyond_the_limit_give_their_pixels_back_and_keep_their_room() {
    let figures = Figures::default();
    let ids: Vec<u64> = (0..READY + 2)
        .map(|index| {
            let id = figures.store().id(Key {
                url: uri(&format!("/{index}.png")),
                child: false,
            });
            let request = figures.begin(id, false, false).unwrap();
            figures.complete(id, request.attempt, ready("/x.png"));
            id
        })
        .collect();
    let store = figures.store();
    let ready = store
        .entries
        .values()
        .filter(|entry| matches!(entry.state, State::Ready { .. }))
        .count();
    assert_eq!(ready, READY);
    for id in &ids[..2] {
        assert!(
            matches!(
                store.entries[id].state,
                State::Unseen { size: Some((2, 1)) }
            ),
            "the least recently seen are released first"
        );
    }
}

#[test]
fn a_hidden_conversation_releases_its_previews_and_another_directory_forgets_them() {
    let figures = Figures::default();
    figures.sync(Path::new("/work"), None, None, true);
    let id = figures.store().id(Key {
        url: uri("docs/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, false).unwrap();
    figures.complete(id, request.attempt, ready("/work/docs/x.png"));
    figures.sync(Path::new("/work"), None, None, false);
    assert!(matches!(
        figures.store().entries[&id].state,
        State::Unseen { size: Some(_) }
    ));
    let request = figures.begin(id, false, false).unwrap();
    figures.complete(id, request.attempt, ready("/work/docs/x.png"));
    figures.sync(Path::new("/elsewhere"), None, None, true);
    assert!(matches!(
        figures.store().entries[&id].state,
        State::Unseen { size: None }
    ));
}

#[test]
fn memory_pressure_waits_without_hiding_a_shown_preview() {
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, false).unwrap();
    let Loaded::Deferred(pressure) = super::super::deferred_for_test() else {
        unreachable!()
    };
    assert!(matches!(
        figures.complete(id, request.attempt, Outcome::Deferred(pressure.clone())),
        Next::Wait(_)
    ));
    assert!(matches!(
        figures.store().entries[&id].state,
        State::Waiting { size: None }
    ));
    let request = figures
        .begin(id, false, false)
        .expect("memory freed, it loads again");
    figures.complete(id, request.attempt, ready("/x.png"));
    if let State::Ready { checked, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *checked -= REVALIDATE;
    }
    let check = figures.begin(id, false, false).unwrap();
    assert!(matches!(
        figures.complete(id, check.attempt, Outcome::Deferred(pressure)),
        Next::Nothing
    ));
    assert!(matches!(
        figures.store().entries[&id].state,
        State::Ready { .. }
    ));
}

#[test]
fn copy_finds_the_preview_drawn_with_the_pixels_clicked() {
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri("/x.png"),
        child: false,
    });
    let request = figures.begin(id, false, false).unwrap();
    let pixels = handle(1, 1);
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: pixels.clone(),
            path: Some("/x.png".into()),
            stamp: None,
        },
    );
    let resolved = figures.resolve(pixels.id()).expect("the shown preview");
    assert_eq!(resolved.path.as_deref(), Some("/x.png"));
    assert!(figures.resolve(handle(1, 1).id()).is_none());
}

/// The element `shared` draws for `url`, laid out in a 600 by 800 viewport.
fn laid_out(
    shared: &Shared,
    target: Target,
    url: &str,
) -> (Element<'static, Message>, Tree, layout::Node) {
    let mut element = shared.view(target, &uri(url), "Mockup");
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(600.0, 800.0)),
    );
    (element, tree, node)
}

fn redraw(
    element: &mut Element<'static, Message>,
    tree: &mut Tree,
    node: &layout::Node,
    viewport: Rectangle,
) -> Vec<Message> {
    let renderer = crate::app::tests::headless_renderer();
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        tree,
        &Event::Window(iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        )),
        Layout::new(node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut native_clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    messages
}

#[test]
fn a_local_image_asks_to_load_only_near_the_viewport_and_a_web_image_never() {
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let shared = Figures::default().shared(false);
    let (mut element, mut tree, node) = laid_out(&shared, target, "docs/mockup.png");
    let far = Rectangle::new(iced::Point::new(0.0, 5_000.0), Size::new(600.0, 800.0));
    assert!(redraw(&mut element, &mut tree, &node, far).is_empty());
    let near = Rectangle::new(iced::Point::ORIGIN, Size::new(600.0, 800.0));
    let messages = redraw(&mut element, &mut tree, &node, near);
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::LoadFigure(found, _))] if *found == target
        ),
        "a local image asks to load once it is near"
    );
    let (mut element, mut tree, node) = laid_out(&shared, target, "https://example.com/x.png");
    assert!(
        redraw(&mut element, &mut tree, &node, near).is_empty(),
        "a web image is never fetched"
    );
}

#[test]
fn a_preview_keeps_to_the_reading_measure_and_its_height_cap() {
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let figures = Figures::default();
    let shared = figures.shared(false);
    for (width, height, url) in [(1600, 900, "/wide.png"), (400, 2000, "/tall.png")] {
        let id = figures.store().id(Key {
            url: uri(url),
            child: false,
        });
        let request = figures.begin(id, false, false).unwrap();
        figures.complete(
            id,
            request.attempt,
            Outcome::Ready {
                handle: handle(width, height),
                path: Some(url.into()),
                stamp: None,
            },
        );
        let (_, _, node) = laid_out(&shared, target, url);
        let preview = node.children()[0].bounds();
        assert!(preview.width <= 600.0, "{url} fits the measure");
        assert!(
            preview.height <= super::super::preview::MAX_HEIGHT + 0.5,
            "{url} keeps to the cap"
        );
        let ratio = preview.width / preview.height;
        assert!(
            (ratio - width as f32 / height as f32).abs() < 0.05,
            "{url} keeps its aspect ratio: {preview:?}"
        );
    }
}

#[test]
fn a_released_preview_keeps_its_rendered_room_during_reads_and_memory_waits() {
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let figures = Figures::default();
    let root = Path::new("/work");
    figures.sync(root, None, None, true);
    let shared = figures.shared(false);
    let url = "/wide.png";
    let id = figures.store().id(Key {
        url: uri(url),
        child: false,
    });
    let request = figures.begin(id, false, false).unwrap();
    figures.complete(
        id,
        request.attempt,
        Outcome::Ready {
            handle: handle(1200, 300),
            path: Some(url.into()),
            stamp: None,
        },
    );
    let (_, _, shown) = laid_out(&shared, target, url);
    let room = shown.size();
    assert_eq!(room, Size::new(600.0, 151.0));
    let keeps_room = || {
        let (_, _, node) = laid_out(&shared, target, url);
        assert_eq!(node.size(), room, "rebuilding the view keeps its footprint");
    };

    figures.sync(root, None, None, false);
    figures.sync(root, None, None, true);
    keeps_room();
    let request = figures.begin(id, false, false).unwrap();
    keeps_room();
    let Loaded::Deferred(pressure) = super::super::deferred_for_test() else {
        unreachable!()
    };
    figures.complete(id, request.attempt, Outcome::Deferred(pressure));
    keeps_room();
    // A new widget for a waiting preview must not bypass the memory waiter.
    let (mut element, mut tree, node) = laid_out(&shared, target, url);
    let viewport = Rectangle::new(iced::Point::ORIGIN, Size::new(600.0, 800.0));
    assert!(redraw(&mut element, &mut tree, &node, viewport).is_empty());

    // Hiding during either the memory wait or the read also preserves size.
    figures.sync(root, None, None, false);
    figures.sync(root, None, None, true);
    keeps_room();
    figures.begin(id, false, false).unwrap();
    figures.sync(root, None, None, false);
    figures.sync(root, None, None, true);
    keeps_room();
    figures.begin(id, false, false).unwrap();
    keeps_room();
}

fn asks(messages: &[Message], target: Target) -> bool {
    matches!(
        messages,
        [Message::ChatUi(Action::LoadFigure(found, _))] if *found == target
    )
}

/// `shared`'s element for `url` drawn again, as a kept row's next view is,
/// over the widget state the last one left.
fn drawn_again(
    shared: &Shared,
    target: Target,
    url: &str,
    tree: &mut Tree,
) -> (Element<'static, Message>, layout::Node) {
    let mut element = shared.view(target, &uri(url), "Mockup");
    tree.diff(element.as_widget_mut());
    let renderer = crate::app::tests::headless_renderer();
    let node = element.as_widget_mut().layout(
        tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(600.0, 800.0)),
    );
    (element, node)
}

#[test]
fn an_image_coming_back_into_view_asks_again() {
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let shared = Figures::default().shared(false);
    let (mut element, mut tree, node) = laid_out(&shared, target, "/x.png");
    let near = Rectangle::new(iced::Point::ORIGIN, Size::new(600.0, 800.0));
    let far = Rectangle::new(iced::Point::new(0.0, 5_000.0), Size::new(600.0, 800.0));
    assert!(asks(&redraw(&mut element, &mut tree, &node, near), target));
    assert!(redraw(&mut element, &mut tree, &node, near).is_empty());
    assert!(matches!(
        redraw(&mut element, &mut tree, &node, far).as_slice(),
        [Message::ChatUi(Action::FigureOutOfSight)]
    ));
    assert!(
        asks(&redraw(&mut element, &mut tree, &node, near), target),
        "scrolled back, a preview checks its file again"
    );
}

#[test]
fn an_image_that_could_not_be_shown_is_looked_at_again_while_in_view() {
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let figures = Figures::default();
    let shared = figures.shared(false);
    let (mut element, mut tree, node) = laid_out(&shared, target, "/x.png");
    let near = Rectangle::new(iced::Point::ORIGIN, Size::new(600.0, 800.0));
    assert!(asks(&redraw(&mut element, &mut tree, &node, near), target));
    let id = figures.store().ids[&Key {
        url: uri("/x.png"),
        child: false,
    }];
    let request = figures.begin(id, false, false).unwrap();
    let failed = Outcome::Failed {
        reason: Reason::Missing,
        detail: "/x.png".into(),
        stamp: None,
    };
    assert!(matches!(
        figures.complete(id, request.attempt, failed),
        Next::Recheck
    ));
    let (mut element, node) = drawn_again(&shared, target, "/x.png", &mut tree);
    assert!(
        redraw(&mut element, &mut tree, &node, near).is_empty(),
        "the failure is shown without asking again at once"
    );
    let before = figures.version();
    figures.recheck(id);
    assert_ne!(figures.version(), before, "the line draws again");
    let (mut element, node) = drawn_again(&shared, target, "/x.png", &mut tree);
    assert!(
        asks(&redraw(&mut element, &mut tree, &node, near), target),
        "the line still in view asks again"
    );
    if let State::Failed { at, .. } = &mut figures.store().entries.get_mut(&id).unwrap().state {
        *at -= RETRY;
    }
    assert!(
        figures.begin(id, false, false).is_some(),
        "and the file is looked for again"
    );
}

#[test]
fn hiding_a_conversation_drops_loads_in_flight_and_asks_again_once_shown() {
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let figures = Figures::default();
    figures.sync(Path::new("/work"), None, None, true);
    let shared = figures.shared(false);
    let (mut element, mut tree, node) = laid_out(&shared, target, "/x.png");
    let near = Rectangle::new(iced::Point::ORIGIN, Size::new(600.0, 800.0));
    assert!(asks(&redraw(&mut element, &mut tree, &node, near), target));
    let id = figures.store().ids[&Key {
        url: uri("/x.png"),
        child: false,
    }];
    let request = figures.begin(id, false, false).unwrap();
    figures.sync(Path::new("/work"), None, None, false);
    assert!(matches!(
        figures.store().entries[&id].state,
        State::Unseen { .. }
    ));
    assert!(
        matches!(
            figures.complete(id, request.attempt, ready("/x.png")),
            Next::Nothing
        ),
        "an answer for the hidden conversation is stale"
    );
    figures.sync(Path::new("/work"), None, None, true);
    let (mut element, node) = drawn_again(&shared, target, "/x.png", &mut tree);
    assert!(
        asks(&redraw(&mut element, &mut tree, &node, near), target),
        "shown again, the image still in view asks once more"
    );
}

#[test]
fn a_tooltips_address_is_cut_with_an_ellipsis_and_a_name_only_bounded() {
    assert_eq!(clipped("mockup", 6), "mockup");
    assert_eq!(clipped("mockups", 6), "mocku…");
    assert_eq!(clipped(&"é".repeat(500), TIP).chars().count(), TIP);
    // A link fades its name, so the name it is given ends in no ellipsis.
    assert_eq!(first("mockups", 6), "mockup");
    assert_eq!(first("mockup", 6), "mockup");
    assert_eq!(first(&"é".repeat(500), TIP).chars().count(), TIP);
}

#[test]
fn a_pull_requests_picture_is_read_from_the_chats_repository_and_nowhere_else() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet"]);
    std::fs::write(root.join("after.png"), png(3, 2)).unwrap();
    git(&["add", "."]);
    git(&["commit", "--quiet", "--message", "after"]);
    let commit = git(&["rev-parse", "HEAD"]);
    // What the address names stays what it was.
    std::fs::write(root.join("after.png"), png(4, 4)).unwrap();
    let address = |commit: &str| format!("https://github.com/o/r/blob/{commit}/after.png?raw=true");
    let budget = Budget::new(1024, 1024);
    let read = |url: &str| super::read(url, origin(root), None, None, &budget);
    assert!(matches!(
        read(&address(&commit)),
        Outcome::Ready {
            handle: iced::widget::image::Handle::Rgba {
                width: 3,
                height: 2,
                ..
            },
            path: None,
            stamp: None,
        }
    ));
    let undecodable = |contents: &[u8]| {
        std::fs::write(root.join("after.png"), contents).unwrap();
        git(&["commit", "--quiet", "--all", "--message", "broken"]);
        match read(&address(&git(&["rev-parse", "HEAD"]))) {
            Outcome::Failed { reason, .. } => reason,
            _ => panic!("it should not decode"),
        }
    };
    assert_eq!(undecodable(b"not an image"), Reason::NotImage);
    assert_eq!(
        undecodable(&vec![0; chat::MAX_INLINE_IMAGE_BYTES + 1]),
        Reason::TooLarge
    );
    let elsewhere = address("0123456789abcdef0123456789abcdef01234567");
    let absent = read(&elsewhere);
    assert!(matches!(absent, Outcome::Failed { .. }));

    // One the repository lacks keeps its link, and isn't looked for in a loop.
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let figures = Figures::default();
    let id = figures.store().id(Key {
        url: uri(&elsewhere),
        child: false,
    });
    let request = figures.begin(id, false, false).unwrap();
    assert!(matches!(
        figures.complete(id, request.attempt, absent),
        Next::Nothing
    ));
    let (mut element, mut tree, node) = laid_out(&figures.shared(false), target, &elsewhere);
    let near = Rectangle::new(iced::Point::ORIGIN, Size::new(600.0, 800.0));
    assert!(asks(&redraw(&mut element, &mut tree, &node, near), target));
    assert!(figures.begin(id, false, false).is_none(), "too soon");
}

#[test]
fn a_mentioned_picture_that_is_missing_adds_nothing_and_is_not_looked_for_on_a_timer() {
    let figures = Figures::default();
    let shared = figures.shared(false);
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let committed = format!("https://github.com/o/r/blob/{commit}/x.png");
    let failed = |reason| Outcome::Failed {
        reason,
        detail: String::new(),
        stamp: None,
    };
    for (url, reason) in [
        (committed.as_str(), Reason::Unavailable),
        ("/gone.png", Reason::Missing),
        ("/notes.png", Reason::NotImage),
        ("rel.png", Reason::Unavailable),
    ] {
        let url = uri(url);
        assert_eq!(shared.look(&url), Look::Coming, "{url}");
        let mut element = shared.place(target, &url);
        let mut tree = Tree::new(element.as_widget());
        let renderer = crate::app::tests::headless_renderer();
        let size = Size::new(600.0, 800.0);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let messages = redraw(&mut element, &mut tree, &node, Rectangle::with_size(size));
        assert!(asks(&messages, target), "its place asks for {url}");
        let id = figures.store().ids[&Key {
            url: url.clone(),
            child: false,
        }];
        let version = figures.version();
        let request = figures.begin(id, false, false).unwrap();
        assert!(matches!(
            figures.complete(id, request.attempt, failed(reason)),
            Next::Nothing
        ));
        assert_eq!(shared.look(&url), Look::Absent, "{url}");
        assert_eq!(figures.version(), version, "{url} redraws nothing");
    }

    // Shown as an image too, it is looked for afresh and says it is missing.
    let gone = uri("/gone.png");
    shared.written(&gone);
    assert_eq!(shared.look(&gone), Look::Coming);
    let id = figures.store().ids[&Key {
        url: gone.clone(),
        child: false,
    }];
    let request = figures.begin(id, false, false).unwrap();
    assert!(matches!(
        figures.complete(id, request.attempt, failed(Reason::Missing)),
        Next::Recheck
    ));

    shared.show_for_test("/there.png", (3, 2));
    assert_eq!(shared.look(&uri("/there.png")), Look::Picture(Some((3, 2))));
}

#[test]
fn a_committed_picture_the_repository_cannot_show_says_why() {
    let figures = Figures::default();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let url = uri(&format!("https://github.com/o/r/blob/{commit}/x.png"));
    let id = figures.store().id(Key {
        url: url.clone(),
        child: false,
    });
    assert_eq!(figures.shared(false).look(&url), Look::Coming);
    assert!(
        figures.begin(id, false, true).is_none(),
        "a device's repository isn't read here"
    );
    assert_eq!(
        figures.shared(false).look(&url),
        Look::Absent,
        "so it isn't shown as loading"
    );
    assert_eq!(Reason::TooLarge.label(), "Too large to preview");

    let entry = viewer_entry(&url, &origin(Path::new("/work"))).unwrap();
    assert_eq!(
        (entry.label.as_str(), entry.path.as_str()),
        ("x.png", &*url)
    );
    assert!(
        viewer_entry(&url, &device(Path::new("/work"))).is_none(),
        "a device's repository isn't read here"
    );
}

#[test]
fn a_file_changed_after_its_message_says_so() {
    let at = Some(1_000_000);
    let modified = |millis| Some(Duration::from_millis(millis));
    assert!(!changed_since(at, modified(999_000)));
    assert!(!changed_since(at, modified(1_002_000)), "written with it");
    assert!(changed_since(at, modified(1_002_001)));
    assert!(
        !changed_since(None, modified(2_000_000)),
        "still being written"
    );
    assert!(
        !changed_since(at, None),
        "a picture at a commit never changes"
    );
}

/// Presses the preview of `url` as the message kept under `key` shows it.
fn open_from(app: &mut Cagents, target: Target, key: &str, url: &str) {
    let shared = app.chat_runtime(target).unwrap().presentation_cache()[key]
        .figures
        .clone();
    let (mut element, mut tree, node) = laid_out(&shared, target, url);
    let preview = node.children()[0].bounds();
    let mut messages = Vec::new();
    crate::app::chat_ui::test_support::click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &crate::app::tests::headless_renderer(),
        mouse::Cursor::Available(preview.center()),
        &Rectangle::with_size(Size::new(600.0, 800.0)),
        &mut messages,
    );
    let action = messages
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(action @ Action::Figure(..)) => Some(action),
            _ => None,
        })
        .expect("a press opens the picture");
    drop(app.handle_chat_action(action));
}

/// The files the open viewer steps through, and the place of the one shown.
fn stepped(app: &Cagents, target: Target) -> (Vec<String>, usize) {
    let gallery = app.image_viewer(ViewerHost::Pane(target)).unwrap();
    let names = gallery.entries.iter().map(|entry| {
        let (_, name) = entry.path.rsplit_once('/').unwrap();
        name.to_owned()
    });
    (names.collect(), gallery.position().0)
}

#[test]
fn a_picture_opens_with_the_others_of_its_own_answer() {
    use crate::app::chat_ui::test_support::{mounted_chat, said};
    let (mut app, target, _handle) = mounted_chat(&[
        said(
            "first",
            chat::Role::Assistant,
            "| Before | After |\n|---|---|\n| ![Before](/z.png) | ![After](/a.png) |",
        ),
        said("ask", chat::Role::User, "And the rest?"),
        said(
            "second",
            chat::Role::Assistant,
            "![After](/a.png)\n\n![Web](https://example.com/w.png)\n\n\
             ![Gone](/gone.png)\n\nIt is `/named.png`.\n\n\
             ![Later](/later.png)\n\n![Again](/a.png)",
        ),
        said("third", chat::Role::User, "Thanks"),
        said("alone", chat::Role::Assistant, "![After](/a.png)"),
    ]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let pixels = |app: &Cagents| match app
        .image_viewer(ViewerHost::Pane(target))
        .unwrap()
        .selected_image(ViewerHost::Pane(target))
    {
        Some(ImageRef::Viewer(_, image)) => Some(image),
        _ => None,
    };
    let answer = |runtime: &mut Runtime, url: &str, outcome: Outcome| {
        let id = runtime.figures.store().id(Key {
            url: uri(url),
            child: false,
        });
        let attempt = runtime.figures.begin_for_test(id);
        drop(complete(runtime, id, attempt, outcome));
    };
    let [before, after] = [(2, 1), (1, 2)].map(|(width, height)| handle(width, height));
    for (url, handle) in [("/z.png", &before), ("/a.png", &after)] {
        let outcome = Outcome::Ready {
            handle: handle.clone(),
            path: Some(url.into()),
            stamp: None,
        };
        answer(runtime, url, outcome);
    }
    answer(
        runtime,
        "/gone.png",
        Outcome::Failed {
            reason: Reason::Missing,
            detail: String::new(),
            stamp: None,
        },
    );

    open_from(&mut app, target, "first", "/a.png");
    assert_eq!(
        stepped(&app, target),
        (vec!["z.png".to_owned(), "a.png".to_owned()], 2)
    );
    let host = ViewerHost::Pane(target);
    assert!(app.image_viewer(host).unwrap().entries[0].shown().is_none());
    // The other one shows at once, with the pixels the transcript draws.
    drop(app.handle_chat_action(Action::ImageNext(host, false)));
    assert_eq!(stepped(&app, target).1, 1);
    assert_eq!(pixels(&app), Some(before.id()));
    assert!(app.image_viewer(host).unwrap().entries[1].shown().is_none());

    // The same picture in the next answer opens that answer's: without the
    // web one, the missing one and one only named, and once though it is
    // shown twice. One not read yet is read when it is stepped to.
    open_from(&mut app, target, "second", "/a.png");
    assert_eq!(
        stepped(&app, target),
        (vec!["a.png".to_owned(), "later.png".to_owned()], 1)
    );
    assert_eq!(pixels(&app), Some(after.id()));

    open_from(&mut app, target, "alone", "/a.png");
    assert_eq!(stepped(&app, target), (vec!["a.png".to_owned()], 1));
}

/// The pictures of a test's conversation, and which of them is at `url`.
fn figure_at(app: &Cagents, target: Target, url: &str) -> (Figures, u64) {
    let figures = app.chat_runtime(target).unwrap().figures.clone();
    let id = figures.store().id(Key {
        url: uri(url),
        child: false,
    });
    (figures, id)
}

/// Reads the picture at `url`, and answers with `outcome`.
fn answered(app: &mut Cagents, target: Target, url: &str, outcome: Outcome) {
    let (figures, id) = figure_at(app, target, url);
    let attempt = figures.begin_for_test(id);
    drop(app.handle_chat_action(Action::FigureLoaded(target, id, attempt, outcome)));
}

fn of_ten_pixels(url: &str) -> Outcome {
    Outcome::Ready {
        handle: handle(10, 1),
        path: Some(url.into()),
        stamp: None,
    }
}

/// Which of the pictures at `urls` the transcript holds the pixels of.
fn held<'a>(app: &Cagents, target: Target, urls: &[&'a str]) -> Vec<&'a str> {
    urls.iter()
        .copied()
        .filter(|url| {
            let (figures, id) = figure_at(app, target, url);
            figures.ready(id, false).is_some()
        })
        .collect()
}

/// Redraws the transcript with the pictures at `urls` in sight, and returns
/// what it asks for once it is drawn.
fn redrawn_with(app: &Cagents, target: Target, urls: &[&str]) -> Vec<Message> {
    let figures = &app.chat_runtime(target).unwrap().figures;
    let near = Rectangle::with_size(Size::new(600.0, 800.0));
    figures.redrawing();
    for url in urls {
        let (mut element, mut tree, node) = laid_out(&figures.shared(false), target, url);
        redraw(&mut element, &mut tree, &node, near);
    }
    let mut messages = Vec::new();
    figures.redrawn(&mut Shell::new(&mut messages));
    messages
}

/// A picture stepped to while the transcript's pictures hold all the memory
/// takes theirs, the least recently seen first, and each is read again once
/// it is back in sight.
#[test]
fn a_picture_stepped_to_while_memory_is_full_takes_that_of_the_transcripts() {
    use crate::app::chat_ui::test_support::{mounted_chat, said};
    let (mut app, target, _handle) = mounted_chat(&[said(
        "shots",
        chat::Role::Assistant,
        "![A](/a.png)\n\n![B](/b.png)\n\n![C](/c.png)\n\n![Later](/later.png)",
    )]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let urls = ["/a.png", "/b.png", "/c.png"];
    for url in urls {
        answered(&mut app, target, url, of_ten_pixels(url));
    }
    let shared = app.chat_runtime(target).unwrap().figures.shared(false);
    let (mut element, mut tree, node) = laid_out(&shared, target, "/a.png");
    let near = Rectangle::with_size(Size::new(600.0, 800.0));
    redraw(&mut element, &mut tree, &node, near);
    assert!(redrawn_with(&app, target, &["/a.png"]).is_empty());

    open_from(&mut app, target, "shots", "/a.png");
    let host = ViewerHost::Pane(target);
    drop(app.handle_chat_action(Action::ImageNext(host, false)));
    assert_eq!(stepped(&app, target).1, 4);
    let deferred = |app: &mut Cagents, bytes| {
        let (serial, id) = app.image_viewer(host).unwrap().awaiting();
        let loaded = Loaded::Deferred(Pressure::on_pixels(bytes)).into();
        drop(app.handle_chat_action(Action::ViewerLoaded(host, serial, id, loaded)));
    };
    // Each holds 40 bytes, so two make room for 41.
    deferred(&mut app, 41);
    assert_eq!(
        held(&app, target, &urls),
        ["/a.png"],
        "the one last seen stays"
    );
    // Another read took that memory first: the viewer asks for more.
    deferred(&mut app, 4);
    assert!(held(&app, target, &urls).is_empty());

    let (mut element, node) = drawn_again(&shared, target, "/a.png", &mut tree);
    assert!(
        asks(&redraw(&mut element, &mut tree, &node, near), target),
        "the transcript reads it again where it is in sight"
    );
}

/// A picture in sight that waits for memory gets that of pictures out of
/// sight, never that of another in sight, which would take it back.
#[test]
fn a_waiting_picture_gets_the_memory_of_those_out_of_sight_only() {
    use crate::app::chat_ui::test_support::{mounted_chat, said};
    let (mut app, target, _handle) = mounted_chat(&[said(
        "shots",
        chat::Role::Assistant,
        "![A](/a.png)\n\n![B](/b.png)\n\n![C](/c.png)",
    )]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let urls = ["/a.png", "/b.png"];
    for url in urls {
        answered(&mut app, target, url, of_ten_pixels(url));
    }
    let short = |bytes| Outcome::Deferred(Pressure::on_pixels(bytes));
    assert!(redrawn_with(&app, target, &["/a.png", "/c.png"]).is_empty());
    answered(&mut app, target, "/c.png", short(40));
    assert_eq!(held(&app, target, &urls), ["/a.png"]);

    // With only a picture in sight left to take from, it waits, and doesn't
    // ask again at every redraw.
    answered(&mut app, target, "/c.png", short(1000));
    assert_eq!(held(&app, target, &urls), ["/a.png"]);
    assert!(redrawn_with(&app, target, &["/a.png", "/c.png"]).is_empty());

    // Scrolled away, that one gives its memory up.
    let messages = redrawn_with(&app, target, &["/c.png"]);
    assert!(
        asks_for_room(&messages),
        "the waiting picture asks for room"
    );
    drop(app.handle_chat_action(Action::MakeImageRoom));
    assert!(held(&app, target, &urls).is_empty());
    assert!(redrawn_with(&app, target, &["/c.png"]).is_empty());
}

fn asks_for_room(messages: &[Message]) -> bool {
    matches!(messages, [Message::ChatUi(Action::MakeImageRoom)])
}

/// What reading a picture `width` pixels wide and one high within `budget`
/// finds. Each pixel takes four bytes.
fn read_within(budget: &Budget, url: &str, width: u32) -> Outcome {
    match bounded_handle(png(width, 1), budget) {
        Loaded::Ready(handle) => Outcome::Ready {
            handle,
            path: Some(url.into()),
            stamp: None,
        },
        Loaded::Deferred(pressure) => Outcome::Deferred(pressure),
        Loaded::Unavailable | Loaded::Failed(_) => panic!("a small picture decodes"),
    }
}

/// The wait of a picture whose read was put off.
type Wait = iced::futures::stream::BoxStream<'static, iced::runtime::Action<AppAction>>;
type AppAction = cosmic::Action<Message>;

/// Has the picture at `url`, `width` pixels wide, read within `budget`, which
/// is too full for it, and returns its wait.
fn waits(app: &mut Cagents, target: Target, url: &str, width: u32, budget: &Budget) -> Wait {
    let (figures, id) = figure_at(app, target, url);
    let attempt = figures.begin_for_test(id);
    let outcome = read_within(budget, url, width);
    assert!(matches!(outcome, Outcome::Deferred(_)));
    let task = app.handle_chat_action(Action::FigureLoaded(target, id, attempt, outcome));
    let mut wait = iced::runtime::task::into_stream(task).expect("it waits for memory");
    // A task yields once before it starts.
    assert!(heard(&mut wait).is_none());
    wait
}

/// What `wait` asks for, if it has heard of memory given back.
fn heard(wait: &mut Wait) -> Option<Action> {
    use iced::futures::{FutureExt, StreamExt};
    match wait.next().now_or_never()?? {
        iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(action))) => Some(action),
        _ => panic!("a wait only asks for its picture"),
    }
}

/// A chat whose answer shows four pictures, in the state
/// [`large_picture_waits`] leaves it in.
fn a_large_picture_waiting() -> (Cagents, Target, Budget, Wait) {
    use crate::app::chat_ui::test_support::{mounted_chat, said};
    let (mut app, target, _handle) = mounted_chat(&[said(
        "shots",
        chat::Role::Assistant,
        "![A](/a.png)\n\n![B](/b.png)\n\n![Large](/large.png)\n\n![Next](/next.png)",
    )]);
    let (budget, large) = large_picture_waits(&mut app, target);
    (app, target, budget, large)
}

/// Within a budget of 100 bytes, two pictures of 40 each are read, and one of
/// 96 waits: all are in sight.
fn large_picture_waits(app: &mut Cagents, target: Target) -> (Budget, Wait) {
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let budget = Budget::new(4096, 100);
    let pictures = ["/a.png", "/b.png"];
    redrawn_with(app, target, &["/a.png", "/b.png", "/large.png"]);
    for url in pictures {
        answered(app, target, url, read_within(&budget, url, 10));
    }
    assert_eq!(budget.available_pixels(), 20);
    let mut large = waits(app, target, "/large.png", 24, &budget);
    assert!(heard(&mut large).is_none());
    assert_eq!(held(app, target, &pictures), pictures);
    (budget, large)
}

fn is_unseen(app: &Cagents, target: Target, url: &str) -> bool {
    let (figures, id) = figure_at(app, target, url);
    matches!(figures.store().entries[&id].state, State::Unseen { .. })
}

/// A larger picture that waited first doesn't keep the memory given back for
/// the one in sight, and its own wait ends once it has left sight.
#[test]
fn a_waiting_picture_is_read_though_a_larger_one_waited_first() {
    let (mut app, target, budget, mut large) = a_large_picture_waiting();
    let pictures = ["/a.png", "/b.png"];
    redrawn_with(&app, target, &["/next.png"]);
    drop(app.handle_chat_action(Action::MakeImageRoom));
    assert_eq!(
        held(&app, target, &pictures),
        pictures,
        "nothing is given up for a picture out of sight"
    );
    let mut next = waits(&mut app, target, "/next.png", 10, &budget);
    assert_eq!(held(&app, target, &pictures), ["/b.png"], "one is enough");
    assert_eq!(budget.available_pixels(), 60);

    // The larger one hears of it too, but has left sight.
    let Some(still_short @ Action::FigureLoaded(..)) = heard(&mut large) else {
        panic!("it hears that some memory was given back");
    };
    drop(app.handle_chat_action(still_short));
    assert!(is_unseen(&app, target, "/large.png"));
    assert_eq!(held(&app, target, &pictures), ["/b.png"]);

    assert!(matches!(heard(&mut next), Some(Action::LoadFigure(..))));
    let read = read_within(&budget, "/next.png", 10);
    answered(&mut app, target, "/next.png", read);
    assert_eq!(held(&app, target, &["/next.png"]), ["/next.png"]);

    // Back in sight, the larger one asks again.
    let shared = app.chat_runtime(target).unwrap().figures.shared(false);
    let (mut element, mut tree, node) = laid_out(&shared, target, "/large.png");
    let near = Rectangle::with_size(Size::new(600.0, 800.0));
    assert!(asks(&redraw(&mut element, &mut tree, &node, near), target));
}

/// The same for a picture stepped to in the viewer, which covers the one that
/// waited first.
#[test]
fn a_picture_stepped_to_is_read_though_a_covered_one_waited_first() {
    let (mut app, target, budget, mut large) = a_large_picture_waiting();
    let host = ViewerHost::Pane(target);
    open_from(&mut app, target, "shots", "/a.png");
    drop(app.handle_chat_action(Action::ImageNext(host, false)));
    let Loaded::Deferred(pressure) = bounded_handle(png(10, 1), &budget) else {
        panic!("only 20 bytes are free");
    };
    let (serial, id) = app.image_viewer(host).unwrap().awaiting();
    let deferred = Loaded::Deferred(pressure).into();
    drop(app.handle_chat_action(Action::ViewerLoaded(host, serial, id, deferred)));
    assert_eq!(held(&app, target, &["/a.png", "/b.png"]), ["/b.png"]);

    let Some(still_short) = heard(&mut large) else {
        panic!("it hears that some memory was given back");
    };
    drop(app.handle_chat_action(still_short));
    assert!(is_unseen(&app, target, "/large.png"), "its wait ends");
    assert!(matches!(
        bounded_handle(png(10, 1), &budget),
        Loaded::Ready(_)
    ));
}

/// A covered picture whose read finishes while the viewer still lacks memory
/// gives its own up, as those read before did.
#[test]
fn a_covered_picture_read_late_makes_room_for_the_viewers() {
    let (mut app, target, budget, _large) = a_large_picture_waiting();
    let (figures, late) = figure_at(&app, target, "/next.png");
    let attempt = figures.begin_for_test(late);
    let outcome = read_within(&budget, "/next.png", 5);
    let host = ViewerHost::Pane(target);
    open_from(&mut app, target, "shots", "/a.png");
    drop(app.handle_chat_action(Action::ImageNext(host, true)));
    drop(app.handle_chat_action(Action::ImageNext(host, true)));
    let Loaded::Deferred(pressure) = bounded_handle(png(24, 1), &budget) else {
        panic!("nothing is free");
    };
    let (serial, id) = app.image_viewer(host).unwrap().awaiting();
    let deferred = Loaded::Deferred(pressure).into();
    drop(app.handle_chat_action(Action::ViewerLoaded(host, serial, id, deferred)));
    assert!(held(&app, target, &["/a.png", "/b.png"]).is_empty());
    assert_eq!(budget.available_pixels(), 80);

    drop(app.handle_chat_action(Action::FigureLoaded(target, late, attempt, outcome)));
    assert!(held(&app, target, &["/next.png"]).is_empty());
    assert!(matches!(
        bounded_handle(png(24, 1), &budget),
        Loaded::Ready(_)
    ));
}

/// A picture that waits in one pane is told when one in another pane leaves
/// sight there, and gets its memory.
#[test]
fn a_waiting_picture_gets_the_memory_of_one_scrolled_away_in_another_pane() {
    use crate::app::chat_ui::{
        test_support::{mounted_chat, said},
        tests::{chat_runtime_mut, live_chat},
    };
    let (mut app, target, _handle) = mounted_chat(&[said("shots", chat::Role::Assistant, "Done")]);
    let other = live_chat(&mut app, Some("other"));
    let runtime = chat_runtime_mut(&mut app, other);
    runtime.visible.store(true, Ordering::Relaxed);
    let elsewhere = runtime.target;
    let (budget, _large) = large_picture_waits(&mut app, target);
    redrawn_with(&app, elsewhere, &["/there.png"]);
    let there = read_within(&budget, "/there.png", 5);
    answered(&mut app, elsewhere, "/there.png", there);
    assert_eq!(held(&app, elsewhere, &["/there.png"]), ["/there.png"]);
    assert!(redrawn_with(&app, elsewhere, &["/there.png"]).is_empty());

    assert!(asks_for_room(&redrawn_with(&app, elsewhere, &[])));
    drop(app.handle_chat_action(Action::MakeImageRoom));
    assert!(held(&app, elsewhere, &["/there.png"]).is_empty());
    assert_eq!(
        held(&app, target, &["/a.png", "/b.png"]),
        ["/a.png", "/b.png"],
        "those in sight with it stay"
    );
    assert!(redrawn_with(&app, elsewhere, &[]).is_empty());
}

/// Two panes within a budget of 100 bytes, all their pictures in sight: the
/// first shows two of 40 bytes, and in the second one `width` pixels wide
/// waits.
fn waits_on_another_pane(width: u32) -> (Cagents, Target, Target, Budget, Wait) {
    use crate::app::chat_ui::{
        test_support::{mounted_chat, said},
        tests::{chat_runtime_mut, live_chat},
    };
    let (mut app, target, _handle) = mounted_chat(&[said(
        "shots",
        chat::Role::Assistant,
        "![A](/a.png)\n\n![B](/b.png)",
    )]);
    let other = live_chat(&mut app, Some("other"));
    let waiting = chat_runtime_mut(&mut app, other).target;
    for pane in [target, waiting] {
        let runtime = app.chat_runtime_mut(pane).unwrap();
        runtime.visible.store(true, Ordering::Relaxed);
    }
    let budget = Budget::new(4096, 100);
    let pictures = ["/a.png", "/b.png"];
    redrawn_with(&app, target, &pictures);
    for url in pictures {
        answered(&mut app, target, url, read_within(&budget, url, 10));
    }
    redrawn_with(&app, waiting, &["/next.png"]);
    let mut wait = waits(&mut app, waiting, "/next.png", width, &budget);
    assert!(heard(&mut wait).is_none());
    assert_eq!(held(&app, target, &pictures), pictures);
    (app, target, waiting, budget, wait)
}

/// A viewer that opens in one pane covers its other pictures, and one that
/// waits in another pane gets their memory.
#[test]
fn a_waiting_picture_gets_the_memory_of_those_a_viewer_covers_in_another_pane() {
    let (mut app, target, waiting, budget, mut wait) = waits_on_another_pane(10);
    open_from(&mut app, target, "shots", "/a.png");
    assert_eq!(held(&app, target, &["/a.png", "/b.png"]), ["/a.png"]);
    assert!(matches!(heard(&mut wait), Some(Action::LoadFigure(..))));
    let read = read_within(&budget, "/next.png", 10);
    answered(&mut app, waiting, "/next.png", read);
    assert_eq!(held(&app, waiting, &["/next.png"]), ["/next.png"]);
}

/// The picture a viewer moves off gives its memory up too.
#[test]
fn a_waiting_picture_gets_the_memory_of_one_stepped_off_in_another_pane() {
    let (mut app, target, _, budget, mut wait) = waits_on_another_pane(20);
    open_from(&mut app, target, "shots", "/a.png");
    assert_eq!(held(&app, target, &["/a.png", "/b.png"]), ["/a.png"]);
    drop(app.handle_chat_action(Action::ImageNext(ViewerHost::Pane(target), true)));
    assert!(held(&app, target, &["/a.png", "/b.png"]).is_empty());
    assert_eq!(budget.available_pixels(), 100);
    assert!(matches!(heard(&mut wait), Some(Action::LoadFigure(..))));
}

/// Pictures that join an answer while one of them is open can be stepped to,
/// and the one shown stays as it is.
#[test]
fn pictures_that_join_an_answer_join_its_open_viewer() {
    use crate::app::chat_ui::test_support::{mounted_chat, said};
    use crate::app::chat_ui::{preparation::drain_fixture, tests::publish};
    let written = "![Gone](/gone.png)\n\n![Shown](/shown.png)";
    let (mut app, target, client) = mounted_chat(&[said("live:0", chat::Role::Assistant, written)]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let missing = Outcome::Failed {
        reason: Reason::Missing,
        detail: String::new(),
        stamp: None,
    };
    answered(&mut app, target, "/gone.png", missing);
    answered(&mut app, target, "/shown.png", of_ten_pixels("/shown.png"));
    open_from(&mut app, target, "live:0", "/shown.png");
    let host = ViewerHost::Pane(target);
    drop(app.handle_chat_action(Action::ImageZoom(host, true)));
    let as_shown = |app: &Cagents| {
        let gallery = app.image_viewer(host).unwrap();
        (gallery.shown_pixels(), gallery.zoom_scale(), gallery.reset)
    };
    let before = as_shown(&app);
    assert_eq!(before.1, 1.25);
    assert_eq!(stepped(&app, target), (vec!["shown.png".to_owned()], 1));
    let names =
        |names: &[&str]| -> Vec<String> { names.iter().map(|name| (*name).to_owned()).collect() };
    let says = |app: &mut Cagents, id: &str, text: &str| {
        let item = Arc::new(said(id, chat::Role::Assistant, text));
        publish(app, target, &client, |snapshot| snapshot.items = vec![item]);
        drain_fixture(app.chat_runtime_mut(target).unwrap());
    };

    let longer = format!("{written}\n\n![After](/after.png)");
    says(&mut app, "live:0", &longer);
    assert_eq!(
        stepped(&app, target),
        (names(&["shown.png", "after.png"]), 1)
    );

    // The missing one is written after all, and found when looked for again.
    let (figures, id) = figure_at(&app, target, "/gone.png");
    figures.store().entries.get_mut(&id).unwrap().state = State::Unseen { size: None };
    answered(&mut app, target, "/gone.png", of_ten_pixels("/gone.png"));
    assert_eq!(
        stepped(&app, target),
        (names(&["gone.png", "shown.png", "after.png"]), 2)
    );

    // Its saved form has another ID, and here one more picture.
    let saved = format!("{longer}\n\n![Last](/last.png)");
    says(&mut app, "saved:0", &saved);
    assert_eq!(
        stepped(&app, target),
        (
            names(&["gone.png", "shown.png", "after.png", "last.png"]),
            2
        )
    );
    assert_eq!(
        as_shown(&app),
        before,
        "the picture shown and its zoom stay"
    );
}
