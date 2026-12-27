//! Native document diagrams. Rendering never runs in the view or typing path.

use cosmic::{
    Element, iced,
    widget::{self, markdown},
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use crate::{
    design::space,
    document_render::{
        RENDER_TIMEOUT,
        diagram::{self, Drawing},
    },
};

const MAX_DIAGRAMS: usize = 24;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub struct CancellationGuard(pub tokio_util::sync::CancellationToken);
impl Drop for CancellationGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug, Clone)]
pub enum Diagram {
    Ready {
        handle: iced::widget::image::Handle,
        bytes: usize,
    },
    Error(String),
}

pub fn standalone(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("mmd") || s.eq_ignore_ascii_case("mermaid"))
}

pub fn sources(path: &Path, text: &str, items: &[markdown::Item]) -> Vec<String> {
    if standalone(path) {
        return vec![text.to_owned()];
    }
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    crate::code_fence::code_blocks(items, &mut |language, code| {
        if language.is_some_and(mermaid)
            && result.len() < MAX_DIAGRAMS
            && seen.insert(blake3::hash(code.as_bytes()))
        {
            result.push(code.to_owned());
        }
    });
    result
}

/// Whether a fence's info string asks for a diagram.
fn mermaid(language: &str) -> bool {
    language.eq_ignore_ascii_case("mermaid")
}

pub fn available_budget(diagrams: &HashMap<blake3::Hash, Diagram>) -> usize {
    MAX_CACHE_BYTES.saturating_sub(
        diagrams
            .values()
            .map(|d| match d {
                Diagram::Ready { bytes, .. } => *bytes,
                _ => 0,
            })
            .sum::<usize>(),
    )
}

pub async fn render(
    sources: Vec<String>,
    dark: bool,
    available: usize,
    cancel: tokio_util::sync::CancellationToken,
) -> Vec<(blake3::Hash, Diagram)> {
    let helper = crate::process::current_executable();
    let work = async {
        let _permit = WORKERS
            .acquire()
            .await
            .expect("diagram semaphore remains open");
        let mut bytes = 0;
        let mut rendered = Vec::with_capacity(sources.len());
        for source in sources {
            let key = blake3::hash(source.as_bytes());
            let drawing = match &helper {
                Ok(helper) => diagram::render(helper, &source, dark, RENDER_TIMEOUT).await,
                Err(error) => Err(format!("This diagram could not be rendered: {error}.")),
            };
            let left = available - bytes;
            // A panic in the decoder costs this diagram.
            let result = tokio::task::spawn_blocking(move || rasterize(drawing, left))
                .await
                .unwrap_or_else(|_| Diagram::Error("This diagram could not be drawn.".into()));
            if let Diagram::Ready { bytes: size, .. } = &result {
                bytes += size;
            }
            rendered.push((key, result));
        }
        rendered
    };
    // Nobody waits for a cancelled preview. Dropping the work ends its helper,
    // so a slow diagram gives its worker to the next document.
    tokio::select! {
        biased;
        () = cancel.cancelled() => Vec::new(),
        rendered = work => rendered,
    }
}

#[cfg(test)]
fn render_one(source: &str, dark: bool, available: usize) -> Diagram {
    rasterize(diagram::draw(source, dark), available)
}

fn rasterize(drawing: Result<Drawing, String>, available: usize) -> Diagram {
    let rasterize = || -> Result<Diagram, String> {
        let Drawing { width, height, svg } = drawing?;
        // Bound the surface before allocating a raster. The existing decoder
        // also refuses external resources, effects and recursive references.
        let required = (width as f64 * height as f64 * 4.0).ceil();
        if !required.is_finite() || required > available as f64 {
            return Err("Diagrams exceed this document's 32 MiB preview budget.".into());
        }
        let (width, height, rgba) = crate::editor::decode_svg_rgba(&svg)?;
        let bytes = rgba.len();
        if bytes > available {
            return Err("Diagrams exceed this document's preview budget.".into());
        }
        Ok(Diagram::Ready {
            handle: iced::widget::image::Handle::from_rgba(
                width,
                height,
                iced::advanced::graphics::core::Bytes::from_owner(rgba),
            ),
            bytes,
        })
    };
    rasterize().unwrap_or_else(Diagram::Error)
}

pub struct Viewer<'a> {
    pub diagrams: &'a HashMap<blake3::Hash, Diagram>,
    pub loading: bool,
    pub fences: &'a crate::code_fence::Fences,
    /// Find's matches in the rendered text, while Find is open.
    pub find: Option<&'a super::preview_find::PreviewFind>,
    pub find_target: &'a iced::widget::Id,
    pub fence_scroll: &'a iced::widget::Id,
}

impl<'a> Viewer<'a> {
    fn marks(&self, key: usize) -> Option<crate::text_selection::Marks<'a>> {
        self.find?.marks(key, self.find_target)
    }
}
impl<'a> markdown::Viewer<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer> for Viewer<'a> {
    fn on_link_click(uri: markdown::Uri) -> markdown::Uri {
        uri
    }
    fn heading(
        &self,
        settings: markdown::Settings,
        level: &'a markdown::HeadingLevel,
        text: &'a markdown::Text,
        index: usize,
    ) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::heading(
            settings,
            level,
            text,
            index,
            self.marks(super::preview_find::text_key(text)),
            Self::on_link_click,
        )
    }
    fn paragraph(
        &self,
        settings: markdown::Settings,
        text: &markdown::Text,
    ) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::paragraph(
            settings,
            text,
            self.marks(super::preview_find::text_key(text)),
            Self::on_link_click,
        )
    }
    fn image(
        &self,
        settings: markdown::Settings,
        _url: &'a markdown::Uri,
        _title: &'a str,
        alt: &markdown::Text,
    ) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::image(settings, alt, Self::on_link_click)
    }
    fn task(&self, settings: markdown::Settings, done: bool) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::task(settings, done)
    }
    fn list_item(
        &self,
        number: Option<u64>,
        bullet: &'a markdown::Bullet,
        contents: Element<'a, markdown::Uri>,
    ) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::list_item(number, bullet, contents)
    }
    fn table_cell(
        &self,
        column: usize,
        contents: Element<'a, markdown::Uri>,
    ) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::table_cell(column, contents)
    }
    fn table(
        &self,
        settings: markdown::Settings,
        columns: &'a [markdown::Column],
        rows: &'a [markdown::Row],
    ) -> Element<'a, markdown::Uri> {
        crate::text_selection::markdown_blocks::table(markdown::table(
            self, settings, columns, rows,
        ))
    }
    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&'a str>,
        code: &'a str,
        _lines: &'a [markdown::Text],
    ) -> Element<'a, markdown::Uri> {
        if language.is_some_and(mermaid) {
            return diagram_view(
                self.diagrams.get(&blake3::hash(code.as_bytes())),
                code,
                self.loading,
                settings.code_size,
            );
        }
        self.fences.view(
            settings,
            language,
            code,
            self.marks(super::preview_find::code_key(code)),
            Some(self.fence_scroll),
        )
    }
}

pub fn diagram_view<'a, Message: Clone + 'static>(
    diagram: Option<&'a Diagram>,
    source: &'a str,
    loading: bool,
    source_size: iced::Pixels,
) -> Element<'a, Message> {
    match diagram {
        Some(Diagram::Ready { handle, .. }) => iced::widget::image(handle.clone())
            .width(iced::Length::Fill)
            .content_fit(iced::ContentFit::Contain)
            .into(),
        _ => widget::column::with_children(vec![
            crate::design::body(match diagram {
                Some(Diagram::Error(error)) => error.as_str(),
                _ if loading => "Rendering diagram…",
                _ => "Diagram preview unavailable: at most 24 unique diagrams per document.",
            })
            .into(),
            widget::selectable_text(source)
                .focus_stop(true)
                .font(iced::Font::MONOSPACE)
                .size(source_size)
                .into(),
        ])
        .spacing(space::S)
        .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #7088: copied from the preview, a document lost its lists' markers,
    /// its blank lines and its tables' rows.
    #[test]
    fn a_preview_is_copied_as_it_reads() {
        let source = "# Plan\n\n1. Build\n2. Ship\n\n| Step | Who |\n|---|---|\n| Build | Ada |\n";
        let items: Vec<_> = markdown::parse(source).collect();
        let (diagrams, fences) = (HashMap::new(), crate::code_fence::Fences::default());
        let id = iced::widget::Id::unique();
        let viewer = Viewer {
            diagrams: &diagrams,
            loading: false,
            fences: &fences,
            find: None,
            find_target: &id,
            fence_scroll: &id,
        };
        let settings = crate::design::markdown_settings(&cosmic::Theme::dark(), 16.0);
        assert_eq!(
            crate::text_selection::copied_whole(markdown::view_with(&items, settings, &viewer)),
            "Plan\n\n1. Build\n2. Ship\n\nStep\tWho\nBuild\tAda"
        );
    }

    /// #7088: a drag held past the preview's edge scrolled nothing, and one
    /// held still while the wheel turned selected nothing.
    #[test]
    fn a_drag_goes_on_past_the_edge_and_with_the_wheel() {
        use super::super::{
            DocumentState, RepositoryAction, RepositoryRuntime, TabFocus, view::editor_surface,
        };
        use cosmic::iced::advanced::clipboard::{Clipboard, Kind};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, keyboard, mouse, window};
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct Copied(Option<String>);
        impl Clipboard for Copied {
            fn read_text(&self, _kind: Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
                reply(None);
            }
            fn write(&mut self, _kind: Kind, contents: String) {
                self.0 = Some(contents);
            }
        }

        let card = crate::model::CardId::new();
        let text: String = (0..80)
            .map(|line| format!("Paragraph {line}.\n\n"))
            .collect();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "guide.md", &text);
        if let DocumentState::Editable(document) = &mut runtime.document {
            document.markdown = true;
        }
        drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
            card,
            preview: true,
        }));
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui: UserInterface<'_, _, cosmic::Theme, _> = UserInterface::build(
            editor_surface(card, &runtime, TabFocus::default()),
            Size::new(600.0, 260.0),
            Cache::new(),
            &mut renderer,
        );
        let mut copied = Copied::default();
        let mut send = |copied: &mut Copied, event: Event, at: Point| {
            let _ = ui.update(
                &[event],
                mouse::Cursor::Available(at),
                &mut renderer,
                copied,
                &mut Vec::new(),
            );
        };
        let button = mouse::Button::Left;
        let press = Event::Mouse(mouse::Event::ButtonPressed(button));
        let release = Event::Mouse(mouse::Event::ButtonReleased(button));
        let motion = |position| Event::Mouse(mouse::Event::CursorMoved { position });
        let start = Instant::now();
        let frame = |index: u64| {
            let now = start + Duration::from_millis(16 * index);
            Event::Window(window::Event::RedrawRequested(now))
        };
        let scrolled = || runtime.preview_scroll_seen.get().unwrap_or_default();

        let (inside, below) = (Point::new(60.0, 100.0), Point::new(60.0, 300.0));
        send(&mut copied, frame(0), inside);
        send(&mut copied, press.clone(), inside);
        for index in 1..10 {
            send(&mut copied, frame(index), inside);
        }
        assert_eq!(scrolled(), 0.0, "a press alone scrolls nothing");
        send(&mut copied, motion(below), below);
        for index in 10..20 {
            send(&mut copied, frame(index), below);
        }
        let on_the_way = scrolled();
        assert!(on_the_way > 50.0, "{on_the_way}");
        assert!(
            runtime.preview_user_scrolled.get(),
            "the person scrolled it"
        );
        for index in 20..1000 {
            send(&mut copied, frame(index), below);
        }
        let end = scrolled();
        assert!(end > on_the_way);
        send(&mut copied, release.clone(), below);
        let text = copied.0.take().expect("the drag selected text");
        assert!(text.ends_with("Paragraph 79."), "{text}");
        assert!(text.contains("\n\nParagraph 40.\n\n"), "{text}");
        for index in 1000..1010 {
            send(&mut copied, frame(index), below);
        }
        assert_eq!(scrolled(), end, "a finished drag scrolls nothing");

        // The text comes to a pointer that is held still.
        let still = Point::new(60.0, 160.0);
        send(&mut copied, motion(still), still);
        send(&mut copied, press, still);
        let delta = mouse::ScrollDelta::Pixels { x: 0.0, y: 120.0 };
        let wheel = Event::Mouse(mouse::Event::WheelScrolled { delta });
        send(&mut copied, wheel, still);
        assert_eq!(scrolled(), end - 120.0);
        send(&mut copied, frame(1010), still);
        let key = keyboard::Key::Character("c".into());
        let copy = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: None,
            repeat: false,
        });
        send(&mut copied, copy, still);
        let text = copied.0.take().expect("the wheel selected text");
        assert!(text.contains("Paragraph 7"), "{text}");
        send(&mut copied, release, still);
    }

    #[tokio::test]
    async fn cancelled_diagram_job_never_parses_or_renders() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let guard = CancellationGuard(cancel.clone());
        drop(guard);
        assert!(
            render(vec!["not a diagram".into()], false, MAX_CACHE_BYTES, cancel)
                .await
                .is_empty()
        );
    }

    #[test]
    fn preview_sources_use_markdown_structure_and_deduplicate_nested_fences() {
        let text = "```mermaid\nflowchart LR; A-->B\n```\n\n> ```mermaid\n> flowchart LR; A-->B\n> ```\n\n```rust\nfn main() {}\n```\n\n- Nested:\n\n  ```mermaid\n  sequenceDiagram\n  A->>B: Hello\n  ```\n";
        let items: Vec<_> = markdown::parse(text).collect();
        let sources = sources(Path::new("README.md"), text, &items);
        assert_eq!(sources.len(), 2);
        assert!(sources[0].contains("flowchart"));
        assert!(sources[1].contains("sequenceDiagram"));
        assert_eq!(
            super::sources(Path::new("workflow.MMD"), "flowchart LR; A-->B", &[]),
            vec!["flowchart LR; A-->B"]
        );
    }

    #[test]
    fn native_diagrams_render_multiple_types_and_refuse_invalid_or_expensive_input() {
        for source in [
            "flowchart LR\nA[Start] --> B{Ready?}\nB -->|Yes| C[Done]",
            "sequenceDiagram\nparticipant A as Alice\nparticipant B as Bob\nA->>B: Hello",
            "classDiagram\nAnimal <|-- Duck\nAnimal : +String name",
            "stateDiagram-v2\n[*] --> Ready\nReady --> Done\nDone --> [*]",
            "pie title Usage\n\"Remaining\" : 64\n\"Used\" : 36",
        ] {
            let diagram = render_one(source, true, MAX_CACHE_BYTES);
            assert!(
                matches!(diagram, Diagram::Ready { bytes, .. } if bytes > 0),
                "{source}: {diagram:?}"
            );
        }
        for source in [
            "this is not a diagram".to_owned(),
            "x".repeat(32 * 1024 + 1),
            format!(
                "flowchart LR\n{}",
                (0..300)
                    .map(|n| format!("N{n} --> N{}\n", n + 1))
                    .collect::<String>()
            ),
        ] {
            assert!(matches!(
                render_one(&source, false, MAX_CACHE_BYTES),
                Diagram::Error(_)
            ));
        }
        assert!(matches!(
            render_one("flowchart LR; A-->B", false, 0),
            Diagram::Error(_)
        ));
    }

    #[test]
    fn excessive_diagrams_are_not_submitted_and_cache_budget_includes_retained_images() {
        let text = (0..40)
            .map(|n| format!("```mermaid\nflowchart LR; A{n}-->B{n}\n```\n\n"))
            .collect::<String>();
        let items: Vec<_> = markdown::parse(&text).collect();
        assert_eq!(
            sources(Path::new("many.md"), &text, &items).len(),
            MAX_DIAGRAMS
        );
        let diagrams = HashMap::from([(
            blake3::hash(b"fixture"),
            Diagram::Ready {
                handle: iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]),
                bytes: MAX_CACHE_BYTES - 4,
            },
        )]);
        assert_eq!(available_budget(&diagrams), 4);
    }
}
