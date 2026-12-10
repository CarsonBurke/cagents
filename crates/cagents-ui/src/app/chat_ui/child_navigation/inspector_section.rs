//! PROTOTYPE: a chat's subagents as a section of its pane's inspector.
//!
//! The section lists what each child is doing, those that ask something of
//! the reader first, then those still working; finished children fold into
//! one row. Pressing a row shows that child's transcript in the pane, and the
//! shown child's row opens beneath into its task and its latest word: its
//! question, its error or its report. A live child's Stop shows on hover.
use super::*;

/// What the section's header says of the children, so a collapsed section
/// still reads at a glance.
pub(in crate::app) struct Summary {
    pub total: usize,
    pub attention: usize,
    pub failed: bool,
    pub working: usize,
    pub finished: usize,
}

impl Summary {
    /// The words after the header's count: what asks for the reader first.
    pub fn note(&self) -> Option<String> {
        let mut parts = Vec::with_capacity(3);
        if self.attention > 0 {
            parts.push(format!("{} need you", self.attention));
        }
        if self.working > 0 {
            parts.push(format!("{} working", self.working));
        }
        if self.finished > 0 && parts.len() < 2 {
            parts.push(format!("{} done", self.finished));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    pub fn spoken(&self) -> String {
        format!(
            "{} subagents, {} need attention, {} working, {} finished",
            self.total, self.attention, self.working, self.finished
        )
    }
}

/// How many lines of a shown child's latest word its row opens to.
const DETAIL_CHARS: usize = 360;

impl Runtime {
    pub(in crate::app) fn inspector_subagent_summary(&self) -> Option<Summary> {
        let children = &self.snapshot.subagents;
        if children.is_empty() {
            return None;
        }
        let mut summary = Summary {
            total: children.len(),
            attention: 0,
            failed: false,
            working: 0,
            finished: 0,
        };
        for child in children {
            match Section::of(child) {
                Section::Attention => {
                    summary.attention += 1;
                    summary.failed |= child.status == chat::ToolStatus::Failed;
                }
                Section::Working => summary.working += 1,
                Section::Finished | Section::Earlier => summary.finished += 1,
            }
        }
        Some(summary)
    }

    /// The section's rows: those needing the reader, then working ones,
    /// then one row finished children fold into, opened by `finished_open`
    /// and toggled by `toggle_finished`.
    pub(in crate::app) fn inspector_subagents(
        &self,
        available: bool,
        finished_open: bool,
        toggle_finished: Message,
    ) -> Element<'_, Message> {
        let reports = self.child_reports();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        let mut ordered: Vec<(Section, usize, &chat::Subagent)> = self
            .snapshot
            .subagents
            .iter()
            .enumerate()
            .map(|(index, child)| (Section::of(child), index, child))
            .collect();
        ordered.sort_by_key(|(section, index, _)| (*section, *index));
        let mut rows: Vec<Element<'_, Message>> = Vec::with_capacity(ordered.len() + 2);
        let finished = ordered
            .iter()
            .filter(|(section, ..)| matches!(section, Section::Finished | Section::Earlier))
            .count();
        let mut fold_drawn = false;
        for (section, _, child) in ordered {
            let done = matches!(section, Section::Finished | Section::Earlier);
            if done && !fold_drawn {
                fold_drawn = true;
                rows.push(self.finished_fold(finished, finished_open, toggle_finished.clone()));
            }
            if done && !finished_open {
                continue;
            }
            let report = reports.get(child.id.as_str()).copied();
            rows.push(self.inspector_child_row(child, report, now, available));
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

    /// One child: its state's mark, its name over what it is doing or how
    /// it ended, and how long it has been at it or since it stopped.
    fn inspector_child_row<'a>(
        &'a self,
        child: &'a chat::Subagent,
        report: Option<&'a chat::Item>,
        now: u64,
        available: bool,
    ) -> Element<'a, Message> {
        let target = self.target;
        let chosen = self.selected_subagent.as_deref() == Some(child.id.as_str());
        let label = self.child_label(child, 80);
        let name = self.child_choice_name(child, &label);
        let mut row = crate::ui_controls::list_row(None, self.child_label(child, usize::MAX))
            .icon_element(status_mark(child, self.session.launch.provider))
            .caption(self.child_activity(child, report))
            .name(name)
            .selected(chosen)
            .on_press_maybe(available.then(|| {
                action(Action::SelectSubagent(
                    target,
                    (!chosen).then(|| child.id.clone()),
                ))
            }));
        if let Some(time) = row_time(child, report, now) {
            row = row.marks(
                crate::ui_controls::FadeText::caption(time)
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            );
        }
        let region = crate::ui_controls::hover_reveal::Region::new();
        let stoppable = self.stoppable(child);
        if stoppable {
            row = row.hover_actions(
                crate::ui_controls::icon_button(Icon::Stop, format!("Stop {label}"))
                    .compact()
                    .on_press_maybe(available.then(|| {
                        action(Action::Command(
                            target,
                            Command::StopSubagent {
                                id: child.id.clone(),
                            },
                        ))
                    })),
                &region,
                |theme| theme.cosmic().background(false).base.into(),
            );
        }
        let row: Element<'a, Message> = row.into();
        if stoppable {
            crate::ui_controls::hover_reveal::region(row, &region)
        } else {
            row
        }
    }

    /// Beneath the shown child's row: the task it was given and its latest
    /// word, its question, its error or its report, with its controls.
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
            (!detail.is_empty()).then(|| {
                chat::failure::Failure::parse(self.session.launch.provider, detail)
                    .map_or_else(|| detail.to_owned(), |failure| failure.summary)
            })
        });
        // The row above already says its first line; say more only where
        // there is more to say.
        let said = self.child_activity(child, report);
        if let Some(word) = word.filter(|word| word.trim() != said.trim()) {
            lines.push(
                design::body(Self::short_description(&word, DETAIL_CHARS))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            );
        }
        let mut controls: Vec<Element<'a, Message>> = Vec::with_capacity(2);
        if self.stoppable(child) {
            controls.push(
                crate::ui_controls::button::secondary("Stop")
                    .icon(Icon::Stop.handle())
                    .on_press_maybe(available.then(|| {
                        action(Action::Command(
                            target,
                            Command::StopSubagent {
                                id: child.id.clone(),
                            },
                        ))
                    }))
                    .into(),
            );
        }
        controls.push(
            crate::ui_controls::button::secondary("Back to Main")
                .on_press_maybe(available.then(|| action(Action::SelectSubagent(target, None))))
                .into(),
        );
        lines.push(
            widget::row::with_children(controls)
                .spacing(space::XS)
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
