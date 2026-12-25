use super::*;
fn png() -> Vec<u8> {
    let mut bytes = Vec::new();
    image::write_buffer_with_format(
        &mut std::io::Cursor::new(&mut bytes),
        &[1, 2, 3, 255],
        1,
        1,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .unwrap();
    bytes
}
fn image_item(path: String) -> chat::Item {
    chat::Item {
        id: "image".into(),
        role: chat::Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Image {
            path,
            description: "Fixture".into(),
            reference: None,
            steered: false,
        },
    }
}
#[test]
fn managed_remote_preview_uses_backend_receipt_across_different_roots_and_never_local_hint() {
    chat::attachment_assets::with_test_image(|backend_image| {
        let ui_root = tempfile::tempdir().unwrap();
        let ui_hint = ui_root.path().join("coincident-image.png");
        let ui_pixels = png();
        std::fs::write(&ui_hint, &ui_pixels).unwrap();
        assert_ne!(backend_image.path.parent(), Some(ui_root.path()));
        let backend_bytes = std::fs::read(&backend_image.path).unwrap();
        let expected = image::load_from_memory(&backend_bytes)
            .unwrap()
            .into_rgba8()
            .into_raw();
        assert_ne!(
            expected,
            image::load_from_memory(&ui_pixels)
                .unwrap()
                .into_rgba8()
                .into_raw()
        );
        let reference = backend_image.reference.as_ref().unwrap();
        let mut item = image_item(ui_hint.to_string_lossy().into_owned());
        if let ItemContent::Image {
            reference: slot, ..
        } = &mut item.content
        {
            *slot = Some(reference.clone());
        }
        let origin = Origin {
            root: ui_root.path().into(),
            child: false,
            device: Some("backend-with-another-home".into()),
        };
        let read_device = |sent: &chat::ImageReference| {
            chat::attachment_assets::read(sent, crate::device_service::MAX_DEVICE_IMAGE_BYTES)
                .map_err(DeviceFailure::Store)
        };
        let loaded = load_stored_with(&item, &origin, |sent| {
            assert_eq!(sent, reference);
            read_device(sent)
        });
        let Viewed::Loaded(Loaded::Ready(iced::widget::image::Handle::Rgba { pixels, .. })) =
            loaded
        else {
            panic!("valid backend receipt bytes must decode");
        };
        assert_eq!(pixels.as_ref(), expected.as_slice());
        let mut foreign = reference.clone();
        foreign.device = uuid::Uuid::new_v4();
        if let ItemContent::Image {
            reference: slot, ..
        } = &mut item.content
        {
            *slot = Some(foreign);
        }
        // The device's store says why, as this computer's would.
        let loaded = load_stored_with(&item, &origin, read_device);
        assert!(
            matches!(&loaded, Viewed::Unreadable(unreadable) if unreadable.preview().contains("It's stored on another computer, not the device"))
        );
        assert_eq!(
            std::fs::read(ui_hint).unwrap(),
            ui_pixels,
            "foreign receipt never opens or mutates coincident UI pixels"
        );
    });
}

#[test]
fn remote_preview_never_reads_same_named_local_pixels_or_falls_back_after_failure() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("same-path.png");
    std::fs::write(&path, png()).unwrap();
    let origin = Origin {
        root: directory.path().into(),
        child: false,
        device: Some("fixture-device".into()),
    };
    let item = image_item(path.to_string_lossy().into_owned());
    let failed = load_with_request(&item, &origin, |operation| {
        assert!(
            matches!(operation, crate::device_service::Operation::ReadImage { root, path: sent }
                if root == directory.path() && sent == path)
        );
        Err("file missing on device".into())
    });
    assert!(
        matches!(failed, Loaded::Failed(error) if error.contains("same-path.png")
            && error.contains("fixture-device") && error.contains("file missing on device"))
    );
    // A reachable older daemon returning an unsupported reply is equally
    // unable to authorize pixels from this computer's identically named file.
    assert!(
        matches!(load_with_request(&item, &origin, |_| Ok(crate::device_service::Reply::Saved)),
            Loaded::Failed(error) if error.contains("cagents device update"))
    );
    let invalid_remote = load_with_request(&item, &origin, |_| {
        Ok(crate::device_service::Reply::Image(
            b"not remote pixels".to_vec(),
        ))
    });
    assert!(matches!(invalid_remote, Loaded::Failed(_)));
    assert!(matches!(
        load_with_request(&item, &origin, |_| Ok(crate::device_service::Reply::Image(
            png()
        ))),
        Loaded::Ready(_)
    ));
}
#[test]
fn explicit_device_image_links_keep_exact_paths_pixels_and_gallery_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("界 #% literal-*.PNG");
    std::fs::write(&path, png()).unwrap();
    let mut remote = Vec::new();
    image::write_buffer_with_format(
        &mut std::io::Cursor::new(&mut remote),
        &[3, 240, 3, 255],
        1,
        1,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .unwrap();
    let origin = Origin {
        root: "/".into(),
        child: false,
        device: Some("FW16 fixture".into()),
    };
    let Loaded::Ready(handle) = load_file_with_request(
        &path,
        &origin,
        Fit::Full,
        DecodeAdmission::Wait,
        |operation| {
            assert!(
                matches!(operation, crate::device_service::Operation::ReadImage { root, path: sent }
                if root == Path::new("/") && sent == path)
            );
            Ok(crate::device_service::Reply::Image(remote))
        },
    ) else {
        panic!("real remote PNG should decode")
    };
    let iced::widget::image::Handle::Rgba { pixels, .. } = &handle else {
        panic!("decoded pixels")
    };
    assert_eq!(
        pixels.as_ref(),
        &[3, 240, 3, 255],
        "remote pixels must win over the actual different local file"
    );
    let remote = Gallery::file(path.clone(), Some("FW16 fixture"), handle.clone());
    assert!(
        remote.url().is_none(),
        "a remote file cannot launch a local viewer"
    );
    assert_eq!(
        remote.external(),
        Some(External::Device(path.clone())),
        "a device's file opens here once copied from the device"
    );
    assert!(remote.entries[0].label.contains("FW16 fixture"));
    let local = Gallery::file(path.clone(), None, handle.clone());
    assert!(remote.entries[0].stored.is_none() && local.entries[0].stored.is_none());
    assert_eq!(local.url().unwrap().to_file_path().unwrap(), path);

    use std::os::unix::ffi::OsStringExt;
    let opaque = directory
        .path()
        .join(std::ffi::OsString::from_vec(b"image-\xff.png".to_vec()));
    let gallery = Gallery::file(opaque.clone(), None, handle);
    assert_eq!(
        gallery.url().unwrap().to_file_path().unwrap(),
        opaque,
        "file URLs retain non-UTF8 names without a lossy round trip"
    );
}
#[test]
fn concrete_local_names_use_conversation_cwd_and_unknown_child_cwd_fails_closed() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().join("cwd");
    std::fs::create_dir_all(cwd.join("docs")).unwrap();
    std::fs::write(cwd.join("docs/image.png"), png()).unwrap();
    std::fs::write(directory.path().join("image.png"), png()).unwrap();
    let origin = Origin {
        root: cwd,
        child: false,
        device: None,
    };
    let item = image_item("docs/image.png".into());
    assert!(matches!(
        load_with_request(&item, &origin, |_| panic!(
            "local preview must not request device transport"
        )),
        Loaded::Ready(_)
    ));
    let child = Origin {
        child: true,
        ..origin.clone()
    };
    assert!(
        matches!(load_with_request(&item, &child, |_| panic!("unknown child cwd must not be requested")),
            Loaded::Failed(error) if error.contains("child chat's working directory"))
    );
    assert!(matches!(
        load(
            &image_item("../image.png".into()),
            &origin,
            Fit::Full,
            DecodeAdmission::Wait
        ),
        Viewed::Loaded(Loaded::Ready(_))
    ));
    for path in ["docs/image-*.png", "docs/image-{a,b}.png"] {
        assert!(matches!(
            load(
                &image_item(path.into()),
                &origin,
                Fit::Full,
                DecodeAdmission::Wait
            ),
            Viewed::Loaded(Loaded::Failed(_))
        ));
    }
}
#[test]
fn inline_images_do_not_consult_any_device_filesystem() {
    let origin = Origin {
        root: "/unavailable".into(),
        child: true,
        device: Some("remote".into()),
    };
    let path = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png())
    );
    assert!(matches!(
        load_with_request(&image_item(path), &origin, |_| panic!(
            "inline images have no file owner"
        )),
        Loaded::Ready(_)
    ));
}

#[tokio::test]
async fn external_image_open_checks_the_exact_file_before_launching_a_viewer() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tree-real-*.png");
    let url = Url::from_file_path(&path).unwrap();
    let error = open_external_with(url.clone(), |_| async {
        panic!("a missing pattern must never reach a viewer")
    })
    .await
    .unwrap_err();
    assert!(error.contains("tree-real-*.png") && error.contains("Paths are literal"));
    std::fs::write(&path, png()).unwrap();
    open_external_with(url, |found| async move {
        assert_eq!(
            found.to_file_path().unwrap(),
            path,
            "literal metacharacters are preserved"
        );
        Ok(crate::file_manager::Opened::WithApplication)
    })
    .await
    .unwrap();
    let folder = Url::from_file_path(directory.path()).unwrap();
    assert!(
        open_external_with(folder, |_| async { panic!("a directory is not an image") })
            .await
            .is_err()
    );
}

#[test]
fn managed_gallery_cannot_open_a_different_local_hint_externally() {
    chat::attachment_assets::with_test_image(|backend_image| {
        let display = tempfile::tempdir().unwrap();
        let hint = display.path().join("coincident.png");
        std::fs::write(&hint, png()).unwrap();
        let backend_bytes = std::fs::read(&backend_image.path).unwrap();
        assert_ne!(backend_bytes, png());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.new_native_chat(Provider::Codex, Some(display.path().into())));
        let card = app.workspace.focused().unwrap();
        let CardRuntime::Chat(runtime) = app.cards.get_mut(&card).unwrap() else {
            panic!("draft chat");
        };
        let mut item = image_item(hint.to_string_lossy().into_owned());
        if let ItemContent::Image { reference, .. } = &mut item.content {
            *reference = backend_image.reference.clone();
        }
        let item = Arc::new(item);
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.items = vec![item.clone()];
        runtime.snapshot = Arc::new(snapshot);
        let mut cached = CachedItem::new(&item.content, crate::settings::SyntaxTheme::Auto);
        cached.image = bytes_handle(backend_bytes);
        runtime.cache.edit().insert(item.id.clone(), cached);
        let mut gallery = Gallery::new(runtime, &item.id).unwrap();
        assert!(
            gallery.url().is_none(),
            "verified internal pixels must never authorize a coincident external hint"
        );
        // Another app gets a copy of the receipt's bytes, which names
        // no path at all.
        let stored = Some(External::Stored {
            reference: backend_image.reference.clone().unwrap(),
            remote: false,
        });
        assert_eq!(gallery.external(), stored);
        // Bytes read but too large to preview may still open elsewhere.
        gallery.entries[0].error = Some("Cannot preview Image 1".into());
        assert_eq!(gallery.external(), stored);
    });
}

/// An image file in a worktree being deleted isn't handed to another app,
/// as no file there is; a web image has no worktree.
#[test]
fn an_image_in_a_worktree_being_deleted_opens_in_no_other_app() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let worktree = PathBuf::from("/repo/feature");
    app.project_ui.begin_deleting(worktree.clone());

    let file = Url::from_file_path(worktree.join("chart.png")).unwrap();
    assert_eq!(
        app.open_image_externally(External::Url(file), None).units(),
        0
    );
    assert_eq!(
        app.status.take().map(|notice| notice.message).as_deref(),
        Some("That worktree is being deleted.")
    );

    // Neither task is run, so nothing opens here.
    let beside = Url::from_file_path("/repo/other/chart.png").unwrap();
    let web = Url::parse("https://example.com/chart.png").unwrap();
    for url in [beside, web] {
        assert_ne!(
            app.open_image_externally(External::Url(url), None).units(),
            0
        );
        assert!(app.status.is_none());
    }
}

/// A stored image's kept copy goes to the system's opener under the
/// image's own label; a copy that couldn't be kept says why.
#[test]
fn a_kept_stored_image_opens_its_copy_and_a_failure_says_why() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let opened: Arc<std::sync::Mutex<Vec<Url>>> = Arc::default();
    app.system_url_opener =
        cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
    let copy = PathBuf::from("/cache/opened-images/picture.png");
    let reference = chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 3,
        device: uuid::Uuid::new_v4(),
        name: "picture.png".into(),
        sha256: "0".repeat(64),
        extension: "png".into(),
    };
    let task = app.stored_image_kept("Image 3".into(), reference, Ok(copy.clone()));
    let messages = crate::app::tests::current_thread_runtime().block_on(async {
        use iced::futures::StreamExt;
        let mut messages = Vec::new();
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    messages.push(message);
                }
            }
        }
        messages
    });
    assert_eq!(
        *opened.lock().unwrap(),
        [Url::from_file_path(&copy).unwrap()]
    );
    assert!(matches!(
        messages.as_slice(),
        [Message::SystemFileOpened { name, in_dialog: false, result: Ok(cagents_ui_kit::file_manager::Opened::WithApplication) }] if name == "Image 3"
    ));

    // A picture read from the device says so until its copy is kept,
    // and pressing again meanwhile starts nothing new.
    let reference = chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 3,
        device: uuid::Uuid::new_v4(),
        name: "sketch.png".into(),
        sha256: "1".repeat(64),
        extension: "png".into(),
    };
    let digest = reference.sha256.clone();
    drop(app.open_stored_image_in_system(reference.clone(), true));
    let progress = app.status.clone().expect("a progress notice");
    assert_eq!(
        progress.key,
        Some(crate::app::NoticeKey::StoredImageOpen(digest.clone()))
    );
    assert!(progress.message.starts_with("Opening Image 3 from "));
    app.status = None;
    drop(app.open_stored_image_in_system(reference.clone(), true));
    assert_eq!(
        app.external_opens.stored_image_opens.len(),
        1,
        "one open at a time"
    );
    assert_eq!(app.status, Some(progress), "the dismissed notice returns");
    drop(app.stored_image_kept(
        "Image 3".into(),
        reference.clone(),
        Err(StoredCopyFailure::Altered),
    ));
    assert!(app.external_opens.stored_image_opens.is_empty());
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some(
            "Couldn't open Image 3 in another app. It doesn't match the image the chat stored. Attach the image again."
        )
    );
    assert_eq!(
        app.status
            .as_ref()
            .and_then(|notice| notice.details.as_deref()),
        None
    );
    // The device's own words name the image again, and go beneath.
    let device_words = "Image 3 is unavailable. Attach the image again.";
    drop(app.stored_image_kept(
        "Image 3".into(),
        reference,
        Err(StoredCopyFailure::Unreadable(Unreadable {
            label: "Image 3".into(),
            cause: Cause::Device(Some("studio".into())),
            detail: device_words.into(),
        })),
    ));
    let notice = app.status.as_ref().unwrap();
    assert_eq!(
        notice.message,
        "Couldn't open Image 3 in another app. studio didn't send it."
    );
    assert_eq!(notice.details.as_deref(), Some(device_words));
    assert!(opened.lock().unwrap().len() == 1, "nothing else opens");
}

/// A pane's viewer reads its pictures from this computer and hands their
/// paths to other apps. Once the pane is on another device, the viewer
/// is put away and nothing opens it again or acts through it.
#[test]
fn a_pane_elsewhere_keeps_no_viewer_over_this_computers_files() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/fixture"))));
    let card = app.workspace.focused().unwrap();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("draft chat")
    };
    let target = runtime.target;
    let shown = Arc::new(image_item("/fixture/first.png".into()));
    let mut snapshot = (*runtime.snapshot).clone();
    snapshot.items = vec![shown.clone()];
    let snapshot = Arc::new(snapshot);
    runtime.prepare_transcript_cache(&snapshot);
    runtime.snapshot = snapshot;
    runtime.visible.store(true, Ordering::Relaxed);
    let row = runtime.row_target(&shown);
    request(runtime, &shown.id);
    drop(app.handle_chat_action(Action::OpenImage(target, row.clone())));
    assert!(app.image_viewer(ViewerHost::Pane(target)).is_some());

    crate::app::device_keys::place_card_on(&mut app, card, crate::app::device_keys::away());
    drop(app.reconcile_chat_file_devices());
    assert!(app.image_viewer(ViewerHost::Pane(target)).is_none());

    let picture = iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]).id();
    let viewer =
        |command| Action::Image(ImageRef::Viewer(ViewerHost::Pane(target), picture), command);
    let refused = crate::app::device_refusals::elsewhere_notice(crate::app::device_keys::away());
    for action in [
        Action::OpenImage(target, row),
        Action::ImageExternal(ViewerHost::Pane(target)),
        viewer(ImageCommand::OpenExternally),
        viewer(ImageCommand::Copy),
    ] {
        let name = action.name();
        app.status = None;
        drop(app.handle_chat_action(action));
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some(refused.as_str()),
            "{name}"
        );
        assert!(
            app.image_viewer(ViewerHost::Pane(target)).is_none(),
            "{name}"
        );
    }
}

/// `@` suggestions answer for the pane's device: a pane that leaves the
/// primary stops listing this computer's checkout at once, and one that
/// comes back lists it again rather than keeping the other device's
/// refusal until it would have retried.
#[test]
fn file_suggestions_follow_the_pane_between_devices() {
    use crate::app::device_keys::{away, place_card_on};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/fixture"))));
    let card = app.workspace.focused().unwrap();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("draft chat")
    };
    let target = runtime.target;
    runtime.visible.store(true, Ordering::Relaxed);
    let failure = |app: &Cagents| app.chat_runtime(target).unwrap().file_suggestion_failure();

    crate::app::chat_ui::tests::write(&mut app, card, "@");
    assert_eq!(failure(&app), None, "the primary's checkout is listed");

    place_card_on(&mut app, card, away());
    let refreshed = app.reconcile_chat_file_devices().expect("the pane moved");
    assert_eq!(refreshed.units(), 0, "nothing is listed here for it");
    let elsewhere = failure(&app).expect("the popup says why it lists nothing");

    place_card_on(&mut app, card, crate::device::DeviceKey::Primary);
    let refreshed = app.reconcile_chat_file_devices().expect("the pane moved");
    assert!(refreshed.units() > 0, "the checkout is listed again");
    assert_eq!(failure(&app), None, "the refusal went with the device");
    // The listing's answer: `/fixture` is no Git checkout.
    let listed = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use iced::futures::StreamExt;
            let mut output = iced::runtime::task::into_stream(refreshed).unwrap();
            while let Some(event) = output.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::ChatUi(Action::Files(..)),
                )) = event
                {
                    return message;
                }
            }
            panic!("the listing answers");
        });

    place_card_on(&mut app, card, away());
    drop(app.reconcile_chat_file_devices());
    assert_eq!(
        failure(&app).as_deref(),
        Some(&*elsewhere),
        "the listing begun is dropped"
    );
    // Its answer, arriving after the pane left, is for a listing no
    // longer asked: the refusal stays.
    drop(app.update(listed));
    assert_eq!(failure(&app), Some(elsewhere), "a late listing is dropped");
}

#[test]
fn renaming_a_pane_s_device_says_its_new_name() {
    use crate::app::device_keys::place_card_on;
    // A device of this test's own, so renaming it leaves others' alone.
    let id = "0b8e4c55-3d1a-4f6e-9c27-6a1f2e9d4b70".parse().unwrap();
    crate::device::test_support::remember_saved_name(id, "loft");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/fixture"))));
    let card = app.workspace.focused().unwrap();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("draft chat")
    };
    let target = runtime.target;
    runtime.visible.store(true, Ordering::Relaxed);
    crate::app::chat_ui::tests::write(&mut app, card, "@");
    place_card_on(&mut app, card, crate::device::DeviceKey::Device(id));
    drop(app.reconcile_chat_file_devices().expect("the pane moved"));
    let said = |app: &Cagents| {
        let runtime = app.chat_runtime(target).unwrap();
        (
            runtime.files_elsewhere.clone(),
            runtime.file_suggestion_failure().map(String::from),
        )
    };
    assert_eq!(
        said(&app),
        (
            Some("loft".to_owned()),
            Some(
                "File suggestions aren't available yet in this window for a chat on loft"
                    .to_owned()
            )
        )
    );
    assert!(
        app.reconcile_chat_file_devices().is_none(),
        "nothing changed since"
    );

    crate::device::test_support::remember_saved_name(id, "attic");
    drop(
        app.reconcile_chat_file_devices()
            .expect("the device was renamed"),
    );
    assert_eq!(
        said(&app),
        (
            Some("attic".to_owned()),
            Some(
                "File suggestions aren't available yet in this window for a chat on attic"
                    .to_owned()
            )
        )
    );
}

#[test]
fn opening_a_picture_with_a_shared_id_keeps_the_clicked_occurrence() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/fixture"))));
    let card = app.workspace.focused().unwrap();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("draft chat")
    };
    let target = runtime.target;
    let first = Arc::new(image_item("/fixture/first.png".into()));
    let second = Arc::new(image_item("/fixture/second.png".into()));
    let mut snapshot = (*runtime.snapshot).clone();
    snapshot.items = vec![first.clone()];
    let snapshot = Arc::new(snapshot);
    runtime.prepare_transcript_cache(&snapshot);
    runtime.snapshot = snapshot;
    runtime.visible.store(true, Ordering::Relaxed);
    let row = runtime.row_target(&first);
    request(runtime, &first.id);
    drop(app.image_viewer_action(&Action::OpenImage(target, row.clone())));
    let path = |app: &Cagents| {
        let gallery = app.image_viewer(ViewerHost::Pane(target)).unwrap();
        gallery.entries[gallery.selected].path.clone()
    };
    assert_eq!(path(&app), "/fixture/first.png");

    // A later publication gives the second picture the old cache key.
    let runtime = app.chat_runtime_mut(target).unwrap();
    let mut snapshot = (*runtime.snapshot).clone();
    snapshot.items.push(second.clone());
    let snapshot = Arc::new(snapshot);
    runtime.prepare_transcript_cache(&snapshot);
    runtime.snapshot = snapshot;
    let second_key = runtime.cache_key(&second).to_owned();
    let replacement = bytes_handle(png()).unwrap();
    let cached = runtime.cache.edit().get_mut(&second_key).unwrap();
    cached.image = Some(replacement);
    cached.image_whole = true;
    sync(runtime);
    assert!(runtime.preview_requested(&first));
    assert!(!runtime.preview_requested(&second));
    let gallery = runtime.image_viewer.as_ref().unwrap();
    assert!(gallery.entries[gallery.selected].preview.is_none());
    assert_eq!(path(&app), "/fixture/first.png");
    drop(app.image_viewer_action(&Action::OpenImage(target, row.clone())));
    assert_eq!(path(&app), "/fixture/first.png");
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).items.remove(0);
    assert!(
        app.image_viewer_action(&Action::OpenImage(target, row))
            .is_none()
    );
    assert_eq!(path(&app), "/fixture/first.png");
}

#[test]
fn inline_image_gallery_never_offers_a_filesystem_external_link() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/tmp/gallery"))));
    let card = app.workspace.focused().unwrap();
    let CardRuntime::Chat(runtime) = app.cards.get_mut(&card).unwrap() else {
        panic!("draft chat")
    };
    let path = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png())
    );
    let item = Arc::new(image_item(path.clone()));
    let mut snapshot = (*runtime.snapshot).clone();
    snapshot.items = vec![item.clone()];
    runtime.snapshot = Arc::new(snapshot);
    let mut cached = CachedItem::new(&item.content, crate::settings::SyntaxTheme::Auto);
    cached.image = bytes_handle(png());
    runtime.cache.edit().insert(item.id.clone(), cached);
    let gallery = Gallery::new(runtime, &item.id).unwrap();
    assert_eq!(gallery.entries[0].path, path);
    assert!(
        gallery.url().is_none(),
        "inline pixels are not a local filename"
    );
}

#[test]
fn gallery_navigation_wraps_and_resets_pan_and_zoom() {
    let entry = |id: &str| Entry {
        id: id.into(),
        row: None,
        stored: None,
        path: format!("/fixture/{id}.png"),
        label: id.into(),
        preview: None,
        full: Some(iced::widget::image::Handle::from_rgba(
            1,
            1,
            vec![0, 0, 0, 255],
        )),
        full_tiled: None,
        error: None,
        unreadable: None,
        source: None,
        reload: None,
    };
    let mut gallery = Gallery {
        entries: vec![entry("a"), entry("b")],
        selected: 0,
        remote: false,
        reset: 0,
        geometry: Default::default(),
        transcript: None,
        from_transcript: false,
        origin: None,
        serial: 1,
        reading: None,
        waited: false,
        figures: None,
        suspended: false,
        keyboard: None,
        opener: None,
    };
    gallery.entries[1].id = gallery.entries[0].id.clone();
    drop(gallery.next(ViewerHost::Dialog, false));
    assert_eq!(gallery.selected, 1);
    assert_eq!(gallery.reset, 1);
    gallery.loaded(1, "a", Loaded::Failed("old decode".into()));
    assert!(gallery.entries[1].error.is_none());
    drop(gallery.next(ViewerHost::Dialog, true));
    assert_eq!(gallery.selected, 0);
    assert_eq!(gallery.url().unwrap().as_str(), "file:///fixture/a.png");
    // A lone picture has nowhere to go: its zoom and pixels stay.
    gallery.entries.truncate(1);
    drop(gallery.next(ViewerHost::Dialog, true));
    assert_eq!((gallery.selected, gallery.reset), (0, 2));
    assert!(gallery.entries[0].full.is_some());
    gallery.remote = true;
    assert!(
        gallery.url().is_none(),
        "a remote path must never open a local file URL"
    );
    assert_eq!(
        gallery.external(),
        Some(External::Device("/fixture/a.png".into())),
        "a remote path is the device's file, copied here to open"
    );
    let reference = chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 1,
        device: uuid::Uuid::new_v4(),
        name: "a.png".into(),
        sha256: "0".repeat(64),
        extension: "png".into(),
    };
    gallery.entries[0].stored = Some(reference.clone());
    assert_eq!(
        gallery.external(),
        Some(External::Stored {
            reference,
            remote: true
        }),
        "a stored image opens from its receipt, read on its device, never its hint"
    );
}
#[test]
fn a_suspended_attachment_returns_pixels_and_rejects_an_older_read() {
    let bytes = png();
    let budget = Budget::new(bytes.len(), 4);
    let Loaded::Ready(pixels) = bounded_handle(bytes.clone(), &budget) else {
        panic!("the fixture fits the pixel budget");
    };
    let attachment = chat::Attachment::file("/fixture/picture.png");
    let mut gallery = Gallery::attachment(None, attachment.clone(), pixels);
    assert_eq!(budget.available_pixels(), 0);
    gallery.suspend();
    assert_eq!(budget.available_pixels(), 4);
    assert!(
        matches!(&gallery.entries[0].reload, Some(ViewerSource::Attachment(source)) if source == &attachment)
    );
    assert_eq!(gallery.position(), (1, 1));

    let (resume, _) = gallery.awaiting();
    assert!(
        !gallery.resume(resume, false),
        "the pane hid before the reply"
    );
    let (next_resume, _) = gallery.awaiting();
    assert_ne!(resume, next_resume);
    assert!(!gallery.resume(resume, true));
    assert!(gallery.resume(next_resume, true));
    drop(gallery.read(ViewerHost::Dialog));
    let (previous_read, id) = gallery.awaiting();

    gallery.suspend();
    let (resume, _) = gallery.awaiting();
    assert!(gallery.resume(resume, true));
    drop(gallery.read(ViewerHost::Dialog));
    assert_ne!(gallery.awaiting().0, previous_read);
    gallery.loaded(previous_read, &id, bounded_handle(bytes.clone(), &budget));
    assert!(gallery.selected_image(ViewerHost::Dialog).is_none());
    assert_eq!(budget.available_pixels(), 4);
    let (serial, id) = gallery.awaiting();
    gallery.loaded(serial, &id, bounded_handle(bytes, &budget));
    assert!(gallery.selected_image(ViewerHost::Dialog).is_some());
}

/// A read short of memory is tried again when there is some, and gives up
/// when there is none in time.
#[test]
fn a_whole_picture_waits_only_so_long_for_memory() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let full = || Viewed::Loaded(Loaded::Deferred(Pressure::on_pixels(4)));
    let given_up = executor.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(10),
            read_within(Duration::from_millis(10), full),
        )
        .await
    });
    assert!(matches!(given_up, Ok(Viewed::Loaded(Loaded::Deferred(_)))));
    // The memory is free by the time the read is told it is short of it.
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let read = {
        let reads = reads.clone();
        move || -> Viewed {
            match reads.fetch_add(1, Ordering::Relaxed) {
                0 => Loaded::Deferred(Pressure::for_test(
                    Arc::new(tokio::sync::Semaphore::new(4)),
                    4,
                ))
                .into(),
                _ => Loaded::Unavailable.into(),
            }
        }
    };
    let found = executor.block_on(read_within(Duration::ZERO, read));
    assert!(matches!(found, Viewed::Loaded(Loaded::Unavailable)));
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

#[test]
fn a_figure_viewer_reloads_its_file_after_suspension() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("figure.png");
    let bytes = png();
    std::fs::write(&path, &bytes).unwrap();
    let budget = Budget::new(bytes.len(), 4);
    let Loaded::Ready(handle) = bounded_handle(bytes, &budget) else {
        panic!("the fixture fits the pixel budget");
    };
    let origin = Origin {
        root: directory.path().to_owned(),
        child: false,
        device: None,
    };
    let mut gallery = Gallery::answer(
        None,
        Default::default(),
        &origin,
        vec![Entry::figure(path, origin.clone())],
        0,
        handle,
    );
    assert_eq!(budget.available_pixels(), 0);
    gallery.suspend();
    assert_eq!(budget.available_pixels(), 4);
    let (resume, _) = gallery.awaiting();
    assert!(gallery.resume(resume, true));
    drop(gallery.read(ViewerHost::Dialog));
    let (serial, id) = gallery.awaiting();
    let result = gallery.source().unwrap().read();
    gallery.loaded(serial, &id, result);
    assert_eq!(
        pixel_size(gallery.entries[0].shown().unwrap()),
        Some((1, 1))
    );
}

#[test]
fn an_answers_pictures_are_stepped_through_holding_only_the_one_shown() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["before.png", "after.png"].map(|name| directory.path().join(name));
    let bytes = png();
    for path in &paths {
        std::fs::write(path, &bytes).unwrap();
    }
    let budget = Budget::new(bytes.len(), 4);
    let Loaded::Ready(handle) = bounded_handle(bytes, &budget) else {
        panic!("the fixture fits the pixel budget");
    };
    let origin = Origin {
        root: directory.path().to_owned(),
        child: false,
        device: None,
    };
    let entries = paths
        .iter()
        .map(|path| Entry::figure(path.clone(), origin.clone()))
        .collect();
    let mut gallery = Gallery::answer(None, Default::default(), &origin, entries, 0, handle);
    let read = |gallery: &mut Gallery| {
        let (serial, id) = gallery.awaiting();
        let result = gallery.source().unwrap().read();
        gallery.loaded(serial, &id, result);
    };
    assert_eq!(gallery.position(), (1, 2));
    assert!(gallery.entries[1].shown().is_none());

    drop(gallery.next(ViewerHost::Dialog, true));
    assert_eq!(
        budget.available_pixels(),
        4,
        "the picture stepped off gives its pixels back"
    );
    read(&mut gallery);
    assert_eq!(gallery.position(), (2, 2));
    assert!(gallery.entries[1].full.is_some());
    assert!(gallery.entries[1].label.ends_with("after.png"));

    // Hiding and showing the chat reads the picture shown, and only it.
    gallery.suspend();
    assert!(gallery.entries.iter().all(|entry| entry.shown().is_none()));
    let (resume, _) = gallery.awaiting();
    assert!(gallery.resume(resume, true));
    drop(gallery.read(ViewerHost::Dialog));
    read(&mut gallery);
    assert_eq!(gallery.position(), (2, 2));
    assert!(gallery.entries[1].full.is_some());
    assert!(gallery.entries[0].shown().is_none());

    // A file gone since says so, and the arrows still work.
    std::fs::remove_file(&paths[0]).unwrap();
    drop(gallery.next(ViewerHost::Dialog, true));
    read(&mut gallery);
    assert_eq!(gallery.position(), (1, 2));
    assert!(gallery.entries[0].error.is_some());
    drop(gallery.next(ViewerHost::Dialog, false));
    read(&mut gallery);
    assert!(gallery.entries[1].full.is_some());
}

#[test]
fn a_stored_copy_that_could_not_be_read_is_not_offered_until_a_read_finds_it() {
    let pixels = || iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
    let reference = chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 2,
        device: uuid::Uuid::new_v4(),
        name: "sketch.png".into(),
        sha256: "0".repeat(64),
        extension: "png".into(),
    };
    let entry = |id: &str| Entry {
        id: id.into(),
        row: None,
        stored: Some(reference.clone()),
        path: format!("/fixture/{id}.png"),
        label: id.into(),
        preview: Some(pixels()),
        full: None,
        full_tiled: None,
        error: None,
        unreadable: None,
        source: Some(Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Image {
                path: format!("/fixture/{id}.png"),
                description: String::new(),
                reference: Some(reference.clone()),
                steered: false,
            },
            started_at: None,
            at: None,
        })),
        reload: None,
    };
    let mut gallery = Gallery {
        entries: vec![entry("a"), entry("b")],
        selected: 0,
        remote: false,
        reset: 0,
        geometry: Default::default(),
        transcript: None,
        from_transcript: false,
        origin: Some(Origin {
            root: "/fixture".into(),
            child: false,
            device: None,
        }),
        serial: 0,
        reading: None,
        waited: false,
        figures: None,
        suspended: false,
        keyboard: None,
        opener: None,
    };
    let stored = Some(External::Stored {
        reference: reference.clone(),
        remote: false,
    });
    assert_eq!(gallery.external(), stored);
    drop(gallery.read(ViewerHost::Dialog));
    let (serial, first) = gallery.awaiting();
    gallery.loaded(
        serial,
        &first,
        Viewed::Unreadable(Unreadable {
            label: "Image 2".into(),
            cause: Cause::Store(chat::attachment_assets::ReadErrorKind::Missing, None),
            detail: "Image 2 is unavailable. Attach the image again.".into(),
        }),
    );
    assert_eq!(gallery.external(), None);
    // Browsing away and back reads it again, and offers it to no other
    // app until that read finds it.
    drop(gallery.next(ViewerHost::Dialog, true));
    drop(gallery.next(ViewerHost::Dialog, false));
    assert_eq!(gallery.entries[0].error, None);
    assert_eq!(gallery.external(), None);
    // Bytes that were read, even ones too large to preview, may open
    // in another app.
    let (current, shown) = gallery.awaiting();
    gallery.loaded(
        current,
        &shown,
        Loaded::Failed("Cannot preview Image 2: larger than the 16 MiB preview limit.".into()),
    );
    assert_eq!(gallery.external(), stored);
}

#[test]
fn a_device_window_gives_its_stores_reasons_as_this_computer_does() {
    use chat::attachment_assets::ReadErrorKind;
    chat::attachment_assets::with_test_image(|image| {
        let reference = image.reference.unwrap();
        // A device whose store refuses says which refusal, so the
        // window words it as it would this computer's.
        let refused = |kind: ReadErrorKind| {
            // As the device's store words it.
            let error: chat::attachment_assets::ReadError = serde_json::from_value(
                serde_json::json!({ "kind": kind, "message": "The store said so." }),
            )
            .unwrap();
            managed_bytes(&reference, true, |_| Err(DeviceFailure::Store(error))).unwrap_err()
        };
        let missing = refused(ReadErrorKind::Missing);
        assert_eq!(
            missing.reason(),
            "Its stored copy is missing or has changed"
        );
        assert_eq!(missing.recovery(), Some("Attach the image again"));
        assert_eq!(missing.detail(), None);
        let label = reference.label();
        assert_eq!(
            missing.preview(),
            format!(
                "Can't show {label}. Its stored copy is missing or has changed. Attach the image again."
            )
        );
        assert_eq!(
            missing.full_size(),
            "Full-size copy unavailable. Its stored copy is missing or has changed. Attach the image again."
        );
        let large = refused(ReadErrorKind::TooLarge {
            limit: 32 * 1024 * 1024,
        });
        assert_eq!(
            large.reason(),
            "It's larger than the 32 MiB an image may be"
        );
        // No device is selected here, so the window names none.
        let storage = refused(ReadErrorKind::Storage);
        assert_eq!(
            storage.reason(),
            "The device's image storage couldn't be read"
        );
        assert_eq!(storage.detail(), Some("The store said so."));
        let foreign = refused(ReadErrorKind::Foreign);
        assert_eq!(
            foreign.reason(),
            "It's stored on another computer, not the device"
        );
        assert_eq!(foreign.recovery(), Some("Attach the image again"));

        // An older device, or one that wasn't reached, says why only in
        // words, which the window passes on.
        let unreached = managed_bytes(&reference, true, |_| {
            Err(DeviceFailure::Failed("connection reset".into()))
        })
        .unwrap_err();
        assert_eq!(
            unreached.preview(),
            format!("Can't show {label}. The device didn't send it: connection reset.")
        );
        let unexpected =
            managed_bytes(&reference, true, |_| Err(DeviceFailure::Unexpected)).unwrap_err();
        assert_eq!(
            unexpected.full_size(),
            "Full-size copy unavailable. The device sent a reply this version can't use. Update cagents on the device from its banner or with `cagents device update`."
        );
    });
}

#[test]
fn the_viewer_says_a_previewed_pictures_full_size_copy_is_unavailable() {
    let pixels = || iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
    let entry = |preview| Entry {
        id: "a".into(),
        row: None,
        stored: None,
        path: "/fixture/a.png".into(),
        label: "Image 1".into(),
        preview,
        full: None,
        full_tiled: None,
        error: None,
        unreadable: None,
        source: Some(Arc::new(chat::Item {
            id: "a".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Image {
                path: "/fixture/a.png".into(),
                description: String::new(),
                reference: None,
                steered: false,
            },
            started_at: None,
            at: None,
        })),
        reload: None,
    };
    let mut gallery = Gallery {
        entries: vec![entry(Some(pixels()))],
        selected: 0,
        remote: false,
        reset: 0,
        geometry: Default::default(),
        transcript: None,
        from_transcript: false,
        origin: Some(Origin {
            root: "/fixture".into(),
            child: false,
            device: None,
        }),
        serial: 0,
        reading: None,
        waited: false,
        figures: None,
        suspended: false,
        keyboard: None,
        opener: None,
    };
    drop(gallery.read(ViewerHost::Dialog));
    let (serial, id) = gallery.awaiting();
    gallery.loaded(
        serial,
        &id,
        Viewed::Unreadable(Unreadable::missing("Image 1")),
    );
    // The transcript's preview stays drawn beside why there's no more.
    assert_eq!(
        gallery.entries[0].error.as_deref(),
        Some(
            "Full-size copy unavailable. Its stored copy is missing or has changed. Attach the image again."
        )
    );
    assert!(gallery.entries[0].shown().is_some());

    gallery.entries = vec![entry(None)];
    drop(gallery.read(ViewerHost::Dialog));
    let (serial, id) = gallery.awaiting();
    gallery.loaded(
        serial,
        &id,
        Viewed::Unreadable(Unreadable::missing("Image 1")),
    );
    assert_eq!(
        gallery.entries[0].error.as_deref(),
        Some(
            "Can't show Image 1. Its stored copy is missing or has changed. Attach the image again."
        )
    );
}

#[test]
fn the_viewer_keeps_only_the_shown_pictures_whole_read() {
    let pixels = || iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
    let entry = |id: &str| Entry {
        id: id.into(),
        row: None,
        stored: None,
        path: format!("/fixture/{id}.png"),
        label: id.into(),
        preview: Some(pixels()),
        full: None,
        full_tiled: None,
        error: None,
        unreadable: None,
        source: Some(Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Image {
                path: format!("/fixture/{id}.png"),
                description: String::new(),
                reference: None,
                steered: false,
            },
            started_at: None,
            at: None,
        })),
        reload: None,
    };
    let mut gallery = Gallery {
        entries: vec![entry("a"), entry("b")],
        selected: 0,
        remote: false,
        reset: 0,
        geometry: Default::default(),
        transcript: None,
        from_transcript: false,
        origin: Some(Origin {
            root: "/fixture".into(),
            child: false,
            device: None,
        }),
        serial: 0,
        reading: None,
        waited: false,
        figures: None,
        suspended: false,
        keyboard: None,
        opener: None,
    };
    // A read the viewer has moved on from, or one for an earlier viewer,
    // is not kept.
    drop(gallery.read(ViewerHost::Dialog));
    let (serial, first) = gallery.awaiting();
    gallery.loaded(serial, "b", Loaded::Ready(pixels()));
    gallery.loaded(serial + 1, &first, Loaded::Ready(pixels()));
    assert!(gallery.entries.iter().all(|entry| entry.full.is_none()));
    gallery.loaded(serial, &first, Loaded::Failed("gone".into()));
    assert_eq!(gallery.entries[0].error.as_deref(), Some("gone"));
    // Browsing away and back tries a failed picture again.
    drop(gallery.next(ViewerHost::Dialog, true));
    drop(gallery.next(ViewerHost::Dialog, false));
    assert_eq!(gallery.entries[0].error, None);
    gallery.loaded(serial, &first, Loaded::Ready(pixels()));
    assert!(gallery.entries[0].full.is_none());
    let (current, shown) = gallery.awaiting();
    gallery.loaded(current, &shown, Loaded::Ready(pixels()));
    assert!(gallery.entries[0].full.is_some());
    // Only the shown picture is held whole.
    drop(gallery.next(ViewerHost::Dialog, true));
    assert!(gallery.entries[0].full.is_none());
}
