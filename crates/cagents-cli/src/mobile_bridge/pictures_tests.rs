use super::*;

fn text(role: chat::Role, text: &str, at: Option<u64>) -> chat::Item {
    chat::Item {
        id: "answer".into(),
        role,
        started_at: None,
        at,
        content: chat::ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    }
}

fn gif(width: u8, height: u8) -> Vec<u8> {
    [b"GIF89a".as_slice(), &[width, 0, height, 0]].concat()
}

#[test]
fn an_answer_shows_the_files_its_images_name() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    std::fs::write(root.join("before.gif"), gif(40, 30)).unwrap();
    std::fs::write(root.join("after one.gif"), gif(41, 31)).unwrap();
    std::fs::write(root.join("notes.txt"), "not a picture").unwrap();
    let answer = text(
        chat::Role::Assistant,
        &format!(
            "| Before | After |\n| --- | --- |\n| ![a](before.gif) | ![b](<{}/after one.gif>) |\n\n\
             ![again](before.gif) ![web](https://example.com/a.png) ![none](gone.png) \
             ![text](file://{}/notes.txt)\n\n`![code](before.gif)`",
            root.display(),
            root.display(),
        ),
        None,
    );
    let pictures = Known::new(true).of(&answer, root);
    let said: Vec<_> = pictures
        .iter()
        .map(|picture| {
            (
                picture.address.rsplit('/').next().unwrap(),
                picture.width,
                picture.height,
                picture.unavailable.is_some(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            ("before.gif", 40, 30, false),
            ("after one.gif", 41, 31, false),
            ("gone.png", 0, 0, true),
            ("notes.txt", 0, 0, true),
        ]
    );
    assert_eq!(
        find(&answer, Some(&pictures[0].id), root, true),
        Some(Source::File(root.join("before.gif")))
    );
    // By its ID alone: an address or path the phone sends names nothing.
    assert_eq!(find(&answer, Some("before.gif"), root, true), None);
    assert_eq!(find(&answer, None, root, true), None);
}

#[test]
fn what_the_person_wrote_or_the_model_thought_names_no_file() {
    let written = "![a](/etc/passwd)";
    let root = Path::new("/project");
    let person = text(chat::Role::User, written, None);
    assert!(Known::new(true).of(&person, root).is_empty());
    assert_eq!(find(&person, Some(&id("/etc/passwd")), root, true), None);
    let mut thought = text(chat::Role::Assistant, written, None);
    if let chat::ItemContent::Text { thinking, .. } = &mut thought.content {
        *thinking = true;
    }
    assert!(Known::new(true).of(&thought, root).is_empty());
}

#[test]
fn a_picture_written_again_after_its_answer_says_so() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("shot.gif");
    std::fs::write(&path, gif(4, 3)).unwrap();
    let written = u64::try_from(
        FileStamp::of(&std::fs::metadata(&path).unwrap())
            .modified
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let mut known = Known::new(true);
    let shown = known.of(
        &text(chat::Role::Assistant, "![a](shot.gif)", Some(written + 1)),
        folder.path(),
    );
    assert!(!shown[0].changed);
    let since = known.of(
        &text(
            chat::Role::Assistant,
            "![a](shot.gif)",
            Some(written - 60_000),
        ),
        folder.path(),
    );
    assert!(since[0].changed);
    assert_eq!(shown[0].version, since[0].version);
    std::fs::write(&path, [gif(9, 8), vec![0]].concat()).unwrap();
    let again = known.of(
        &text(chat::Role::Assistant, "![a](shot.gif)", None),
        folder.path(),
    );
    assert_eq!((again[0].width, again[0].height), (9, 8));
    assert_ne!(again[0].version, shown[0].version);
}

#[test]
fn an_attached_file_that_is_no_picture_stays_a_row() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("server.log"), "started").unwrap();
    std::fs::write(folder.path().join("shot.gif"), gif(4, 3)).unwrap();
    let mut item = text(chat::Role::Assistant, "", None);
    let mut shown = |path: &str| {
        item.content = chat::ItemContent::Image {
            path: path.into(),
            description: String::new(),
            reference: None,
            steered: false,
        };
        Known::new(true).of(&item, folder.path())
    };
    assert!(shown("server.log").is_empty());
    assert_eq!(shown("shot.gif")[0].width, 4);
    assert!(shown("gone.png")[0].unavailable.is_some());
}

#[test]
fn sizes_are_read_from_each_format() {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend([0, 0, 4, 0, 0, 0, 3, 0]);
    assert_eq!(header(&png), Header::Size(1024, 768));

    let webp =
        |kind: &[u8], rest: &[u8]| [b"RIFF\0\0\0\0WEBP".as_slice(), kind, &[0; 4], rest].concat();
    assert_eq!(
        header(&webp(
            b"VP8 ",
            &[0, 0, 0, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]
        )),
        Header::Size(320, 240)
    );
    // One less than each edge, in fourteen bits.
    let edges: u32 = 319 | (239 << 14);
    assert_eq!(
        header(&webp(
            b"VP8L",
            &[[0x2f].as_slice(), &edges.to_le_bytes()].concat()
        )),
        Header::Size(320, 240)
    );
    assert_eq!(
        header(&webp(b"VP8X", &[0, 0, 0, 0, 0x3f, 1, 0, 0xef, 0, 0])),
        Header::Size(320, 240)
    );

    // Orientation 6: held upright, stored on its side.
    let exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0";
    let frame = [0xff_u8, 0xc0, 0, 11, 8, 0, 240, 1, 64, 1, 0, 0, 0];
    let plain = [b"\xff\xd8".as_slice(), &frame].concat();
    assert_eq!(header(&plain), Header::Size(320, 240));
    let length = u16::try_from(exif.len() + 2).unwrap().to_be_bytes();
    let turned = [
        b"\xff\xd8\xff\xe1".as_slice(),
        &length,
        exif.as_slice(),
        &frame,
    ]
    .concat();
    assert_eq!(header(&turned), Header::Size(240, 320));
    assert_eq!(header(&turned[..12]), Header::Unfinished);

    assert_eq!(header(b"<svg xmlns=\"\">"), Header::Other);
    assert_eq!(header(b""), Header::Other);
}

/// Only a phone that could have an agent read a file out is shown those an
/// agent names, or told whether they exist.
#[test]
fn a_phone_that_may_only_read_is_shown_no_files() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    std::fs::write(root.join("shot.gif"), gif(4, 3)).unwrap();
    let answer = text(chat::Role::Assistant, "![a](shot.gif) ![b](gone.gif)", None);
    let shown = Known::new(true).of(&answer, root);
    assert_eq!(shown.len(), 2);
    assert!(Known::new(false).of(&answer, root).is_empty());
    assert!(find(&answer, Some(&shown[0].id), root, true).is_some());
    assert_eq!(find(&answer, Some(&shown[0].id), root, false), None);
    let mut image = answer;
    image.content = chat::ItemContent::Image {
        path: "shot.gif".into(),
        description: String::new(),
        reference: None,
        steered: false,
    };
    assert!(Known::new(false).of(&image, root).is_empty());
    assert!(find(&image, None, root, true).is_some());
    assert_eq!(find(&image, None, root, false), None);
}

/// A pull request's pictures are named by their address at a commit, which
/// the conversation's own repository holds.
#[test]
fn a_picture_committed_to_the_repository_is_read_from_there() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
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
    std::fs::write(root.join("after.gif"), gif(40, 30)).unwrap();
    std::fs::write(root.join("words.gif"), "not a picture").unwrap();
    git(&["add", "."]);
    git(&["commit", "--quiet", "--message", "shots"]);
    let commit = git(&["rev-parse", "HEAD"]);
    std::fs::remove_file(root.join("after.gif")).unwrap();

    let at =
        |commit: &str, name: &str| format!("https://github.com/o/r/blob/{commit}/{name}?raw=true");
    let elsewhere = "0123456789abcdef0123456789abcdef01234567";
    let answer = text(
        chat::Role::Assistant,
        &format!(
            "| Before | After |\n| --- | --- |\n| ![Before]({}) | ![After]({}) |\n\n![Words]({})",
            at(elsewhere, "after.gif"),
            at(&commit, "after.gif"),
            at(&commit, "words.gif"),
        ),
        None,
    );
    let mut known = Known::new(true);
    let shown = known.of(&answer, root);
    // One the repository lacks stays a link.
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].address, at(&commit, "after.gif"));
    assert_eq!((shown[0].width, shown[0].height), (40, 30));
    assert!(shown[0].unavailable.is_none() && !shown[0].changed);
    assert!(shown[1].unavailable.is_some());
    assert_eq!(known.with(&answer, root, &[]), shown);

    let Some(Source::Committed(picture)) = find(&answer, Some(&shown[0].id), root, true) else {
        panic!("a committed picture");
    };
    assert_eq!(picture.read(root, 100), Ok(gif(40, 30)));
    // It is shown to the same phones as a file.
    assert!(Known::new(false).of(&answer, root).is_empty());
    assert_eq!(find(&answer, Some(&shown[0].id), root, false), None);
}
