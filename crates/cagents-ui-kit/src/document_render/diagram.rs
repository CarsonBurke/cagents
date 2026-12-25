//! Lays out a Mermaid diagram in a child process.
//!
//! The layout can recurse as deeply as a label nests and offers no way to stop
//! it. In the window, an overflowing stack would end the application, and a
//! layout that never finished would hold its worker until the machine
//! restarted: the runtime waits for blocking work, so even closing the window
//! would leave the process behind. A child can be ended.

use std::{
    io::{Read, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::Duration,
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    EXIT_DOCUMENT_REFUSED, MAX_HELPER_CPU_SECONDS, MAX_STDERR_BYTES, helper_mode, lower_limit,
    refuse, reported_line,
};
use crate::editor::MAX_SVG_BYTES;

pub(super) const FLAG: &str = crate::instance::RENDER_DIAGRAM_MODE;

const MAX_SOURCE_BYTES: usize = 32 * 1024;
const MAX_ELEMENTS: usize = 256;
const DARK: &str = "dark";
const LIGHT: &str = "light";
const STOPPED: &str = "This diagram could not be rendered.";
const TIMED_OUT: &str = "This diagram takes too long to render.";

/// A diagram as an SVG document and the size it says it has.
#[derive(Debug, PartialEq)]
pub(crate) struct Drawing {
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) svg: Vec<u8>,
}

/// Bytes ahead of the SVG in the helper's reply: its width and height.
const SIZE_BYTES: usize = 8;

/// Answers a request made by [`render`]: the source is standard input.
pub(super) fn serve(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let dark = match arguments.next() {
        Some(tone) if tone == DARK => true,
        Some(tone) if tone == LIGHT => false,
        _ => return refuse("The diagram render request was not understood."),
    };
    // Darwin cannot bound a process's memory, but it does bound its time.
    #[cfg(target_os = "linux")]
    let memory = super::bound_address_space();
    #[cfg(not(target_os = "linux"))]
    let memory = Ok(());
    if let Err(error) = memory
        .and_then(|()| lower_limit(libc::RLIMIT_CORE, 0))
        .and_then(|()| lower_limit(libc::RLIMIT_CPU, MAX_HELPER_CPU_SECONDS))
    {
        return refuse(&format!(
            "This diagram could not be rendered safely: {error}."
        ));
    }
    let mut source = String::new();
    if std::io::stdin()
        .lock()
        .take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_string(&mut source)
        .is_err()
    {
        return refuse("The diagram could not be read.");
    }
    if let Some(cache) = font_cache() {
        discard_unfinished_fonts(&cache, UNFINISHED_AFTER);
    }
    let drawing = match draw(&source, dark) {
        Ok(drawing) => drawing,
        Err(message) => return refuse(&message),
    };
    let mut out = std::io::stdout().lock();
    let written = out
        .write_all(&drawing.width.to_le_bytes())
        .and_then(|()| out.write_all(&drawing.height.to_le_bytes()))
        .and_then(|()| out.write_all(&drawing.svg))
        .and_then(|()| out.flush());
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Where the diagram library keeps the fonts it found.
fn font_cache() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("mmdr").join("font-cache"))
}

/// Longer than a helper lives, so its font is not one still being written.
const UNFINISHED_AFTER: Duration = Duration::from_secs(60);

/// Removes cached fonts that lack their `.meta` file.
///
/// The library writes a font and then its `.meta`, and never again once the
/// font exists. A helper ended between the two would leave every later one to
/// search all installed fonts.
fn discard_unfinished_fonts(cache: &Path, after: Duration) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let unfinished = path
            .extension()
            .is_some_and(|extension| extension == "font")
            && !path.with_extension("meta").exists()
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|written| written.elapsed().is_ok_and(|age| age >= after));
        if unfinished {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn check_source(source: &str) -> Result<(), String> {
    if source.len() > MAX_SOURCE_BYTES || source.lines().count() > 512 {
        return Err("Diagram exceeds the native preview limit (32 KiB / 512 lines).".into());
    }
    Ok(())
}

/// Lays `source` out in this process, which only the helper and tests may do.
pub(crate) fn draw(source: &str, dark: bool) -> Result<Drawing, String> {
    check_source(source)?;
    let parsed =
        mermaid_rs_renderer::parse_mermaid_strict(source).map_err(|error| error.to_string())?;
    let g = &parsed.graph;
    let elements = g.nodes.len()
        + g.edges.len()
        + g.subgraphs.len()
        + g.sequence_frames.len()
        + g.sequence_notes.len()
        + g.sequence_activations.len()
        + g.pie_slices.len()
        + g.quadrant.points.len()
        + g.gantt_tasks.len()
        + g.gitgraph.commits.len()
        + g.c4.shapes.len()
        + g.c4.rels.len()
        + g.mindmap.nodes.len()
        + g.xychart
            .series
            .iter()
            .map(|s| s.values.len())
            .sum::<usize>()
        + g.timeline.events.len()
        + g.block.as_ref().map_or(0, |b| b.nodes.len());
    if elements > MAX_ELEMENTS {
        return Err("Diagram exceeds the native preview limit of 256 elements.".into());
    }
    let theme = if dark {
        mermaid_rs_renderer::Theme::dark()
    } else {
        mermaid_rs_renderer::Theme::modern()
    };
    let config = mermaid_rs_renderer::LayoutConfig::default();
    let layout = mermaid_rs_renderer::compute_layout(g, &theme, &config);
    let svg = mermaid_rs_renderer::render_svg(&layout, &theme, &config);
    let size = mermaid_rs_renderer::measure_svg_dimensions(&layout, &config, None);
    Ok(Drawing {
        width: size.width,
        height: size.height,
        svg: svg.into_bytes(),
    })
}

/// Lays `source` out in a child of `helper`, this application's executable.
///
/// Dropping the future ends the child.
pub(crate) async fn render(
    helper: &Path,
    source: &str,
    dark: bool,
    deadline: Duration,
) -> Result<Drawing, String> {
    check_source(source)?;
    let mut command = helper_mode(helper, FLAG);
    command.arg(if dark { DARK } else { LIGHT });
    let mut child = tokio::process::Command::from(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("This diagram could not be rendered: {error}."))?;
    let mut input = child.stdin.take().expect("helper stdin is piped");
    let output = child.stdout.take().expect("helper stdout is piped");
    let errors = child.stderr.take().expect("helper stderr is piped");
    let exchange = async move {
        // Each side owns its pipe and closes it when done, so a child with more
        // to say than is read gets an error rather than waiting to be heard.
        let send = async move {
            // A child that ended early closes its input. Its status says why.
            let _ = input.write_all(source.as_bytes()).await;
        };
        let reply = async move {
            let mut reply = Vec::new();
            let read = output
                .take((SIZE_BYTES + MAX_SVG_BYTES + 1) as u64)
                .read_to_end(&mut reply)
                .await;
            (read, reply)
        };
        let problem = async move {
            let mut problem = Vec::new();
            let _ = errors
                .take(MAX_STDERR_BYTES)
                .read_to_end(&mut problem)
                .await;
            problem
        };
        let ((), (read, reply), problem) = tokio::join!(send, reply, problem);
        let status = child.wait().await;
        (read.and(status), reply, problem)
    };
    let (status, reply, problem) = tokio::time::timeout(deadline, exchange)
        .await
        .map_err(|_| TIMED_OUT.to_owned())?;
    let status = status.map_err(|_| STOPPED.to_owned())?;
    if status.code() == Some(i32::from(EXIT_DOCUMENT_REFUSED)) {
        return Err(reported_line(&problem).unwrap_or_else(|| STOPPED.to_owned()));
    }
    if reply.len() > SIZE_BYTES + MAX_SVG_BYTES {
        return Err("Diagram exceeds the native preview limit of 2 MiB.".into());
    }
    // The processor limit is under the deadline, so a layout that spins meets
    // that first. Linux kills at the hard limit, which is the same as the soft.
    if matches!(status.signal(), Some(libc::SIGXCPU | libc::SIGKILL)) {
        return Err(TIMED_OUT.to_owned());
    }
    if !status.success() {
        return Err(STOPPED.to_owned());
    }
    let (Some((width, rest)), true) = (reply.split_first_chunk(), reply.len() > SIZE_BYTES) else {
        return Err(STOPPED.to_owned());
    };
    let (height, svg) = rest.split_first_chunk().ok_or_else(|| STOPPED.to_owned())?;
    Ok(Drawing {
        width: f32::from_le_bytes(*width),
        height: f32::from_le_bytes(*height),
        svg: svg.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_render::tests::helper;

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_layout_that_crashes_ends_its_helper_and_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        for (name, body) in [
            (
                "panics",
                "echo \"thread 'main' panicked at x.rs:1:1:\" >&2; exit 101",
            ),
            ("overflows", "cat >/dev/null; kill -ABRT $$"),
            ("ends-without-a-reply", "exit 0"),
        ] {
            let helper = helper(directory.path(), name, body);
            assert_eq!(
                render(&helper, "flowchart LR; A-->B", true, LONG).await,
                Err(STOPPED.to_owned()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_layout_that_never_ends_is_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let pid = directory.path().join("pid");
        let hangs = helper(
            directory.path(),
            "hangs",
            &format!("echo $$ > '{}'; exec sleep 600", pid.display()),
        );
        assert_eq!(
            render(&hangs, "flowchart LR; A-->B", true, Duration::from_secs(1)).await,
            Err(TIMED_OUT.to_owned())
        );
        // One that spins meets the processor limit first.
        for signal in ["XCPU", "KILL"] {
            let helper = helper(
                directory.path(),
                signal,
                &format!("ulimit -c 0; cat >/dev/null; kill -{signal} $$"),
            );
            assert_eq!(
                render(&helper, "flowchart LR; A-->B", true, LONG).await,
                Err(TIMED_OUT.to_owned()),
                "{signal}"
            );
        }
        // A slow machine may stop the child before it says who it is.
        if let Ok(pid) = std::fs::read_to_string(&pid)
            && let Ok(pid) = pid.trim().parse::<libc::pid_t>()
        {
            tokio::time::timeout(LONG, async {
                // SAFETY: signal 0 only asks whether the process exists.
                while unsafe { libc::kill(pid, 0) } == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the helper is ended and reaped");
        }
    }

    #[tokio::test]
    async fn a_refusal_and_a_drawing_reach_the_reader() {
        let directory = tempfile::tempdir().unwrap();
        let refuses = helper(
            directory.path(),
            "refuses",
            "cat >/dev/null; echo 'Unknown diagram.' >&2; exit 3",
        );
        assert_eq!(
            render(&refuses, "nonsense", false, LONG).await,
            Err("Unknown diagram.".to_owned())
        );
        // 1.0 and 2.0 as little-endian floats, then the document it was sent.
        let draws = helper(
            directory.path(),
            "draws",
            r"[ $2 = dark ] && printf '\000\000\200\077\000\000\000\100' && cat",
        );
        assert_eq!(
            render(&draws, "<svg/>", true, LONG).await,
            Ok(Drawing {
                width: 1.0,
                height: 2.0,
                svg: b"<svg/>".to_vec(),
            })
        );
    }

    #[tokio::test]
    async fn a_drawing_over_the_limit_is_refused_at_once() {
        let directory = tempfile::tempdir().unwrap();
        let helper = helper(
            directory.path(),
            "floods",
            "cat >/dev/null; exec head -c 4194304 /dev/zero",
        );
        let error = render(&helper, "flowchart LR; A-->B", true, LONG)
            .await
            .unwrap_err();
        assert!(error.contains("2 MiB"), "{error}");
    }

    #[test]
    fn a_font_whose_helper_was_ended_is_cached_again() {
        let cache = tempfile::tempdir().unwrap();
        for name in ["whole.font", "whole.meta", "unfinished.font"] {
            std::fs::write(cache.path().join(name), "x").unwrap();
        }
        let left = || {
            let mut names: Vec<_> = std::fs::read_dir(cache.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        discard_unfinished_fonts(cache.path(), LONG);
        assert_eq!(left().len(), 3, "one still being written stays");
        discard_unfinished_fonts(cache.path(), Duration::ZERO);
        assert_eq!(left(), ["whole.font", "whole.meta"]);
    }

    #[tokio::test]
    async fn an_oversized_source_starts_no_helper() {
        let missing = Path::new("/nonexistent/helper");
        let error = render(missing, &"x".repeat(MAX_SOURCE_BYTES + 1), true, LONG)
            .await
            .unwrap_err();
        assert!(error.contains("32 KiB"), "{error}");
    }
}
