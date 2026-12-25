//! Device project chooser layout, diagnostics, and remote window launch helpers.

use super::*;

impl Cagents {
    /// Open repository in a device window: a folder chooser on the device,
    /// with one labelled way to finish.
    pub(super) fn project_chooser_layout(&self, size: iced::Size) -> Element<'_, Message> {
        let state = &self.device_ui;
        let device = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("this computer");
        let enabled = !state.busy;
        let browse = state.can_browse();
        let visit = |path: PathBuf| enabled.then_some(Message::Device(Action::Visit(path)));
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(vec![
                design::heading(format!("Open a project on {device}"))
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::icon_button(Icon::Close, "Cancel")
                    .on_press_maybe(state.can_close().then_some(Message::Device(Action::Close)))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::M)
            .into(),
            design::caption(format!(
                "Go to the project's folder on {device}, then open it."
            ))
            .into(),
            widget::row::with_children(vec![
                crate::ui_controls::icon_button(Icon::ChevronUp, "Parent folder")
                    .on_press_maybe(
                        state
                            .directory
                            .parent()
                            .and_then(|parent| visit(parent.to_owned())),
                    )
                    .into(),
                crate::ui_controls::field::text("Folder", &state.path)
                    .id(widget::Id::new(CHOOSER_FOLDER_ID))
                    .on_input(|value| Message::Device(Action::Path(value)))
                    .on_submit_maybe(browse.then_some(|_| Message::Device(Action::Browse)))
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::icon_button(Icon::Refresh, "Go to folder")
                    .on_press_maybe(browse.then_some(Message::Device(Action::Browse)))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::XS)
            .into(),
        ];
        // Where the device's other projects live is where another one most
        // likely is, after the home folder.
        let home = crate::device::home();
        let mut places: Vec<PathBuf> = home.into_iter().cloned().collect();
        for project in &self.sidebar_model.projects {
            if let Some(parent) = worktree_ui::project_main_checkout(project).parent()
                && !places.iter().any(|place| place == parent)
            {
                places.push(parent.to_owned());
            }
        }
        if !places.is_empty() {
            rows.push(
                widget::flex_row(
                    places
                        .into_iter()
                        .take(4)
                        .map(|place| {
                            let label = if Some(&place) == home {
                                "Home".to_owned()
                            } else {
                                place
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| place.display().to_string())
                            };
                            crate::interaction::tooltip(
                                crate::ui_controls::button::secondary(label)
                                    .icon(Icon::Folder)
                                    .on_press_maybe(visit(place.clone())),
                                place.display().to_string(),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
                .spacing(space::S as u16)
                .into(),
            );
        }
        if let Some(notice) = &state.notice {
            rows.push(design::caption(notice).into());
        }
        // An open waits on the device, and then on its daemon's registry;
        // Cancel withdraws it until it is applied.
        if let Some(caption) = state
            .opening_caption()
            .or_else(|| state.queued_browse_caption())
        {
            rows.push(design::caption(caption).into());
        } else if state.busy {
            rows.push(design::caption("Loading…").into());
        }
        // Only folders can be projects; files would only be noise here.
        let folders: Vec<Element<'_, Message>> = state
            .entries
            .iter()
            .filter(|entry| entry.directory)
            .map(|entry| {
                widget::button::custom(
                    widget::row::with_children(vec![
                        widget::icon(Icon::Folder.handle())
                            .size(design::ROW_ICON_SIZE)
                            .into(),
                        crate::ui_controls::file_label(&entry.name)
                            .width(Length::Fill)
                            .into(),
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                )
                .name(entry.name.clone())
                .class(crate::ui_controls::control_style(false, None))
                .padding([6.0, space::S])
                .width(Length::Fill)
                // Listing resolves a linked folder, so it can be followed.
                .on_press_maybe(visit(state.directory.join(&entry.name)))
                .into()
            })
            .collect();
        let list: Element<'_, Message> = if folders.is_empty() && !state.busy {
            widget::container(design::caption("No folders here"))
                .center(Length::Fill)
                .height(120)
                .into()
        } else {
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::column::with_children(folders)
                        .spacing(space::XXS)
                        .padding(design::with_vertical_rail(Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height((size.height - 360.0).clamp(160.0, 420.0)),
                design::dialog_base,
            )
        };
        rows.push(list);
        if let Some(reason) = self.workspace_write_hold_reason() {
            rows.push(design::caption(reason).into());
        }
        // Open project opens what the folder field names, typed or browsed.
        let folder = Path::new(state.path.trim())
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        let open = crate::ui_controls::button::primary(match &folder {
            Some(name) => format!("Open {name}"),
            None => "Open project".into(),
        })
        .on_press_maybe(
            (enabled && !self.workspace_write_held() && !state.path.trim().is_empty())
                .then_some(Message::Device(Action::OpenProject)),
        );
        dialog_ui::scrolling_surface_with_actions(
            widget::column::with_children(rows).spacing(space::M),
            dialog_ui::confirmation_actions(
                crate::ui_controls::button::secondary("Cancel")
                    .on_press_maybe(state.can_close().then_some(Message::Device(Action::Close))),
                open,
            ),
            640.0,
            dialog_ui::MAX_HEIGHT,
        )
    }
}

impl State {
    pub(super) fn replace_file_entries(
        &mut self,
        path: PathBuf,
        entries: Vec<crate::device_service::Entry>,
    ) {
        if self.directory != path {
            self.file_list.reset_view();
        }
        let focused_name = self
            .file_list
            .focused
            .get()
            .and_then(|index| self.entries.get(index))
            .map(|entry| entry.name.as_str());
        let mut focused = None;
        self.file_list.focus_stops.clear();
        for (index, entry) in entries.iter().enumerate() {
            if can_open_entry(entry) {
                self.file_list.focus_stops.push(index);
            }
            if focused_name == Some(entry.name.as_str()) {
                focused = Some(index);
            }
        }
        self.file_list.focused.set(focused);
        let max_offset = FILE_ROWS.content(entries.len()) - self.file_list.viewport();
        let offset = self.file_list.scroll.current().min(max_offset.max(0.0));
        self.file_list.scroll.scroll_to(offset);
        self.directory = path;
        self.entries = entries;
    }

    pub(super) fn jump_to_fragment(&mut self, fragment: &str) {
        let Some(coordinates) = fragment.strip_prefix('L') else {
            self.notice = Some(format!(
                "Opened file; this viewer cannot jump to heading #{fragment}"
            ));
            return;
        };
        let (line, column) = coordinates
            .split_once(':')
            .or_else(|| coordinates.split_once('C'))
            .unwrap_or((coordinates, "1"));
        let (Ok(line), Ok(column)) = (line.parse::<usize>(), column.parse::<usize>()) else {
            return;
        };
        let line = line
            .saturating_sub(1)
            .min(self.content.line_count().saturating_sub(1));
        // The native iced editor's cursor column is a UTF-8 byte index.
        let column = self.content.line(line).map_or(0, |text| {
            text.text
                .char_indices()
                .nth(column.saturating_sub(1))
                .map_or(text.text.len(), |(byte, _)| byte)
        });
        self.content.move_to(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
    }

    pub(in crate::app) fn set_devices(&mut self, devices: Vec<crate::device::Device>) {
        self.devices = std::iter::once("local".into())
            .chain(devices.iter().map(|device| device.name.clone()))
            .collect();
        self.device_hosts = devices
            .into_iter()
            .map(|device| (device.name, device.host))
            .collect();
    }

    /// The SSH host saved for device `name`; this computer has none.
    pub(in crate::app) fn host(&self, name: &str) -> Option<&str> {
        self.device_hosts.get(name).map(String::as_str)
    }

    /// Whether the open file is Markdown, which can be previewed.
    pub(super) fn markdown(&self) -> bool {
        self.file
            .as_deref()
            .is_some_and(|file| crate::editor::language::markdown_by_name(file) == Some(true))
    }

    /// Renders the preview again from the text, which was replaced.
    pub(super) fn refresh_preview(&mut self, theme: crate::settings::SyntaxTheme) {
        if self.preview.is_some() {
            self.preview = Some(Preview::of(&self.content.text(), theme));
        }
    }

    /// Highlights the preview's fences in `theme` from now on.
    pub(in crate::app) fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if let Some(preview) = &mut self.preview {
            preview.fences.sync(theme, [&preview.items]);
        }
    }

    pub(super) fn sync_content_dirty(&mut self) {
        #[cfg(test)]
        {
            self.dirty_recomputes += 1;
        }
        self.content_dirty = !content_matches_str(&self.content, &self.original);
    }

    pub(super) fn load_file_content(&mut self, text: String) {
        self.content = text_editor::Content::with_text(&text);
        self.original = text;
        self.content_dirty = false;
    }

    pub(super) fn clear_file_content(&mut self) {
        self.original.clear();
        self.content = text_editor::Content::new();
        self.content_dirty = false;
    }

    pub(super) fn discard_content_changes(&mut self) {
        self.content = text_editor::Content::with_text(&self.original);
        self.content_dirty = false;
    }

    pub(super) fn set_original(&mut self, original: String) {
        self.original = original;
        self.sync_content_dirty();
    }

    #[cfg(test)]
    pub(super) fn replace_content_text(&mut self, text: &str) {
        self.content = text_editor::Content::with_text(text);
        self.sync_content_dirty();
    }

    pub(in crate::app) fn dirty(&self) -> bool {
        self.file.is_some() && (self.unconfirmed_save.is_some() || self.content_dirty)
    }
    pub(in crate::app) fn busy(&self) -> bool {
        self.busy
    }

    /// Whether the open file's text is on its way to the device.
    pub(super) fn saving(&self) -> bool {
        self.busy && matches!(self.pending, Some(Operation::Write { .. }))
    }

    pub(super) fn can_browse(&self) -> bool {
        !self.path.is_empty() && (!self.busy || self.directory_read.is_some())
    }

    /// What the chooser says while the folder it was asked to open opens.
    pub(super) fn opening_caption(&self) -> Option<String> {
        let Some(Operation::Discover { path }) = self.pending.as_ref() else {
            return None;
        };
        if !self.choosing || !self.busy {
            return None;
        }
        let folder = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        Some(format!("Opening {folder}…"))
    }

    pub(super) fn queued_browse_caption(&self) -> Option<String> {
        let path = self.directory_read.as_ref()?.queued_browse.as_deref()?;
        let folder = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        Some(format!("Waiting to go to {folder}…"))
    }
    /// Whether it asks where to create a worktree, in place of anything
    /// else it would show.
    pub(in crate::app) fn asks_for_worktree(&self) -> bool {
        self.worktree_source.is_some()
    }

    /// A read can be abandoned; a write or Git change must be seen through.
    pub(in crate::app) fn can_close(&self) -> bool {
        !self.busy
            || self.image.is_some()
            || matches!(
                self.pending,
                Some(Operation::List { .. } | Operation::Read { .. } | Operation::Discover { .. })
            )
    }
}

/// Which window a device window opens as.
pub(super) enum Target {
    /// Another window, copying navigation from `source` on the same device.
    NewWindow { source: Option<String> },
    /// This window, on the other device, or its counterpart there.
    Switch(WindowOrigin),
}

/// What this window's counterparts on other devices are known by.
pub(super) fn window_origin() -> WindowOrigin {
    let slot = crate::instance::window_slot();
    let Some(device) = crate::device::selected() else {
        return WindowOrigin {
            name: slot.to_owned(),
            takes_place: true,
        };
    };
    let known = |found: std::io::Result<Option<String>>| {
        found
            .inspect_err(|error| tracing::warn!(%error, "could not read which window this is"))
            .ok()
            .flatten()
    };
    let placed = known(crate::device::placement::origin(&device.name, slot));
    WindowOrigin::of_device_window(slot, placed, || {
        known(crate::instance::window_beside(&device.name, slot))
    })
}

/// Opens the destination through the CLI. The source decides whether it can
/// close and commit the replacement's placement once the destination is ready.
pub(super) fn open_device_window(
    name: &str,
    target: Target,
) -> Result<Option<OpenedSwitch>, OpenFailure> {
    run_device_window(name, target, None)?.map_err(|output| diagnose_output(name, &output))
}

/// [`open_device_window`], only on the computer `expected` when one is given.
/// The inner error is what the CLI printed.
fn run_device_window(
    name: &str,
    target: Target,
    expected: Option<crate::device::DeviceId>,
) -> Result<Result<Option<OpenedSwitch>, String>, OpenFailure> {
    let expected = expected.map(|expected| expected.to_string());
    let mut open = vec![
        "--device",
        name,
        "ui",
        crate::instance::CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT,
    ];
    if let Some(expected) = expected.as_deref() {
        open.extend([crate::instance::EXPECT_DEVICE_ARGUMENT, expected]);
    }
    let (result, opened_switch) = match target {
        Target::Switch(origin) => {
            let (window, opened) = OpenedSwitch::target(name, origin);
            open.extend(["--window", &window]);
            (cli_json(&open), Some(opened))
        }
        Target::NewWindow { source } => {
            open.push("--new-window");
            if let Some(source) = source.as_deref() {
                open.extend(["--source", source]);
            }
            (cli_json(&open), None)
        }
    };
    let (opened, output) = result.map_err(|error| OpenFailure::Other(error.to_string()))?;
    Ok(if opened {
        Ok(opened_switch)
    } else {
        Err(output)
    })
}

fn diagnose_output(name: &str, output: &str) -> OpenFailure {
    diagnose(
        name,
        device_update_ui::error_message(output).as_deref(),
        device_update_ui::reachability(output),
    )
}

/// Opens this window's counterpart on device `name`, leaving this window
/// open, and answers with its slot. One already open is brought forward.
pub(in crate::app) fn open_counterpart(name: &str) -> Result<String, OpenFailure> {
    open_device_window(name, Target::Switch(window_origin()))?
        .map(|opened| opened.slot)
        .ok_or_else(|| OpenFailure::Other(format!("Could not find the window for {name}.")))
}

/// Checks that `computer`'s name still opens it, answering with the ID to
/// insist on, or else why not in a sentence. It reads the saved devices, so
/// call it off the UI thread.
pub(in crate::app) fn still_opens(
    computer: &crate::sidebar::ElsewhereComputer,
) -> Result<Option<crate::device::DeviceId>, String> {
    // No saved device can take this computer's own name.
    if computer.target == "local" {
        return Ok(None);
    }
    let shown = crate::device::registry()
        .remote_by_name(&computer.target)
        .and_then(crate::device::DeviceEndpoint::profile);
    crate::device::still_named(&computer.target, computer.device_id, shown)
        .map_err(|error| error.to_string())
}

/// [`open_counterpart`] on the computer a row is on, and on no other: a name
/// saved for another computer since the row was listed opens nothing.
pub(in crate::app) fn open_counterpart_of(
    computer: &crate::sidebar::ElsewhereComputer,
) -> Result<Counterpart, CounterpartFailure> {
    let name = &computer.target;
    if name == "local" {
        return open_counterpart(name)
            .map(|slot| Counterpart {
                slot,
                device_id: None,
            })
            .map_err(CounterpartFailure::Open);
    }
    let (opened, device_id) = open_on(
        || still_opens(computer),
        |expected| run_device_window(name, Target::Switch(window_origin()), expected),
        |output| diagnose_output(name, output),
    )?;
    let slot = opened.map(|opened| opened.slot).ok_or_else(|| {
        CounterpartFailure::Open(OpenFailure::Other(format!(
            "Could not find the window for {name}."
        )))
    })?;
    Ok(Counterpart { slot, device_id })
}

/// Opens with `open` while `still` answers that the name is the same
/// computer's, giving the ID to insist on, which it answers with too.
/// `diagnose` reaches the device by name and can lead to an offer to update
/// it, so the name is checked before it and again before its answer is used.
pub(super) fn open_on<T>(
    still: impl Fn() -> Result<Option<crate::device::DeviceId>, String>,
    open: impl FnOnce(Option<crate::device::DeviceId>) -> Result<Result<T, String>, OpenFailure>,
    diagnose: impl FnOnce(&str) -> OpenFailure,
) -> Result<(T, Option<crate::device::DeviceId>), CounterpartFailure> {
    let expected = still().map_err(CounterpartFailure::Moved)?;
    let output = match open(expected).map_err(CounterpartFailure::Open)? {
        Ok(opened) => return Ok((opened, expected)),
        Err(output) => output,
    };
    if let Some(reason) = other_computer(&output) {
        return Err(CounterpartFailure::Moved(reason));
    }
    still().map_err(CounterpartFailure::Moved)?;
    let failure = diagnose(&output);
    still().map_err(CounterpartFailure::Moved)?;
    Err(CounterpartFailure::Open(failure))
}

/// Why the CLI refused, when the device isn't the computer it was told to
/// expect.
fn other_computer(output: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    (value["error"]["kind"] == "other_computer")
        .then(|| device_update_ui::error_message(output))
        .flatten()
}

/// Why device `name` did not open, given the reason its window reported:
/// what it needs from this computer, when that is the cause. Opening a
/// device window, a switch and a window reopening on its device all ask this.
pub(in crate::app) fn diagnose(
    name: &str,
    reason: Option<&str>,
    reachability: Option<crate::device::Reachability>,
) -> OpenFailure {
    diagnose_with(name, reason, reachability, cli_json)
}

/// [`diagnose`], asking the CLI through `json`.
pub(super) fn diagnose_with(
    name: &str,
    reason: Option<&str>,
    reachability: Option<crate::device::Reachability>,
    json: impl Fn(&[&str]) -> std::io::Result<(bool, String)>,
) -> OpenFailure {
    let failed = || {
        reason.map_or_else(
            || format!("Could not connect to {name}. Check its SSH connection and cagents background service."),
            sentence,
        )
    };
    // Probing a device that could not answer repeats the same wait.
    if let Some(reason) = reason.filter(|reason| {
        reachability.is_some()
            || crate::device::Reachability::from_legacy_message(name, reason).is_some()
    }) {
        return OpenFailure::Other(reason.to_owned());
    }
    // The update's own inspection tells what the device lacks, a missing
    // install included, and what it would refuse.
    let check = json(&["device", "update", name, "--check"]);
    if let Ok((_, checked)) = &check
        && let Some(checked) = device_update_ui::checked(checked)
    {
        return match (checked.need, checked.note) {
            // One that is only behind works as it is, so that isn't why.
            (Some(need), _) if !matches!(need, device_update_ui::Need::Behind(_)) => {
                OpenFailure::Needs {
                    need,
                    blocked: None,
                }
            }
            // Compatible, so something else failed, such as an executable
            // SSH commands cannot find.
            (_, Some(note)) => OpenFailure::Other(format!("{} {note}", failed())),
            (_, None) => OpenFailure::Other(failed()),
        };
    }
    // It would not inspect, so it would not update either: say why, and,
    // when the device's daemon tells, which side is older.
    let refusal = check
        .ok()
        .and_then(|(_, output)| device_update_ui::error_message(&output))
        .map(|reason| sentence(&reason));
    let status = json(&["--device", name, "daemon", "status"])
        .map(|(_, output)| output)
        .unwrap_or_default();
    match device_update_ui::mismatch(&status) {
        Some(actual) => OpenFailure::Needs {
            need: device_update_ui::Need::of_protocol(actual),
            blocked: Some(refusal.unwrap_or_else(|| {
                format!("This computer cannot update {name}; update cagents there.")
            })),
        },
        None => OpenFailure::Other(failed()),
    }
}

/// Runs this computer's CLI with `--json`: whether it succeeded, and the
/// JSON result it printed.
pub(in crate::app) fn cli_json(arguments: &[&str]) -> std::io::Result<(bool, String)> {
    let executable = crate::companion::Product::Cli.beside_current()?;
    let output = crate::descriptor_limit::companion(executable)
        .arg("--json")
        .args(arguments)
        .env_remove(crate::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(crate::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .stdin(std::process::Stdio::null())
        .output()?;
    let success = output.status.success();
    Ok((
        success,
        json_result(success, &output.stdout, &output.stderr),
    ))
}

/// The CLI prints a success to stdout, but a failure's JSON to stderr, last,
/// after anything it logged on the way.
pub(super) fn json_result(success: bool, stdout: &[u8], stderr: &[u8]) -> String {
    if success {
        return String::from_utf8_lossy(stdout).into_owned();
    }
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .find(|line| line.starts_with('{'))
        .unwrap_or_default()
        .to_owned()
}

/// `reason`, a CLI message, as a sentence that starts with a capital.
pub(super) fn sentence(reason: &str) -> String {
    let mut characters = reason.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}
