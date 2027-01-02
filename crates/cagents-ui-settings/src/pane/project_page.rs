//! A project's page: what it tells its agents, where it is, and how its new
//! chats start.

use std::path::{Path, PathBuf};

use cagents_ui_kit::{
    code_fence,
    repository_widget::agent_instructions::{Follows, Holds, InstructionFile},
};
use cosmic::widget::markdown;

use super::{device_trust, *};

/// What the person asks of the project whose page is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    NewChannel,
    Rename,
    /// Opens an instruction file, by its path in the project.
    Edit(PathBuf),
    Add(PathBuf),
    /// Shows a long file whole, or only where it starts.
    ShowWhole(PathBuf, bool),
    /// Reads the instruction files once more.
    ReadAgain,
    ShowFolder,
    OpenRepository,
    /// New chats in the project start on this account.
    UseAccount(account::AccountId),
    /// They start on the account that other projects' do.
    UseEveryones(agent::Provider),
    Remove,
    /// Opens a link in the text of an instruction file, which is named first, by
    /// its path in the project.
    OpenLink(PathBuf, String),
}

pub struct Page<'a> {
    pub name: &'a str,
    /// The device the project is on, if it isn't on this computer.
    pub device: Option<&'a str>,
    pub instructions: Instructions<'a>,
    /// Where the project's main folder is.
    pub folder: String,
    pub repository: Option<Repository>,
    /// The accounts of each provider, `selected` where the project chose one.
    pub accounts: Vec<(agent::Provider, Vec<DefaultChoice>)>,
    pub trust: Trust<'a>,
    /// What the settings keep the project's trust under.
    pub trusted_as: String,
    /// The last change of a setting, if it couldn't be saved.
    pub save_error: Option<&'a str>,
}

/// Where the project's commits are shared.
pub struct Repository {
    pub address: String,
    /// It can be opened in a browser.
    pub opens: bool,
}

pub enum Instructions<'a> {
    Reading,
    /// Why there is no folder to read them in.
    Nowhere(&'static str),
    /// Why the project's folder can't be read.
    Unread(&'a str),
    Read(Vec<InstructionRow<'a>>),
}

/// One instruction file of the page.
pub struct InstructionRow<'a> {
    pub file: &'a InstructionFile,
    /// What of it is laid out, if it holds a text.
    pub preview: Option<Preview<'a>>,
    pub adding: bool,
    /// Why it couldn't be added.
    pub problem: Option<&'a str>,
}

pub struct Preview<'a> {
    pub items: &'a [markdown::Item],
    pub fences: &'a code_fence::Fences,
    /// The rest of a long file is shown too.
    pub whole: bool,
}

/// The button on the row of the instruction file at `path`, which
/// keeps the keyboard as the file comes and goes.
fn instruction_id(path: &Path) -> widget::Id {
    widget::Id::new(format!("project.instructions.{}", path.display()))
}

/// Where the page takes the keyboard.
pub fn focus() -> widget::Id {
    widget::Id::new("project.new-channel")
}

pub fn view<'a>(page: Page<'a>) -> Element<'a, Action> {
    ui_controls::responsive(move |size| layout(&page, size.width)).into()
}

fn press(action: Command) -> Action {
    Action::Project(action)
}

fn layout<'a>(page: &Page<'a>, width: f32) -> Element<'a, Action> {
    let title = ui_controls::labeled_controls(
        design::display(page.name)
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .width(Length::Fill),
        [
            ui_controls::button::secondary("Rename")
                .name("Rename project")
                .on_press(press(Command::Rename))
                .into(),
            ui_controls::button::primary("New channel")
                .id(focus())
                .on_press(press(Command::NewChannel))
                .into(),
        ],
    )
    .min_label(TITLE_MIN_WIDTH)
    .spacing(space::S)
    .label_gap(space::S);
    let header = ui_controls::page_column(
        title,
        width,
        ui_controls::PAGE_WIDTH,
        ui_controls::page_top(width),
        0.0,
    );
    let sections = [
        Some(settings_widgets::titled(
            "Agent instructions",
            instructions(&page.instructions, page.device),
        )),
        agents(page),
        Some(settings_widgets::titled("Location", location(page))),
        Some(remove()),
    ];
    let scroll = widget::scrollable(ui_controls::page_column(
        widget::column::with_children(sections.into_iter().flatten())
            .spacing(design::rhythm::SECTION_TO_SECTION)
            .width(Length::Fill),
        width,
        ui_controls::PAGE_WIDTH,
        design::rhythm::PAGE_TO_SECTION,
        space::XL,
    ))
    .direction(iced::widget::scrollable::Direction::Vertical(
        design::scrollbar(),
    ))
    .id(settings_widgets::content_id())
    .width(Length::Fill)
    .height(Length::Fill);
    widget::column::with_children([
        header.into(),
        interaction::overflow_fade_y(interaction::reveal_focus(scroll), design::base),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// What a name keeps before the button beside it goes beneath.
const TITLE_MIN_WIDTH: f32 = 160.0;

fn words<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Action> {
    design::description(text).into()
}

fn instructions<'a>(read: &Instructions<'a>, device: Option<&str>) -> Element<'a, Action> {
    let rows = match read {
        Instructions::Reading => vec![words("Reading…")],
        Instructions::Nowhere(reason) => vec![words(*reason)],
        Instructions::Unread(reason) => vec![
            ui_controls::labeled_controls(
                design::announced(design::description(format!(
                    "Couldn’t read the project’s folder: {reason}"
                ))),
                [ui_controls::button::secondary("Try again")
                    .on_press(press(Command::ReadAgain))
                    .into()],
            )
            .min_label(PROJECT_LABEL_MIN_WIDTH)
            .label_gap(space::S)
            .into(),
        ],
        Instructions::Read(files) => files
            .iter()
            .map(|row| instruction_file(row, device))
            .collect(),
    };
    settings_widgets::card(rows)
}

/// What a file is, in a line beneath its name, if its text doesn't say it.
fn standing(file: &InstructionFile, device: Option<&str>) -> Option<String> {
    Some(match &file.holds {
        Holds::Text(text) => format!("Links to {}", text.from.as_ref()?.display()),
        Holds::Missing => match device {
            Some(device) => {
                format!("Not in this project. To add it, use cagents on {device} or ask an agent.")
            }
            None => "Not in this project".into(),
        },
        Holds::Empty => "Empty".into(),
        Holds::Follows { to, how } => {
            let how = match how {
                Follows::Link => "Links to",
                Follows::Import => "Imports",
                Follows::Copy => "Says the same as",
            };
            format!("{how} {}", to.display())
        }
        Holds::Outside(to) => format!(
            "Links to {}. That is outside the project, so it isn’t shown.",
            ui_controls::display_path(to)
        ),
        Holds::Broken(to) => format!(
            "Links to {}, which isn’t there",
            ui_controls::display_path(to)
        ),
        Holds::Unreadable(why) => format!("Can’t be shown: {why}"),
    })
}

fn instruction_file<'a>(row: &InstructionRow<'a>, device: Option<&str>) -> Element<'a, Action> {
    let file = row.file;
    let path = &file.path;
    let named = path.display().to_string();
    let button: Option<Element<'a, Action>> = match &file.holds {
        // Only this computer's files can be made here.
        Holds::Missing => device.is_none().then(|| {
            ui_controls::button::secondary("Add")
                .name(format!("Add {named}"))
                .on_press_maybe((!row.adding).then(|| press(Command::Add(path.clone()))))
                .focus_stop(true)
        }),
        Holds::Broken(_) => None,
        // A device's own editor panes stay in the project.
        Holds::Outside(_) if device.is_some() => None,
        Holds::Outside(_) | Holds::Unreadable(_) => Some(
            ui_controls::button::secondary("Open")
                .name(format!("Open {named}"))
                .on_press(press(Command::Edit(path.clone()))),
        ),
        Holds::Empty | Holds::Text(_) | Holds::Follows { .. } => Some(
            ui_controls::button::secondary("Edit")
                .name(format!("Edit {named}"))
                .on_press(press(Command::Edit(path.clone()))),
        ),
    }
    .map(|button| button.id(instruction_id(path)).into());
    let mut children = vec![setting_row(
        named.clone(),
        standing(file, device),
        button.into_iter().collect(),
    )];
    if let Some(problem) = row.problem {
        children.push(
            design::announced(
                design::description(problem)
                    .class(cosmic::theme::Text::Custom(design::destructive_text)),
            )
            .into(),
        );
    }
    if let (Holds::Text(text), Some(preview)) = (&file.holds, &row.preview) {
        children.push(
            code_fence::view(
                preview.items,
                design::markdown_settings(&cosmic::theme::active(), design::text_body()),
                preview.fences,
            )
            .map(move |uri| press(Command::OpenLink(path.clone(), uri.to_string()))),
        );
        if text.opening().is_some() {
            children.push(if text.whole().is_none() {
                words("Only the start is shown. Choose Edit to read the rest.")
            } else {
                let label = if preview.whole {
                    "Show less".to_owned()
                } else {
                    format!("Show all {} lines", text.lines())
                };
                ui_controls::button::quiet(label.clone())
                    .name(format!("{label} of {named}"))
                    .outdent()
                    .on_press(press(Command::ShowWhole(path.clone(), !preview.whole)))
                    .into()
            });
        }
    }
    widget::column::with_children(children)
        .spacing(space::S)
        .width(Length::Fill)
        .into()
}

/// A name with what there is to say of it beneath, and its `controls` at the
/// end of the line. Unlike a setting's, the detail can be a path that no
/// space breaks.
fn setting_row<'a>(
    label: impl Into<Cow<'a, str>> + 'a,
    detail: Option<String>,
    controls: Vec<Element<'a, Action>>,
) -> Element<'a, Action> {
    let mut named = vec![design::heading(label).into()];
    if let Some(detail) = detail {
        named.push(words(detail));
    }
    interaction::focus_group(
        ui_controls::labeled_controls(
            widget::column::with_children(named)
                .spacing(design::rhythm::LABEL_TO_DESCRIPTION)
                .width(Length::Fill),
            controls,
        )
        .min_label(PROJECT_LABEL_MIN_WIDTH)
        .label_gap(space::S),
    )
}

fn location<'a>(page: &Page<'a>) -> Element<'a, Action> {
    let folder = match page.device {
        Some(device) => format!("Browse files on {device}"),
        None => "Show in file manager".to_owned(),
    };
    let mut rows = vec![setting_row(
        "Folder",
        Some(page.folder.clone()),
        vec![
            ui_controls::button::secondary(folder)
                .on_press(press(Command::ShowFolder))
                .into(),
        ],
    )];
    if let Some(repository) = &page.repository {
        rows.push(setting_row(
            "Repository",
            Some(repository.address.clone()),
            repository
                .opens
                .then(|| {
                    ui_controls::button::secondary("Open on GitHub")
                        .on_press(press(Command::OpenRepository))
                        .into()
                })
                .into_iter()
                .collect(),
        ));
    }
    settings_widgets::card(rows)
}

/// How new chats in the project start, if there is anything to choose.
fn agents<'a>(page: &Page<'a>) -> Option<Element<'a, Action>> {
    let mut rows: Vec<Element<'a, Action>> = page
        .accounts
        .iter()
        .map(|(provider, choices)| account_choice(*provider, choices).shown())
        .collect();
    rows.extend(page.trust.of_project(&page.trusted_as));
    if let Some(error) = page.save_error {
        rows.push(
            design::announced(
                design::description(error)
                    .class(cosmic::theme::Text::Custom(design::destructive_text)),
            )
            .into(),
        );
    }
    (!rows.is_empty())
        .then(|| settings_widgets::titled("New chats here", settings_widgets::card(rows)))
}

/// The account of `provider` that the project's new chats start on.
fn account_choice<'a>(provider: agent::Provider, choices: &[DefaultChoice]) -> Setting<'a, Action> {
    let selected = choices
        .iter()
        .position(|choice| choice.selected)
        .map_or(0, |index| index + 1);
    let labels: Vec<String> = std::iter::once("Same as other projects".to_owned())
        .chain(choices.iter().map(account_label))
        .collect();
    let ids: Vec<_> = choices.iter().map(|choice| choice.id.clone()).collect();
    let label = format!("{} account", provider.label());
    setting_field(
        label.clone(),
        "",
        ui_controls::field::select(labels, Some(selected), move |index| {
            press(match index.checked_sub(1) {
                Some(index) => Command::UseAccount(ids[index].clone()),
                None => Command::UseEveryones(provider),
            })
        })
        .name(label)
        .into(),
    )
}

fn remove<'a>() -> Element<'a, Action> {
    settings_widgets::card(vec![setting_row(
        "Remove from cagents",
        Some("The folder and its files stay.".into()),
        vec![
            ui_controls::button::secondary("Remove")
                .name("Remove project")
                .on_press(press(Command::Remove))
                .into(),
        ],
    )])
}

impl<'a> Trust<'a> {
    /// The row that says whether new chats trust the project recorded as
    /// `project`, unless nothing is known of it.
    fn of_project(&self, project: &str) -> Option<Element<'a, Action>> {
        let (answers, enabled, error) = match self {
            Self::Here(answers) => (answers, true, None),
            Self::Device { device, answers } => match answers {
                DeviceAnswers::Known {
                    projects,
                    saving,
                    projects_error,
                    ..
                } => (projects, !saving, *projects_error),
                unknown => {
                    return device_trust::unknown(device, unknown)
                        .map(|lines| setting_field(TRUST, "", lines).stacked().shown());
                }
            },
        };
        let answer = answers.iter().find(|answer| answer.project == project)?;
        let row = project_answer(answer, TRUST, enabled);
        let mut children = vec![interaction::region_focus_fallback(
            row,
            interaction::Watch::Leaving,
            project_switch(project),
        )];
        // Until then the row says what having no answer does.
        if answer.trusted.is_some() {
            children.push(words(
                "When off, new chats leave out the permission rules, tools and settings it brings. Muse, Antigravity and Oh My Pi can still run some of it.",
            ));
        }
        if let Some(error) = error {
            children.push(
                design::announced(
                    design::description(error)
                        .class(cosmic::theme::Text::Custom(design::destructive_text)),
                )
                .into(),
            );
        }
        Some(
            widget::column::with_children(children)
                .spacing(design::rhythm::LABEL_TO_DESCRIPTION)
                .width(Length::Fill)
                .into(),
        )
    }
}

const TRUST: &str = "Trust this project";

#[cfg(test)]
mod tests {
    use super::*;
    use cagents_ui_kit::repository_widget::{FileHost, agent_instructions};

    #[derive(Default)]
    struct Said {
        texts: Vec<(String, iced::Rectangle)>,
        controls: Vec<iced::Rectangle>,
    }

    impl iced::advanced::widget::Operation for Said {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
            visit(self);
        }

        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            self.controls.push(bounds);
        }

        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            self.texts.push((text.to_owned(), bounds));
        }
    }

    impl Said {
        fn has(&self, text: &str) -> bool {
            self.texts.iter().any(|(said, _)| said == text)
        }
    }

    fn files(held: &[(&str, &str)]) -> Vec<InstructionFile> {
        let root = tempfile::tempdir().unwrap();
        for (name, text) in held {
            std::fs::write(root.path().join(name), text).unwrap();
        }
        agent_instructions::read(&FileHost::Local, root.path()).unwrap()
    }

    fn page<'a>(files: &'a [InstructionFile], device: Option<&'a str>) -> Page<'a> {
        Page {
            name: "fieldnotes",
            device,
            instructions: Instructions::Read(
                files
                    .iter()
                    .map(|file| InstructionRow {
                        file,
                        preview: None,
                        adding: false,
                        problem: None,
                    })
                    .collect(),
            ),
            folder: "~/a/long/way/down/to/the/folder/where/fieldnotes/is/kept".into(),
            repository: None,
            accounts: Vec::new(),
            trust: Trust::Here(Vec::new()),
            trusted_as: "/fieldnotes".into(),
            save_error: None,
        }
    }

    fn laid_out(page: &Page<'_>, width: f32) -> Said {
        use iced::advanced::{Layout, layout, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let mut element = layout(page, width);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 2000.0)),
        );
        let mut said = Said::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut said);
        said
    }

    #[test]
    fn each_instruction_file_says_what_it_is_once() {
        let files = files(&[("AGENTS.md", "Be kind."), ("CLAUDE.md", "@AGENTS.md\n")]);
        let said = laid_out(&page(&files, None), 700.0);
        assert!(said.has("Imports AGENTS.md"));
        assert!(!said.has("Add"));
        assert_eq!(
            said.texts.iter().filter(|(text, _)| text == "Edit").count(),
            2
        );
    }

    #[test]
    fn a_missing_file_can_be_added_only_on_this_computer() {
        let files = files(&[]);
        let here = laid_out(&page(&files, None), 700.0);
        assert!(here.has("Add"));
        let there = laid_out(&page(&files, Some("fw16")), 700.0);
        assert!(!there.has("Add"));
        assert!(
            there
                .texts
                .iter()
                .any(|(text, _)| text.contains("use cagents on fw16"))
        );
    }

    #[test]
    fn a_narrow_page_keeps_its_controls_in_view() {
        let files = files(&[("AGENTS.md", "Be kind.")]);
        for width in [240.0, 320.0, 480.0, 1_200.0] {
            let said = laid_out(&page(&files, None), width);
            assert!(!said.controls.is_empty());
            for control in said.controls {
                assert!(
                    control.x >= 0.0 && control.x + control.width <= width,
                    "{control:?} at {width}"
                );
            }
        }
    }

    #[test]
    fn a_trust_answer_is_the_projects_own() {
        let files = files(&[]);
        let mut shown = page(&files, None);
        let answer = |project: &str| ProjectAnswer {
            project: project.into(),
            name: "fieldnotes".into(),
            trusted: Some(true),
            off_with: None,
        };
        shown.trust = Trust::Here(vec![answer("/another")]);
        let answered = |shown: &Page<'_>| {
            (laid_out(shown, 700.0).texts.iter()).any(|(text, _)| text.starts_with("When off"))
        };
        assert!(!answered(&shown));
        shown.trust = Trust::Here(vec![answer("/another"), answer("/fieldnotes")]);
        assert!(answered(&shown));
    }
}
