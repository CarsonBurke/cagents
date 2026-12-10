//! PROTOTYPE: a chat's subagents as a section of its pane's inspector.
//!
//! The section lists what each child is doing: those that failed or ask
//! something of the reader first, then those stalled on a provider error,
//! then those still working; finished children fold into one row that
//! opens to each one's result. Pressing a row shows that child's
//! transcript in the pane, and the shown child's row opens beneath into its
//! task and its latest word. A live child keeps its Stop on its row, and a
//! failed one offers to be opened or retried.
use super::*;

/// Where the section lists a child, in the order it lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::app) enum Standing {
    Failed,
    /// Asks the reader something: an approval or a question.
    NeedsYou,
    /// Still running, but held by a provider error such as a usage limit.
    Stalled,
    Working,
    Finished,
}

impl Standing {
    fn of(child: &chat::Subagent, provider: Provider) -> Self {
        if child.unloaded().is_some() {
            return Self::Finished;
        }
        if stall(child, provider).is_some() {
            return Self::Stalled;
        }
        match child.status {
            chat::ToolStatus::Failed => Self::Failed,
            chat::ToolStatus::Running if child.waiting => {
                if child_icon(child, provider) == Icon::UsageLimit {
                    Self::Stalled
                } else {
                    Self::NeedsYou
                }
            }
            chat::ToolStatus::Running | chat::ToolStatus::Waiting => Self::Working,
            _ => Self::Finished,
        }
    }

    fn words(self, count: usize) -> String {
        match self {
            Self::Failed => format!("{count} failed"),
            Self::NeedsYou => format!("{count} need you"),
            Self::Stalled => format!("{count} stalled"),
            Self::Working => format!("{count} working"),
            Self::Finished => format!("{count} done"),
        }
    }
}

/// What the section's header and the strip's control say of the children,
/// so a collapsed section still reads at a glance.
pub(in crate::app) struct Summary {
    pub total: usize,
    /// How many stand each way, by [`Standing`] in order.
    counts: [usize; 5],
    /// The mark of the first child in the most pressing standing.
    pub mark: Icon,
}

impl Summary {
    fn count(&self, standing: Standing) -> usize {
        self.counts[standing as usize]
    }

    pub fn failed(&self) -> bool {
        self.count(Standing::Failed) > 0
    }

    pub fn pressing(&self) -> bool {
        self.count(Standing::NeedsYou) + self.count(Standing::Stalled) > 0
    }

    fn standings(&self) -> impl Iterator<Item = (Standing, usize)> + '_ {
        [
            Standing::Failed,
            Standing::NeedsYou,
            Standing::Stalled,
            Standing::Working,
            Standing::Finished,
        ]
        .into_iter()
        .map(|standing| (standing, self.count(standing)))
        .filter(|(_, count)| *count > 0)
    }

    /// The words after the header's count: up to three standings, the most
    /// pressing first.
    pub fn note(&self) -> Option<String> {
        let parts: Vec<String> = self
            .standings()
            .take(3)
            .map(|(standing, count)| standing.words(count))
            .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// The strip's control: how many there are, and the most pressing
    /// standing among them, which its mark shows.
    pub fn strip_label(&self) -> String {
        let total = format!(
            "{} subagent{}",
            self.total,
            if self.total == 1 { "" } else { "s" }
        );
        match self.standings().next() {
            Some((standing, count)) if standing != Standing::Finished => {
                format!("{total} · {}", standing.words(count))
            }
            _ => total,
        }
    }

    pub fn spoken(&self) -> String {
        let said: Vec<String> = self
            .standings()
            .map(|(standing, count)| standing.words(count))
            .collect();
        format!("{} subagents: {}", self.total, said.join(", "))
    }
}

/// How much of a shown child's task and latest word its row opens to.
const DETAIL_CHARS: usize = 360;

impl Runtime {
    /// PROTOTYPE: the absolute paths this conversation edited successfully,
    /// as its runtime reported them, for the inspector's changes summary.
    /// The snapshot holds the first page of them.
    pub(in crate::app) fn edited_paths(&self) -> impl Iterator<Item = &str> {
        self.snapshot
            .file_changes
            .files
            .iter()
            .filter(|file| file.succeeded > 0)
            .filter_map(|file| file.resolved_path.as_deref())
    }

    pub(in crate::app) fn inspector_subagent_summary(&self) -> Option<Summary> {
        let provider = self.session.launch.provider;
        let children = &self.snapshot.subagents;
        let mut counts = [0; 5];
        let mut pressing: Option<(Standing, &chat::Subagent)> = None;
        for child in children {
            let standing = Standing::of(child, provider);
            counts[standing as usize] += 1;
            if pressing.is_none_or(|(most, _)| standing < most) {
                pressing = Some((standing, child));
            }
        }
        let (_, first) = pressing?;
        Some(Summary {
            total: children.len(),
            counts,
            mark: child_icon(first, provider),
        })
    }

    /// The section's rows, by [`Standing`]; finished children fold into one
    /// row, opened by `finished_open` and toggled by `toggle_finished`.
    pub(in crate::app) fn inspector_subagents(
        &self,
        available: bool,
        finished_open: bool,
        toggle_finished: Message,
    ) -> Element<'_, Message> {
        let provider = self.session.launch.provider;
        let reports = self.child_reports();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        let mut ordered: Vec<(Standing, usize, &chat::Subagent)> = self
            .snapshot
            .subagents
            .iter()
            .enumerate()
            .map(|(index, child)| (Standing::of(child, provider), index, child))
            .collect();
        ordered.sort_by_key(|(standing, index, _)| (*standing, *index));
        let finished = ordered
            .iter()
            .filter(|(standing, ..)| *standing == Standing::Finished)
            .count();
        let mut rows: Vec<Element<'_, Message>> = Vec::with_capacity(ordered.len() + 2);
        let mut fold_drawn = false;
        for (standing, _, child) in ordered {
            let done = standing == Standing::Finished;
            if done && !fold_drawn {
                fold_drawn = true;
                rows.push(self.finished_fold(finished, finished_open, toggle_finished.clone()));
            }
            if done && !finished_open {
                continue;
            }
            let report = reports.get(child.id.as_str()).copied();
            rows.push(self.inspector_child_row(child, standing, report, now, available));
            if self.selected_subagent.as_deref() == Some(child.id.as_str()) {
                rows.push(self.inspector_child_detail(child, report, available));
            }
        }
        widget::container(
            widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(Length::Fill),
        )
        .padding([space::XS, design::list::GUTTER])
        .width(Length::Fill)
        .into()
    }

    fn finished_fold(&self, count: usize, open: bool, toggle: Message) -> Element<'_, Message> {
        crate::ui_controls::list_row(None, format!("{count} finished"))
            .icon_element(crate::ui_controls::passive_icon(
                if open {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                }
                .handle(),
                design::COMPACT_ICON_SIZE,
            ))
            .name(format!(
                "{count} finished subagents, {}",
                if open { "shown" } else { "hidden" }
            ))
            .dense()
            .on_press(toggle)
            .into()
    }

    /// What a finished child came back with, on one line: its report, else
    /// the result its call returned, else how it ended.
    fn child_result(&self, child: &chat::Subagent, report: Option<&chat::Item>) -> String {
        let first_line = |text: &str| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| Self::short_description(line, ACTIVITY_CHARS))
        };
        report
            .and_then(report_text)
            .and_then(first_line)
            .or_else(|| first_line(&child.detail))
            .or_else(|| {
                self.snapshot
                    .items
                    .iter()
                    .rev()
                    .find(|item| item.id == child.id)
                    .and_then(|item| match &item.content {
                        ItemContent::Tool { output, .. } => first_line(output),
                        _ => None,
                    })
            })
            .unwrap_or_else(|| self.child_activity(child, report))
    }

    /// One child: its state's mark, its name and task over what it is doing
    /// or how it ended, how long it has been at it or since it stopped, and
    /// the controls its state offers.
    fn inspector_child_row<'a>(
        &'a self,
        child: &'a chat::Subagent,
        standing: Standing,
        report: Option<&'a chat::Item>,
        now: u64,
        available: bool,
    ) -> Element<'a, Message> {
        let target = self.target;
        let chosen = self.selected_subagent.as_deref() == Some(child.id.as_str());
        let label = self.child_label(child, 80);
        let name = self.child_choice_name(child, &label);
        let shown = self.child_label(child, usize::MAX).into_owned();
        // The task follows the name, faint, where the name is not the task:
        // the words the status line and the transcript's rows use for it.
        let task = Self::native_child_task(child)
            .map(Cow::into_owned)
            .filter(|task| *task != shown);
        let title: Element<'a, Message> = match task {
            Some(task) => crate::ui_controls::trailing(
                crate::ui_controls::fade_text(shown),
                crate::ui_controls::FadeText::caption(task)
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
                space::S,
            ),
            None => crate::ui_controls::row_label(shown),
        };
        let line = match standing {
            Standing::Finished => self.child_result(child, report),
            _ => self.child_activity(child, report),
        };
        let mut row = crate::ui_controls::list_row(None, label.clone())
            .label(title)
            .icon_element(status_mark(child, self.session.launch.provider))
            .caption(line)
            .name(name)
            .selected(chosen)
            .on_press_maybe(available.then(|| {
                action(Action::SelectSubagent(
                    target,
                    (!chosen).then(|| child.id.clone()),
                ))
            }));
        if let Some((time, full)) = row_time(child, report, now) {
            let time = crate::ui_controls::FadeText::caption(time)
                .class(cosmic::theme::Text::Custom(design::muted_text));
            row = row.marks(match full {
                Some(full) => crate::interaction::tooltip(time, full),
                None => time.into(),
            });
        }
        let control = |icon: Icon, tip: String, message: Action| -> Element<'a, Message> {
            crate::ui_controls::icon_button(icon, tip)
                .compact()
                .on_press_maybe(available.then(|| action(message)))
                .into()
        };
        if self.stoppable(child) {
            row = row.trailing(control(
                Icon::Stop,
                format!("Stop {label}"),
                Action::Command(
                    target,
                    Command::StopSubagent {
                        id: child.id.clone(),
                    },
                ),
            ));
        } else if standing == Standing::Failed {
            row = row
                .trailing(control(
                    Icon::Refresh,
                    format!("Retry {label}: ask the main agent to run it again"),
                    Action::Composer(target, self.retry_request(child, &label)),
                ))
                .trailing(control(
                    Icon::Open,
                    format!("Open {label}"),
                    Action::SelectSubagent(target, Some(child.id.clone())),
                ));
        }
        row.into()
    }

    /// A request for the main agent to run a failed child again, put in the
    /// composer for the reader to send or change, never sent for them.
    fn retry_request(&self, child: &chat::Subagent, label: &str) -> text_editor::Action {
        let task = Self::native_child_task(child)
            .map(|task| format!(" ({task})"))
            .unwrap_or_default();
        let why = Some(child.detail.trim())
            .filter(|detail| !detail.is_empty())
            .map(|detail| format!(" It failed: {}", Self::short_description(detail, 200)))
            .unwrap_or_default();
        text_editor::Action::Edit(text_editor::Edit::Paste(std::sync::Arc::new(format!(
            "Retry the {label} subagent{task}.{why}"
        ))))
    }

    /// Beneath the shown child's row: the task it was given and its latest
    /// word, its question, its error or its report, where that says more
    /// than the row's own line.
    fn inspector_child_detail<'a>(
        &'a self,
        child: &'a chat::Subagent,
        report: Option<&'a chat::Item>,
        available: bool,
    ) -> Element<'a, Message> {
        let target = self.target;
        let mut lines: Vec<Element<'a, Message>> = Vec::with_capacity(4);
        if let Some(task) = Self::native_child_task(child) {
            lines.push(
                design::caption(format!(
                    "Task: {}",
                    Self::short_description(&task, DETAIL_CHARS)
                ))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
            );
        }
        let word = report.and_then(report_text).map(str::to_owned).or_else(|| {
            let detail = child.detail.trim();
            (!detail.is_empty()).then(|| detail.to_owned())
        });
        let said = self.child_activity(child, report);
        if let Some(word) = word.filter(|word| word.trim() != said.trim()) {
            lines.push(
                design::body(Self::short_description(&word, DETAIL_CHARS))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            );
        }
        lines.push(
            crate::ui_controls::button::secondary("Back to Main")
                .on_press_maybe(available.then(|| action(Action::SelectSubagent(target, None))))
                .into(),
        );
        widget::container(
            widget::column::with_children(lines)
                .spacing(space::XS)
                .width(Length::Fill),
        )
        .padding(Padding {
            top: space::XXS,
            bottom: space::S,
            left: design::list::INSET + design::list::ICON + design::list::GAP,
            right: design::list::INSET,
        })
        .width(Length::Fill)
        .into()
    }
}
