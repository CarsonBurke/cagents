//! The project and device of a new chat, chosen above its composer.

use super::super::new_chat_scope::{
    DEVICE_CONTROL, NewChatScope, PROJECT_CONTROL, SCOPE_ADD_CONTROL, SCOPE_LIST,
    SCOPE_SEARCH_CONTROL, ScopeChoice, ScopeKind, ScopeRow, matching_rows, scope_row_control,
};
use super::*;

/// The least of a name worth drawing beside its icon in a narrow pane.
const NAME_LEAST: f32 = 24.0;

impl Runtime {
    /// Where the new chat starts, as two choices without a surface of their
    /// own: they set up the message below rather than belong to it.
    pub(super) fn new_chat_row<'a>(
        &'a self,
        scope: NewChatScope,
        transitioning: bool,
    ) -> Element<'a, Message> {
        let NewChatScope {
            project,
            device,
            adds,
            local,
            rows,
        } = scope;
        let device_icon = if local { Icon::Display } else { Icon::Server };
        if let Some(opening) = &self.placing {
            let label = crate::app::device_ui::device_label(&opening.device);
            let opens = footer_cell(
                widget::row::with_children([
                    crate::ui_controls::activity_spinner(
                        f32::from(design::COMPACT_ICON_SIZE),
                        design::accent_color,
                    ),
                    crate::ui_controls::FadeText::caption(format!("Opening on {label}…")).into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            );
            let keep = crate::ui_controls::icon_button(Icon::Close, "Keep this chat here")
                .id(card_control_id(self.target.card, "chat-scope-keep"))
                .on_press_maybe(
                    (!opening.cancelled()).then(|| action(Action::KeepChatHere(self.target))),
                );
            return widget::container(
                widget::row::with_children([crate::ui_controls::shrinkable(opens), keep.into()])
                    .align_y(Alignment::Center),
            )
            .padding([0.0, FOOTER_INSET])
            .into();
        }
        let open = self
            .scope_picker
            .as_ref()
            .filter(|_| !transitioning)
            .map(|picker| picker.kind);
        let mut rows = Some(rows);
        let mut chooser = |kind: ScopeKind, icon: Icon, name: String| {
            let rows = (open == Some(kind)).then(|| rows.take().unwrap_or_default());
            self.scope_chooser(kind, icon, name, rows, adds, transitioning)
        };
        let project = chooser(
            ScopeKind::Project,
            Icon::Folder,
            project.unwrap_or_else(|| "Choose a project".into()),
        );
        let device = device.map(|device| chooser(ScopeKind::Device, device_icon, device));
        widget::container(
            widget::row::with_children(
                std::iter::once(project)
                    .chain(device)
                    .map(crate::ui_controls::shrinkable),
            )
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
        )
        .padding([0.0, FOOTER_INSET])
        .into()
    }

    fn scope_chooser<'a>(
        &'a self,
        kind: ScopeKind,
        icon: Icon,
        name: String,
        rows: Option<Vec<ScopeRow>>,
        adds: bool,
        transitioning: bool,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = rows.is_some();
        let what = match kind {
            ScopeKind::Project if self.project_unchosen() => "Choose a project".to_owned(),
            ScopeKind::Project => format!("Choose a project, now {name}"),
            ScopeKind::Device => format!("Choose a device, now {name}"),
        };
        let chevron = widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE);
        let anchor = widget::button::custom(
            widget::row::with_children([
                widget::icon(icon.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
                crate::ui_controls::trailing(
                    crate::ui_controls::FadeText::caption(name)
                        .limit(FOOTER_LABEL)
                        .least(NAME_LEAST),
                    chevron,
                    step::GAP_XS,
                ),
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(what)
        .id(card_control_id(target.card, kind.control()))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press_maybe((!transitioning).then(|| action(Action::ScopePicker(target, kind, !open))));
        crate::ui_controls::popover(
            anchor,
            rows.map(|rows| self.scope_choices(kind, &rows, adds)),
            widget::popover::Position::Top,
            self.picker_close(
                match kind {
                    ScopeKind::Project => PROJECT_CONTROL,
                    ScopeKind::Device => DEVICE_CONTROL,
                },
                Action::ScopePicker(target, kind, false),
            ),
        )
    }

    fn scope_choices<'a>(
        &'a self,
        kind: ScopeKind,
        rows: &[ScopeRow],
        adds: bool,
    ) -> Element<'a, Message> {
        let target = self.target;
        let query = self
            .scope_picker
            .as_ref()
            .and_then(|picker| picker.query.as_deref());
        let choose = move |choice: &ScopeChoice| {
            action(match choice {
                ScopeChoice::Project(id) => Action::ChooseProject(target, *id),
                ScopeChoice::Device(name) => Action::ChooseDevice(target, name.clone()),
            })
        };
        let found = matching_rows(rows, query.unwrap_or_default());
        // Only a search has a best match, which Enter takes.
        let top = query
            .filter(|query| !query.trim().is_empty())
            .and_then(|_| found.iter().find(|(_, row)| row.available))
            .map(|(index, row)| (*index, choose(&row.choice)));
        let (search, none, add_icon, add, add_action) = match kind {
            ScopeKind::Project => (
                "Search projects",
                "No project matches that.",
                Icon::OpenFolder,
                "Open folder…",
                Action::OpenProjectFolder(target),
            ),
            ScopeKind::Device => (
                "Search devices",
                "No device matches that.",
                Icon::Plus,
                "Connect to a device…",
                Action::ConnectDevice(target),
            ),
        };
        let mut content: Vec<Element<'a, Message>> = Vec::new();
        if let Some(query) = query {
            let submit = top.as_ref().map(|(_, message)| message.clone());
            content.push(
                crate::ui_controls::field::search(search, query)
                    .id(card_control_id(target.card, SCOPE_SEARCH_CONTROL))
                    .width(Length::Fill)
                    .on_input(move |query| action(Action::ScopeQuery(target, query)))
                    .on_focus(action(Action::SearchFocused(target)))
                    .on_submit_maybe(submit.map(|message| move |_: String| message.clone()))
                    .into(),
            );
        }
        if found.is_empty() && query.is_some() {
            content.push(
                widget::container(
                    design::caption(none).class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .padding([step::GAP_XS, step::GAP_S])
                .into(),
            );
        }
        let listed = found.into_iter().map(|(index, row)| {
            let icon = match &row.choice {
                ScopeChoice::Project(_) => Icon::Folder,
                ScopeChoice::Device(name) if name == "local" => Icon::Display,
                ScopeChoice::Device(_) => Icon::Server,
            };
            let mut item = crate::ui_controls::list_row(Some(icon), row.label.clone());
            if let Some(avatar) = &row.avatar {
                item = item.icon_element(crate::ui_controls::project_icon(
                    Some(avatar),
                    design::ROW_ICON_SIZE,
                ));
            }
            let mut item = item
                .menu()
                .id(scope_row_control(target.card, index))
                .on_press_maybe(row.available.then(|| choose(&row.choice)));
            if let Some(detail) = row.shown_detail(rows, query.unwrap_or_default()) {
                item = match &row.choice {
                    ScopeChoice::Project(_) => item.caption_path(detail.to_owned()),
                    ScopeChoice::Device(_) => item.caption(detail.to_owned()),
                };
            }
            // The row Enter takes shows its key, as the search's answer.
            if top.as_ref().is_some_and(|(best, _)| *best == index) {
                item = item.trailing(crate::interaction::key_caps(
                    &crate::interaction::KeyChord::new("Enter"),
                ));
            }
            item.trailing(crate::ui_controls::choice_mark(row.selected))
                .into()
        });
        let list = crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(listed.collect::<Vec<Element<'a, Message>>>())
                .spacing(space::XXS)
                .padding(design::with_vertical_rail(iced::Padding::ZERO)),
        );
        let list: Element<'a, Message> = if query.is_some() {
            crate::interaction::type_to_search(list, move |text| {
                action(Action::SearchType(
                    target,
                    super::super::SearchPicker::Scope,
                    text,
                ))
            })
        } else {
            list
        };
        content.push(
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(list)
                    .id(card_control_id(target.card, SCOPE_LIST))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                design::component_base,
            ))
            .max_height(design::MODEL_POPUP_CEILING)
            .into(),
        );
        if adds {
            content.push(
                crate::ui_controls::list_row(Some(add_icon), add)
                    .menu()
                    .id(card_control_id(target.card, SCOPE_ADD_CONTROL))
                    .on_press(action(add_action))
                    .into(),
            );
        }
        widget::column::with_children(content)
            .spacing(space::XXS)
            .width(design::MODEL_POPUP_WIDTH)
            .into()
    }
}
