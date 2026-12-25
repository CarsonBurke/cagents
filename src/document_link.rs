//! Resolve document links without treating local paths as external commands.
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, PartialEq)]
pub enum DocumentLink {
    External(Url),
    Local {
        path: PathBuf,
        fragment: Option<String>,
    },
}

/// Domain suffixes that end a host name far more often than a file name.
const HOST_SUFFIXES: [&str; 17] = [
    "com",
    "net",
    "org",
    "io",
    "co",
    "dev",
    "app",
    "ai",
    "edu",
    "gov",
    "test",
    "localhost",
    "internal",
    "local",
    "lan",
    "cloud",
    "svc",
];

/// File names that are conventionally written without an extension.
pub const EXTENSIONLESS_FILES: [&str; 12] = [
    "Makefile",
    "GNUmakefile",
    "makefile",
    "Dockerfile",
    "Containerfile",
    "Justfile",
    "justfile",
    "Rakefile",
    "Gemfile",
    "Procfile",
    "Vagrantfile",
    "Jenkinsfile",
];

/// Whether `path` starts with what reads as a host, as `api.example.com` and
/// `ghcr.io/org/app` do. No host starts with a dot, and dotfiles such as
/// `.env.local` end in one.
pub fn names_host(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or(path);
    !first.starts_with('.')
        && first.rsplit_once('.').is_some_and(|(_, suffix)| {
            HOST_SUFFIXES.contains(&suffix.to_ascii_lowercase().as_str())
        })
}

/// The stem and extension of a file `name`. `application/vnd.api+json` names a
/// media type, and `v1.2` a version.
pub fn file_extension(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once('.').filter(|(_, extension)| {
        extension.starts_with(|ch: char| ch.is_ascii_alphabetic())
            && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
    })
}

/// Whether `path` reads as a file's, rather than a host, a time or a version.
pub fn names_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    !names_host(path) && (EXTENSIONLESS_FILES.contains(&name) || file_extension(name).is_some())
}

/// What joins the ends of a range. Models write an en dash as often.
pub const RANGE_DASHES: [char; 2] = ['-', '–'];

/// The first number of a range such as `42-50`, or a number itself.
pub fn range_start(text: &str) -> Option<u32> {
    let (first, last) = text.split_once(RANGE_DASHES).unwrap_or((text, text));
    let (first, last) = (first.parse::<u32>().ok()?, last.parse::<u32>().ok()?);
    (1..=last).contains(&first).then_some(first)
}

/// The line and column that `fragment` names: `L42`, `L42:7` or `L42C7`, or
/// the start of a range such as `L42-L50`.
pub fn line_fragment(fragment: &str) -> Option<(u32, u32)> {
    let place = |text: &str| -> Option<(u32, u32)> {
        let (line, column) = text.split_once([':', 'C']).unwrap_or((text, "1"));
        Some((line.parse().ok()?, column.parse().ok()?))
    };
    let lines = fragment.strip_prefix('L')?;
    let Some((start, end)) = lines.split_once(RANGE_DASHES) else {
        return place(lines);
    };
    place(end.strip_prefix('L').unwrap_or(end))?;
    place(start)
}

/// [`file_position`] of words nobody made a link, where `src/app.rs#L42` names
/// a line too.
pub fn written_position(text: &str) -> (&str, Option<String>) {
    match text.split_once('#') {
        Some((path, fragment)) if line_fragment(fragment).is_some() => {
            (path, Some(fragment.to_owned()))
        }
        _ => file_position(text),
    }
}

/// Parse coding-agent coordinates on bare paths, preserving URI query and
/// fragment data. A range such as `src/app.rs:42-50` is at its first line.
pub fn file_position(target: &str) -> (&str, Option<String>) {
    if target.contains("://")
        || target.split_once(':').is_some_and(|(scheme, _)| {
            ["http", "https", "file", "mailto"]
                .iter()
                .any(|known| scheme.eq_ignore_ascii_case(known))
        })
        || target.contains('#')
        || target.contains('?')
    {
        return (target, None);
    }
    let Some((prefix, last)) = target.rsplit_once(':') else {
        return (target, None);
    };
    let Some(last) = range_start(last) else {
        return (target, None);
    };
    let path = prefix
        .rsplit_once(':')
        .filter(|(_, line)| line.parse::<u32>().is_ok())
        .map_or(prefix, |(path, _)| path);
    if !path.contains('/') && !path.contains('.') {
        return (target, None);
    }
    match prefix.rsplit_once(':') {
        Some((path, line)) if line.parse::<u32>().is_ok_and(|line| line > 0) => {
            (path, Some(format!("L{line}:{last}")))
        }
        _ => (prefix, Some(format!("L{last}"))),
    }
}

pub fn resolve(source: &Path, target: &str) -> Result<DocumentLink, String> {
    let base = Url::from_file_path(source).map_err(|()| "Document path must be absolute")?;
    let url = base.join(target).map_err(|error| error.to_string())?;
    match url.scheme() {
        "http" | "https" | "mailto" => Ok(DocumentLink::External(url)),
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|()| "The link is not a local file path")?;
            if path.as_os_str().as_encoded_bytes().contains(&0) {
                return Err("The link contains an invalid file path".into());
            }
            // Decode fragments using the URL path decoder, without giving '#' or
            // '?' within the heading a second interpretation as URL syntax.
            let fragment = url.fragment().map(|fragment| {
                let mut decoder = Url::parse("file:///").unwrap();
                decoder.set_path(&format!("/{fragment}"));
                decoder.to_file_path().unwrap().to_string_lossy()[1..].to_owned()
            });
            Ok(DocumentLink::Local { path, fragment })
        }
        scheme => Err(format!(
            "Document links cannot open the '{scheme}' URL scheme"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coding_agent_coordinates_preserve_url_ports_and_unsupported_schemes() {
        assert_eq!(
            file_position("src/app.rs:42:7"),
            ("src/app.rs", Some("L42:7".into()))
        );
        assert_eq!(
            file_position("/repo/Cargo.toml:3"),
            ("/repo/Cargo.toml", Some("L3".into()))
        );
        for target in [
            "https://localhost:3000",
            "javascript:42",
            "src/app.rs:zero",
            "src/app.rs:0",
        ] {
            assert_eq!(file_position(target), (target, None));
        }
    }

    #[test]
    fn a_range_of_lines_is_at_its_first_line() {
        for (target, path, fragment) in [
            ("src/app.rs:42-50", "src/app.rs", "L42"),
            ("src/app.rs:42–50", "src/app.rs", "L42"),
            ("main.rs:7-7", "main.rs", "L7"),
            ("/repo/src/app.rs:42:5-9", "/repo/src/app.rs", "L42:5"),
        ] {
            assert_eq!(
                file_position(target),
                (path, Some(fragment.into())),
                "{target}"
            );
        }
        for target in [
            "src/app.rs:50-42",
            "src/app.rs:0-4",
            "src/app.rs:42-",
            "src/app.rs:-42",
            "src/app.rs:42-end",
            "report.txt:2024-12-25",
            "3:42-50",
            "12:30-45",
            "localhost:3000-3010",
        ] {
            assert_eq!(file_position(target), (target, None), "{target}");
        }
        assert_eq!(
            written_position("src/app.rs#L42-L50"),
            ("src/app.rs", Some("L42-L50".into()))
        );
        assert_eq!(
            written_position("docs/guide.md#Links"),
            ("docs/guide.md#Links", None)
        );
    }

    #[test]
    fn a_line_fragment_names_where_its_range_starts() {
        for (fragment, place) in [
            ("L42", (42, 1)),
            ("L42:7", (42, 7)),
            ("L42C7", (42, 7)),
            ("L42-L50", (42, 1)),
            ("L42-50", (42, 1)),
            ("L42C5-L50C10", (42, 5)),
        ] {
            assert_eq!(line_fragment(fragment), Some(place), "{fragment}");
        }
        for heading in ["", "L", "42", "Links", "L2-cache", "L42-", "l42"] {
            assert_eq!(line_fragment(heading), None, "{heading}");
        }
    }

    #[test]
    fn files_are_told_from_hosts_times_and_versions() {
        for path in [
            "src/app.rs",
            "docker/Dockerfile",
            "Makefile",
            ".env",
            ".env.local",
            "/a/b.c",
        ] {
            assert!(names_file(path), "{path}");
        }
        for path in [
            "3",
            "node",
            "v1.2",
            "127.0.0.1",
            "localhost",
            "db.internal",
            "ghcr.io/org/app.v",
            "bitnami/redis",
        ] {
            assert!(!names_file(path), "{path}");
        }
    }
    #[test]
    fn coding_agent_coordinates_preserve_explicit_schemes_without_authority() {
        // These are URI schemes even without `://`. Numeric tail bytes belong
        // to the URI, including a literal colon in an absolute file path.
        for target in [
            "http:example.test:8443",
            "HTTPS:example.test:8443",
            "file:/repo/report.txt:12:3",
            "FILE:/repo/report.txt:12:3",
            "mailto:person@example.test:42",
            "MAILTO:person@example.test:42",
        ] {
            assert_eq!(file_position(target), (target, None), "{target}");
        }
        for target in ["file:/repo/report.txt:12:3", "FILE:/repo/report.txt:12:3"] {
            assert_eq!(
                resolve(Path::new("/repo/source.md"), target).unwrap(),
                DocumentLink::Local {
                    path: "/repo/report.txt:12:3".into(),
                    fragment: None,
                },
                "{target}"
            );
        }
        // Scheme-looking basename coordinates remain the supported bare-path
        // grammar; recognizing every URL-parsable prefix would swallow these.
        assert_eq!(
            file_position("main.rs:12:3"),
            ("main.rs", Some("L12:3".into()))
        );
    }

    #[test]
    fn coding_agent_coordinates_preserve_uri_query_and_fragment_boundaries() {
        for target in [
            "src/main.rs#L12:3",
            "/repo/src/main.rs#L12:3",
            "#L12:3",
            "src/main.rs?revision=7:3",
            "src/main.rs?revision=7:3#L12:3",
            "file:///repo/src/main.rs#L12:3",
            "https://localhost:3000/src/main.rs?revision=7:3#L12:3",
        ] {
            assert_eq!(file_position(target), (target, None), "{target}");
        }
        // Encoded delimiter bytes belong to the filename, so they do not
        // prevent a bare-path suffix from supplying coordinates.
        for (target, path) in [
            ("src/a%23b.rs:12:3", "src/a%23b.rs"),
            ("src/a%3Fb.rs:12:3", "src/a%3Fb.rs"),
        ] {
            assert_eq!(file_position(target), (path, Some("L12:3".into())));
        }
    }

    #[test]
    fn local_links_use_the_document_directory_and_decode_url_paths() {
        let source = Path::new("/repo/docs/top_runs.md");
        for (link, expected, fragment) in [
            (
                "../benchmark_results/run/",
                "/repo/benchmark_results/run/",
                None,
            ),
            (
                "temporal_sigreg.md#completed-causal-reader-comparison",
                "/repo/docs/temporal_sigreg.md",
                Some("completed-causal-reader-comparison"),
            ),
            ("../evidence%20one.json", "/repo/evidence one.json", None),
            ("#A%20heading", "/repo/docs/top_runs.md", Some("A heading")),
            ("file:///other/a%23b.md", "/other/a#b.md", None),
        ] {
            assert_eq!(
                resolve(source, link).unwrap(),
                DocumentLink::Local {
                    path: PathBuf::from(expected),
                    fragment: fragment.map(str::to_owned),
                }
            );
        }
        assert!(matches!(
            resolve(source, "https://example.com"),
            Ok(DocumentLink::External(_))
        ));
        assert!(resolve(source, "javascript:alert(1)").is_err());
        assert!(resolve(source, "file://remote/path").is_err());
    }
}
