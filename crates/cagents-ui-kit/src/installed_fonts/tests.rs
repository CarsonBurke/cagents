use super::*;
use std::{fmt::Debug, os::unix::fs::symlink};

const MONO: &[u8] = include_bytes!("../../../../vendor/cosmic-text/fonts/FiraMono-Medium.ttf");
const BOLD: &[u8] = include_bytes!("../../../../vendor/libcosmic/res/open-sans/OpenSans-Bold.ttf");
const LIGHT: &[u8] =
    include_bytes!("../../../../vendor/libcosmic/res/open-sans/OpenSans-Light.ttf");

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_secs() as i64
}

/// Long after a test wrote its fonts.
fn later() -> i64 {
    now() + 3600
}

/// The fonts in `folder` as a launch that knows `kept` finds them, and the list
/// that it writes.
fn launch(folder: &Path, kept: List) -> (Vec<String>, Option<List>) {
    let mut database = fontdb::Database::new();
    let list = fill(&mut database, vec![folder.to_owned()], kept, later());
    let mut names: Vec<_> = database
        .faces()
        .map(|face| face.post_script_name.clone())
        .collect();
    names.sort();
    (names, list)
}

/// `list` as the next launch reads it.
fn read_again(list: &List) -> List {
    serde_json::from_slice(&serde_json::to_vec(list).unwrap()).unwrap()
}

#[test]
fn a_launch_opens_only_new_and_changed_fonts() {
    let folder = tempfile::tempdir().unwrap();
    let file = |name: &str| folder.path().join(name);
    fs::write(file("mono.ttf"), MONO).unwrap();
    fs::write(file("sans.ttf"), BOLD).unwrap();
    let (names, list) = launch(folder.path(), List::default());
    assert_eq!(names, ["FiraMono-Medium", "OpenSans-Bold"]);

    // What the list says shows whether a font was opened.
    let mut list = list.expect("the first list");
    for font in list.fonts.values_mut() {
        font.faces[0].post_script_name.insert_str(0, "kept ");
    }
    let (names, unchanged) = launch(folder.path(), read_again(&list));
    assert_eq!(names, ["kept FiraMono-Medium", "kept OpenSans-Bold"]);
    assert!(unchanged.is_none());

    fs::write(file("sans.ttf"), LIGHT).unwrap();
    let (names, changed) = launch(folder.path(), read_again(&list));
    assert_eq!(names, ["OpenSans-Light", "kept FiraMono-Medium"]);

    fs::write(file("new.otf"), BOLD).unwrap();
    fs::remove_file(file("mono.ttf")).unwrap();
    let (names, changed) = launch(
        folder.path(),
        changed.expect("a list with the changed font"),
    );
    assert_eq!(names, ["OpenSans-Bold", "OpenSans-Light"]);
    let (names, unchanged) = launch(folder.path(), changed.expect("a list of what is left"));
    assert_eq!(names, ["OpenSans-Bold", "OpenSans-Light"]);
    assert!(unchanged.is_none());

    fs::remove_file(file("new.otf")).unwrap();
    fs::remove_file(file("sans.ttf")).unwrap();
    let (names, changed) = launch(folder.path(), list);
    assert!(names.is_empty());
    assert!(changed.expect("an empty list").fonts.is_empty());
}

/// A second change could have the time of the one that was read.
#[test]
fn a_font_that_may_still_be_changing_is_opened_again() {
    let folder = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("mono.ttf"), MONO).unwrap();
    let mut database = fontdb::Database::new();
    let folders = vec![folder.path().to_owned()];
    let list = fill(&mut database, folders, List::default(), now());
    assert_eq!(database.len(), 1);
    assert!(list.is_none());
}

#[test]
fn a_font_that_can_be_reached_in_two_ways_is_one() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path().canonicalize().unwrap();
    let inner = folder.join("inner");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("mono.TTF"), MONO).unwrap();
    fs::write(inner.join("LICENSE.txt"), "Copyright").unwrap();
    symlink(inner.join("mono.TTF"), folder.join("linked.ttf")).unwrap();
    symlink(folder.join("gone.ttf"), folder.join("broken.ttf")).unwrap();
    symlink(&folder, inner.join("circle")).unwrap();
    symlink(&inner, folder.join("also-inner")).unwrap();
    for folders in [
        vec![folder.clone()],
        vec![folder.clone(), inner.clone()],
        vec![
            folder.join("also-inner"),
            folder.clone(),
            folder.join("no-such-folder"),
        ],
    ] {
        assert_eq!(font_files(folders), [inner.join("mono.TTF")]);
    }
}

/// `font` with an `hhea` table that declares no advances.
fn without_advances(font: &[u8]) -> Vec<u8> {
    let tables = usize::from(u16::from_be_bytes([font[4], font[5]]));
    let record = (0..tables)
        .map(|table| &font[12 + 16 * table..][..16])
        .find(|record| record.starts_with(b"hhea"))
        .unwrap();
    let table = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
    let mut font = font.to_vec();
    font[table + 34..table + 36].fill(0);
    font
}

#[test]
fn a_font_that_declares_no_advances_is_left_out() {
    let folder = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("mono.ttf"), without_advances(MONO)).unwrap();
    fs::write(folder.path().join("sans.ttf"), BOLD).unwrap();
    let (names, list) = launch(folder.path(), List::default());
    assert_eq!(names, ["OpenSans-Bold"]);
    let list = list.unwrap();
    assert_eq!(list.fonts.len(), 2, "it is known to have no usable face");
    let (names, unchanged) = launch(folder.path(), read_again(&list));
    assert_eq!(names, ["OpenSans-Bold"]);
    assert!(unchanged.is_none());
}

/// Folders, files and what they say are read here in the way of fontdb, which
/// says less about where it looks.
#[test]
fn the_installed_fonts_are_those_fontdb_finds() {
    fn file(face: &fontdb::FaceInfo) -> PathBuf {
        match &face.source {
            fontdb::Source::File(path) => path.canonicalize().unwrap(),
            source => panic!("{source:?} isn't a file"),
        }
    }
    fn said(face: &fontdb::FaceInfo) -> impl Debug + PartialEq + use<> {
        let families: Vec<_> = face.families.iter().map(|(name, _)| name.clone()).collect();
        (
            (
                file(face),
                face.index,
                families,
                face.post_script_name.clone(),
            ),
            (face.style, face.weight, face.stretch, face.monospaced),
        )
    }

    let mut found = fontdb::Database::new();
    found.load_system_fonts();
    let mut seen = HashSet::new();
    let found: Vec<_> = found
        .faces()
        .filter(|face| found.with_face_data(face.id, declares_advances) == Some(true))
        // It has a font twice that is in two of its folders.
        .filter(|face| seen.insert((file(face), face.index)))
        .map(said)
        .collect();

    let mut opened = fontdb::Database::new();
    let list = fill(&mut opened, folders(), List::default(), later()).unwrap_or_default();
    assert_eq!(opened.faces().map(said).collect::<Vec<_>>(), found);

    let mut kept = fontdb::Database::new();
    let unchanged = fill(&mut kept, folders(), read_again(&list), later());
    assert!(unchanged.is_none());
    assert_eq!(kept.faces().map(said).collect::<Vec<_>>(), found);
}

#[test]
fn only_a_whole_list_of_this_version_is_used() {
    let folder = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("mono.ttf"), MONO).unwrap();
    let (_, list) = launch(folder.path(), List::default());
    let mut list = list.unwrap();
    let path = folder.path().join("cache/fonts.json");
    assert!(List::read(&path).fonts.is_empty(), "there is none yet");

    list.write(&path).unwrap();
    assert_eq!(
        serde_json::to_value(List::read(&path)).unwrap(),
        serde_json::to_value(&list).unwrap()
    );

    list.version += 1;
    list.write(&path).unwrap();
    assert!(List::read(&path).fonts.is_empty(), "another version");

    list.version = VERSION;
    list.write(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    assert!(List::read(&path).fonts.is_empty(), "half of it");
}
