use super::*;

/// The chords bound to each action.
///
/// A list rather than a single chord because an action can be reachable by
/// more than one gesture: column navigation answers to both a letter chord and
/// the arrow keys, and binding one must not cost the other. Every chord in the
/// table, across all actions, must be distinct, and a chord bound here is also
/// reserved - the workspace consumes it instead of forwarding it to the
/// process inside a card, except where the action's scope leaves it to a
/// focused terminal (see `workspace_widget::ShortcutScope`).
///
/// A focused terminal also keeps the default chords shells and terminal
/// programs use, such as `Ctrl+W`, unless
/// [`AppSettings::terminal_keeps_shell_keys`] is off; a chord someone chose
/// acts there as everywhere (see `workspace_widget::FocusedPane::Terminal`).
/// A default that changes
/// bumps [`SHORTCUT_DEFAULTS_REVISION`] and records the chords it
/// replaces in [`RETIRED_SHORTCUT_DEFAULTS`], so a file still holding them
/// moves to the new ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardShortcuts {
    pub new_terminal: Vec<String>,
    pub new_channel: Vec<String>,
    pub clone_pane: Vec<String>,
    pub close_focused_column: Vec<String>,
    pub search_projects: Vec<String>,
    pub find_in_pane: Vec<String>,
    pub previous_column: Vec<String>,
    pub next_column: Vec<String>,
    pub cycle_pane_width: Vec<String>,
    pub previous_workspace: Vec<String>,
    pub next_workspace: Vec<String>,
    /// Flips the viewed mark on the file a review pane shows.
    pub review_toggle_viewed: Vec<String>,
    pub review_next_file: Vec<String>,
    pub review_previous_file: Vec<String>,
    pub review_next_unviewed: Vec<String>,
    pub review_next_change: Vec<String>,
    pub review_previous_change: Vec<String>,
    pub command_palette: Vec<String>,
    pub new_native_thread: Vec<String>,
    pub chat_permissions: Vec<String>,
    pub chat_model: Vec<String>,
    pub chat_account: Vec<String>,
    pub toggle_inspector: Vec<String>,
    pub open_settings: Vec<String>,
    pub move_pane_left: Vec<String>,
    pub move_pane_right: Vec<String>,
    pub reopen_pane: Vec<String>,
    pub focus_pane_1: Vec<String>,
    pub focus_pane_2: Vec<String>,
    pub focus_pane_3: Vec<String>,
    pub focus_pane_4: Vec<String>,
    pub focus_pane_5: Vec<String>,
    pub focus_pane_6: Vec<String>,
    pub focus_pane_7: Vec<String>,
    pub focus_pane_8: Vec<String>,
    pub focus_pane_9: Vec<String>,
    pub toggle_projects: Vec<String>,
    pub rename_pane: Vec<String>,
    /// Opens the Candidates pane, as `open_candidates` does: the shortcut of
    /// the Worktrees view it replaced, which files still bind. Settings lists
    /// the two as one; see [`Self::as_listed`].
    pub open_worktrees: Vec<String>,
    /// Starts or stops dictating into a chat's composer; held, it dictates
    /// until it is let go.
    pub dictate: Vec<String>,
    /// Narrows the Projects sidebar to the projects needing attention, or
    /// shows them all again.
    pub filter_attention: Vec<String>,
    /// Opens a folder as a new project.
    pub open_project: Vec<String>,
    /// Shows or hides every project's checkouts in the sidebar. Unbound by
    /// default: it changes a lasting preference rather than the moment's
    /// view.
    pub toggle_checkouts: Vec<String>,
    /// Opens the palette on the saved commands, to run one. A focused
    /// terminal keeps it, as its shell's previous-history.
    pub run_command: Vec<String>,
    /// Gives the panes of the workspace equal widths, as many side by side
    /// as fit at a readable width, up to `panes_side_by_side`.
    pub fit_panes: Vec<String>,
    /// Opens or closes the inspector of every pane in the strip at once.
    pub toggle_all_inspectors: Vec<String>,
    /// Enters the workspace of slots, or leaves it, while the workspace
    /// experiment is on.
    pub toggle_workspace: Vec<String>,
    /// Puts the keyboard-focused channel or pane row, or else the focused
    /// pane, in slot 1 of the workspace while it shows.
    pub assign_slot_1: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 2.
    pub assign_slot_2: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 3.
    pub assign_slot_3: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 4.
    pub assign_slot_4: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 5.
    pub assign_slot_5: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 6.
    pub assign_slot_6: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 7.
    pub assign_slot_7: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 8.
    pub assign_slot_8: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 9.
    pub assign_slot_9: Vec<String>,
    /// Opens the Candidates pane.
    pub open_candidates: Vec<String>,
    /// Opens an editor pane on the worktree the sidebar shows. Unbound by
    /// default: the new-tab menu and the palette offer it, and a binding
    /// added now could take a chord someone's table already uses.
    pub new_editor: Vec<String>,
    /// Makes Tab and Shift+Tab move focus out of a file editor rather than
    /// indent, or indent again, as VS Code's Ctrl+M does. Its own default,
    /// since chat holds `Ctrl+M`.
    pub toggle_tab_focus: Vec<String>,
    /// Opens the next agent to look at: those waiting for the user come
    /// first, then those that failed, then those with something unread.
    pub next_decision: Vec<String>,
    /// Ends the focused chat, which closing its tab may not. Unbound until
    /// someone wants it.
    pub end_chat: Vec<String>,
    /// [`Self::next_decision`], going back.
    pub previous_decision: Vec<String>,
    /// Opens a new chat's message box over whatever the window shows, which
    /// stays as it is once the chat has started.
    pub quick_chat: Vec<String>,
    /// Returns the focused editor to the place before the last jump: a
    /// definition, a line gone to, or another file.
    pub go_back: Vec<String>,
    /// [`Self::go_back`], the other way.
    pub go_forward: Vec<String>,
    /// Asks for a line of the focused editor's file to go to.
    pub go_to_line: Vec<String>,
    /// Searches the text of the worktree's files. `Ctrl+Shift+F`, the usual
    /// chord for it, was already the project search's.
    pub search_files: Vec<String>,
    /// Opens the pull request after the open one, in the list it was opened from.
    pub review_next_pull_request: Vec<String>,
    pub review_previous_pull_request: Vec<String>,
}

impl Default for KeyboardShortcuts {
    fn default() -> Self {
        Self::for_platform(ShortcutPlatform::CURRENT)
    }
}

impl KeyboardShortcuts {
    /// The built-in table for `platform`.
    ///
    /// On macOS, Command is the application's own modifier: no terminal
    /// program receives it, and text fields use it only for well-known
    /// chords. Option composes characters on many layouts (`@`, `[`, `{` on
    /// German ones) and moves by word, and bare Control reaches a terminal as
    /// a control character, so the macOS table binds neither alone where the
    /// Linux one binds Alt. Tab is the exception: Option+Tab types nothing.
    pub fn for_platform(platform: ShortcutPlatform) -> Self {
        fn chords(chords: &[&str]) -> Vec<String> {
            chords.iter().map(|chord| (*chord).to_owned()).collect()
        }
        match platform {
            ShortcutPlatform::Linux => Self {
                new_terminal: chords(&["Ctrl+Shift+T"]),
                new_channel: chords(&["Ctrl+Shift+G"]),
                clone_pane: chords(&["Ctrl+Shift+D"]),
                // A focused terminal keeps `Ctrl+W`; the other closes it.
                close_focused_column: chords(&["Ctrl+W", "Ctrl+Shift+W"]),
                search_projects: chords(&["Ctrl+Shift+F"]),
                find_in_pane: chords(&["Ctrl+F"]),
                previous_column: chords(&["Alt+Q", "Ctrl+PageUp"]),
                next_column: chords(&["Alt+R", "Ctrl+PageDown"]),
                cycle_pane_width: chords(&["Alt+W"]),
                previous_workspace: chords(&["Alt+Shift+Tab", "Ctrl+Alt+PageUp"]),
                next_workspace: chords(&["Alt+Tab", "Ctrl+Alt+PageDown"]),
                review_toggle_viewed: chords(&["Alt+V"]),
                review_next_file: chords(&["Alt+Down"]),
                review_previous_file: chords(&["Alt+Up"]),
                review_next_unviewed: chords(&["Alt+Shift+Down"]),
                review_next_change: chords(&["Alt+J", "F7"]),
                review_previous_change: chords(&["Alt+K", "Shift+F7"]),
                command_palette: chords(&["Ctrl+Shift+P"]),
                new_native_thread: chords(&["Ctrl+T", "Ctrl+Shift+N"]),
                chat_permissions: chords(&["Ctrl+O"]),
                chat_model: chords(&["Ctrl+M"]),
                // `Ctrl+A` stays Select All; `Ctrl+E` acts only in a chat
                // pane, so a shell still gets its end of line.
                chat_account: chords(&["Ctrl+E"]),
                toggle_inspector: chords(&["Alt+I"]),
                open_settings: chords(&["Ctrl+Comma"]),
                move_pane_left: chords(&["Alt+Shift+Left"]),
                move_pane_right: chords(&["Alt+Shift+Right"]),
                reopen_pane: chords(&["Ctrl+Shift+Z"]),
                focus_pane_1: chords(&["Alt+1"]),
                focus_pane_2: chords(&["Alt+2"]),
                focus_pane_3: chords(&["Alt+3"]),
                focus_pane_4: chords(&["Alt+4"]),
                focus_pane_5: chords(&["Alt+5"]),
                focus_pane_6: chords(&["Alt+6"]),
                focus_pane_7: chords(&["Alt+7"]),
                focus_pane_8: chords(&["Alt+8"]),
                focus_pane_9: chords(&["Alt+9"]),
                toggle_projects: chords(&["Ctrl+Shift+B"]),
                rename_pane: chords(&["F2"]),
                open_worktrees: chords(&["Ctrl+Shift+E"]),
                dictate: chords(&["Ctrl+Shift+Space"]),
                // `Alt` letters are the workspace's own, as for the inspector.
                filter_attention: chords(&["Alt+A"]),
                // `Ctrl+O` is the chat's permissions and a shell's own, so
                // opening a project takes the `Ctrl+Shift` form the other
                // workspace commands use.
                open_project: chords(&["Ctrl+Shift+O"]),
                toggle_checkouts: Vec::new(),
                run_command: chords(&["Ctrl+P"]),
                // Beside `Alt+W`, which cycles one pane's width.
                fit_panes: chords(&["Alt+Shift+W"]),
                toggle_all_inspectors: chords(&["Alt+Shift+I"]),
                toggle_workspace: chords(&["Alt+Shift+S"]),
                assign_slot_1: chords(&["Alt+Shift+1"]),
                assign_slot_2: chords(&["Alt+Shift+2"]),
                assign_slot_3: chords(&["Alt+Shift+3"]),
                assign_slot_4: chords(&["Alt+Shift+4"]),
                assign_slot_5: chords(&["Alt+Shift+5"]),
                assign_slot_6: chords(&["Alt+Shift+6"]),
                assign_slot_7: chords(&["Alt+Shift+7"]),
                assign_slot_8: chords(&["Alt+Shift+8"]),
                assign_slot_9: chords(&["Alt+Shift+9"]),
                // Beside `Ctrl+Shift+E`, which opens Candidates too.
                open_candidates: chords(&["Ctrl+Shift+K"]),
                new_editor: Vec::new(),
                // VS Code's macOS chord: `Ctrl+M` picks the chat's model.
                toggle_tab_focus: chords(&["Ctrl+Shift+M"]),
                // Beside `Alt+A`, which lists what needs the user.
                next_decision: chords(&["Alt+Shift+A"]),
                end_chat: Vec::new(),
                previous_decision: chords(&["Alt+Shift+Z"]),
                quick_chat: chords(&["Ctrl+Shift+A"]),
                go_back: chords(&["Alt+Left"]),
                go_forward: chords(&["Alt+Right"]),
                go_to_line: chords(&["Ctrl+G"]),
                search_files: chords(&["Ctrl+Alt+F"]),
                review_next_pull_request: chords(&["Alt+PageDown"]),
                review_previous_pull_request: chords(&["Alt+PageUp"]),
            },
            ShortcutPlatform::MacOs => Self {
                new_terminal: chords(&["Cmd+Shift+T"]),
                new_channel: chords(&["Cmd+Shift+G"]),
                clone_pane: chords(&["Cmd+Shift+D"]),
                close_focused_column: chords(&["Cmd+W"]),
                search_projects: chords(&["Cmd+Shift+F"]),
                find_in_pane: chords(&["Cmd+F"]),
                previous_column: chords(&["Cmd+Option+Left"]),
                next_column: chords(&["Cmd+Option+Right"]),
                cycle_pane_width: chords(&["Cmd+Option+R"]),
                previous_workspace: chords(&["Option+Shift+Tab", "Cmd+Option+PageUp"]),
                next_workspace: chords(&["Option+Tab", "Cmd+Option+PageDown"]),
                review_toggle_viewed: chords(&["Cmd+Option+V"]),
                review_next_file: chords(&["Cmd+Option+Down"]),
                review_previous_file: chords(&["Cmd+Option+Up"]),
                review_next_unviewed: chords(&["Cmd+Option+Shift+Down"]),
                review_next_change: chords(&["Cmd+Option+J", "F7"]),
                review_previous_change: chords(&["Cmd+Option+K", "Shift+F7"]),
                command_palette: chords(&["Cmd+Shift+P"]),
                new_native_thread: chords(&["Cmd+T", "Cmd+Shift+N"]),
                // Command+M minimizes the window and Command+O opens; Shift
                // keeps the pickers off both.
                chat_permissions: chords(&["Cmd+Shift+O"]),
                chat_model: chords(&["Cmd+Shift+M"]),
                // Command+A stays Select All, as on Linux.
                chat_account: chords(&["Cmd+E"]),
                toggle_inspector: chords(&["Cmd+Option+I"]),
                open_settings: chords(&["Cmd+Comma"]),
                move_pane_left: chords(&["Cmd+Option+Shift+Left"]),
                move_pane_right: chords(&["Cmd+Option+Shift+Right"]),
                reopen_pane: chords(&["Cmd+Shift+Z"]),
                focus_pane_1: chords(&["Cmd+1"]),
                focus_pane_2: chords(&["Cmd+2"]),
                focus_pane_3: chords(&["Cmd+3"]),
                focus_pane_4: chords(&["Cmd+4"]),
                focus_pane_5: chords(&["Cmd+5"]),
                focus_pane_6: chords(&["Cmd+6"]),
                focus_pane_7: chords(&["Cmd+7"]),
                focus_pane_8: chords(&["Cmd+8"]),
                focus_pane_9: chords(&["Cmd+9"]),
                toggle_projects: chords(&["Cmd+Shift+B"]),
                rename_pane: chords(&["F2"]),
                open_worktrees: chords(&["Cmd+Shift+E"]),
                dictate: chords(&["Cmd+Shift+Space"]),
                filter_attention: chords(&["Cmd+Option+A"]),
                // Command+O is the platform's Open.
                open_project: chords(&["Cmd+O"]),
                toggle_checkouts: Vec::new(),
                run_command: chords(&["Cmd+P"]),
                // Beside `Cmd+Option+R`, which cycles one pane's width.
                fit_panes: chords(&["Cmd+Option+Shift+R"]),
                toggle_all_inspectors: chords(&["Cmd+Option+Shift+I"]),
                toggle_workspace: chords(&["Cmd+Option+Shift+S"]),
                assign_slot_1: chords(&["Cmd+Option+1"]),
                assign_slot_2: chords(&["Cmd+Option+2"]),
                assign_slot_3: chords(&["Cmd+Option+3"]),
                assign_slot_4: chords(&["Cmd+Option+4"]),
                assign_slot_5: chords(&["Cmd+Option+5"]),
                assign_slot_6: chords(&["Cmd+Option+6"]),
                assign_slot_7: chords(&["Cmd+Option+7"]),
                assign_slot_8: chords(&["Cmd+Option+8"]),
                assign_slot_9: chords(&["Cmd+Option+9"]),
                open_candidates: chords(&["Cmd+Shift+K"]),
                new_editor: Vec::new(),
                // `Cmd+M` minimizes and `Cmd+Shift+M` picks the chat's
                // model. VS Code's `Ctrl+Shift+M` would be the only chord
                // here without Command, which Control alone gives a
                // terminal.
                toggle_tab_focus: chords(&["Cmd+Ctrl+M"]),
                next_decision: chords(&["Cmd+Option+Shift+A"]),
                end_chat: Vec::new(),
                previous_decision: chords(&["Cmd+Option+Shift+Z"]),
                quick_chat: chords(&["Cmd+Shift+A"]),
                // Xcode's chords: Option+Left moves by word in the text.
                go_back: chords(&["Cmd+Ctrl+Left"]),
                go_forward: chords(&["Cmd+Ctrl+Right"]),
                go_to_line: chords(&["Cmd+L"]),
                search_files: chords(&["Cmd+Option+F"]),
                review_next_pull_request: chords(&["Cmd+Option+Shift+PageDown"]),
                review_previous_pull_request: chords(&["Cmd+Option+Shift+PageUp"]),
            },
        }
    }
}

/// The platform whose shortcut conventions a table follows. Both tables are
/// available everywhere, so either can be checked on any build host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutPlatform {
    Linux,
    MacOs,
}

impl ShortcutPlatform {
    /// The platform this build runs on.
    pub const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Linux
    };

    /// The chords native surfaces handle themselves on this platform.
    pub const fn fixed_shortcuts(self) -> &'static [FixedShortcut] {
        match self {
            Self::Linux => LINUX_FIXED_SHORTCUTS,
            Self::MacOs => MACOS_FIXED_SHORTCUTS,
        }
    }

    /// Chords the system or the application menu takes before the window
    /// sees them, with why a binding to one could never run.
    pub(super) const fn system_chords(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Linux => &[],
            Self::MacOs => MACOS_SYSTEM_CHORDS,
        }
    }
}

/// The app menu's and Window menu's key equivalents, and the system-wide
/// chords macOS sets by default. Each would be taken before the window saw it.
pub(super) const MACOS_SYSTEM_CHORDS: &[(&str, &str)] = &[
    ("Cmd+Q", "Cmd+Q quits cagents"),
    ("Cmd+H", "Cmd+H hides cagents"),
    ("Cmd+Option+H", "Cmd+Option+H hides other applications"),
    ("Cmd+M", "Cmd+M minimizes the window"),
    ("Cmd+Ctrl+F", "Cmd+Ctrl+F enters full screen"),
    ("Cmd+Tab", "Cmd+Tab switches applications"),
    ("Cmd+Shift+Tab", "Cmd+Shift+Tab switches applications"),
    ("Cmd+Space", "Cmd+Space opens Spotlight"),
    ("Cmd+Option+Space", "Cmd+Option+Space opens a Finder search"),
    (
        "Cmd+Ctrl+Space",
        "Cmd+Ctrl+Space opens the character viewer",
    ),
    ("Cmd+Ctrl+Q", "Cmd+Ctrl+Q locks the screen"),
    ("Cmd+Shift+Q", "Cmd+Shift+Q logs out"),
    ("Cmd+Option+Shift+Q", "Cmd+Option+Shift+Q logs out"),
    ("Cmd+Option+D", "Cmd+Option+D shows and hides the Dock"),
    ("Ctrl+Up", "Ctrl+Up opens Mission Control"),
    ("Ctrl+Down", "Ctrl+Down shows the application's windows"),
    ("Ctrl+Left", "Ctrl+Left moves to the previous space"),
    ("Ctrl+Right", "Ctrl+Right moves to the next space"),
    ("Ctrl+Space", "Ctrl+Space switches the input source"),
    (
        "Ctrl+Option+Space",
        "Ctrl+Option+Space switches the input source",
    ),
    ("Cmd+Shift+3", "Cmd+Shift+3 takes a screenshot"),
    ("Cmd+Shift+4", "Cmd+Shift+4 takes a screenshot"),
    ("Cmd+Shift+5", "Cmd+Shift+5 takes a screenshot"),
];

/// Whether held modifiers are this platform's primary shortcut modifier,
/// with or without Shift: Command on macOS and Control elsewhere, the key
/// iced's `Modifiers::command()` names, held without Alt or the other of the
/// two.
pub const fn primary_alone(control: bool, alt: bool, logo: bool) -> bool {
    !alt && match ShortcutPlatform::CURRENT {
        ShortcutPlatform::Linux => control && !logo,
        ShortcutPlatform::MacOs => logo && !control,
    }
}

/// How a chord spells each modifier, in the order a chord writes them. The
/// recorder writes these names and shortcut search reads them, so a recorded
/// chord and a typed one compare equal. Every name parses on every platform.
#[derive(Debug, Clone, Copy)]
pub struct ModifierNames {
    pub control: &'static str,
    pub alt: &'static str,
    pub logo: &'static str,
    pub shift: &'static str,
    /// The application's own modifier: Ctrl on Linux, Cmd on macOS.
    pub primary: &'static str,
    /// Whether the logo key leads, as Command does on macOS.
    logo_first: bool,
}

impl ModifierNames {
    pub const LINUX: Self = Self {
        control: "Ctrl",
        alt: "Alt",
        logo: "Super",
        shift: "Shift",
        primary: "Ctrl",
        logo_first: false,
    };
    pub const MACOS: Self = Self {
        control: "Ctrl",
        alt: "Option",
        logo: "Cmd",
        shift: "Shift",
        primary: "Cmd",
        logo_first: true,
    };
    pub const CURRENT: Self = match ShortcutPlatform::CURRENT {
        ShortcutPlatform::Linux => Self::LINUX,
        ShortcutPlatform::MacOs => Self::MACOS,
    };

    /// The names of the held modifiers, in chord order.
    pub fn held(
        self,
        control: bool,
        alt: bool,
        logo: bool,
        shift: bool,
    ) -> impl Iterator<Item = &'static str> {
        let logo = (logo, self.logo);
        let (first, last) = if self.logo_first {
            (Some(logo), None)
        } else {
            (None, Some(logo))
        };
        first
            .into_iter()
            .chain([(control, self.control), (alt, self.alt)])
            .chain(last)
            .chain([(shift, self.shift)])
            .filter_map(|(held, name)| held.then_some(name))
    }
}

/// Separates chords in the one-line form the settings pane edits.
pub const CHORD_SEPARATOR: &str = ", ";

impl KeyboardShortcuts {
    pub fn action_names() -> &'static [&'static str] {
        &SHORTCUT_ACTIONS
    }

    /// The table as Settings lists it: the chords of `open_worktrees`, which
    /// shows Candidates too, after those of `open_candidates`, as one list.
    /// The file keeps the two apart, as versions that know both read and
    /// check them.
    pub fn as_listed(&self) -> Self {
        let mut listed = self.clone();
        listed.open_candidates.append(&mut listed.open_worktrees);
        listed
    }

    /// Binds the action at `index` as Settings lists it. Of the chords for
    /// Candidates, those `open_worktrees` has, or has by default, stay there.
    pub fn set_listed(&mut self, index: usize, chords: Vec<String>) {
        if SHORTCUT_ACTIONS[index] != "open_candidates" {
            self.set_action(index, chords);
            return;
        }
        let parsed = |chords: &[String]| -> Vec<ShortcutBinding> {
            chords
                .iter()
                .filter_map(|chord| parse_shortcut(chord).ok())
                .collect()
        };
        let mut theirs = parsed(&self.open_worktrees);
        theirs.extend(parsed(&Self::default().open_worktrees));
        self.open_worktrees.clear();
        self.open_candidates.clear();
        for chord in chords {
            // One listed twice stays twice in the table, which refuses it.
            let stays = parse_shortcut(&chord).is_ok_and(|binding| {
                theirs.contains(&binding) && !parsed(&self.open_worktrees).contains(&binding)
            });
            if stays {
                self.open_worktrees.push(chord);
            } else {
                self.open_candidates.push(chord);
            }
        }
    }

    /// Every action's chord list, in the order the dialog presents them.
    pub fn actions(&self) -> [&Vec<String>; 69] {
        [
            &self.new_terminal,
            &self.new_channel,
            &self.clone_pane,
            &self.close_focused_column,
            &self.search_projects,
            &self.find_in_pane,
            &self.previous_column,
            &self.next_column,
            &self.cycle_pane_width,
            &self.previous_workspace,
            &self.next_workspace,
            &self.review_toggle_viewed,
            &self.review_next_file,
            &self.review_previous_file,
            &self.review_next_unviewed,
            &self.review_next_change,
            &self.review_previous_change,
            &self.command_palette,
            &self.new_native_thread,
            &self.chat_permissions,
            &self.chat_model,
            &self.chat_account,
            &self.toggle_inspector,
            &self.open_settings,
            &self.move_pane_left,
            &self.move_pane_right,
            &self.reopen_pane,
            &self.focus_pane_1,
            &self.focus_pane_2,
            &self.focus_pane_3,
            &self.focus_pane_4,
            &self.focus_pane_5,
            &self.focus_pane_6,
            &self.focus_pane_7,
            &self.focus_pane_8,
            &self.focus_pane_9,
            &self.toggle_projects,
            &self.rename_pane,
            &self.open_worktrees,
            &self.dictate,
            &self.filter_attention,
            &self.open_project,
            &self.toggle_checkouts,
            &self.run_command,
            &self.fit_panes,
            &self.toggle_all_inspectors,
            &self.toggle_workspace,
            &self.assign_slot_1,
            &self.assign_slot_2,
            &self.assign_slot_3,
            &self.assign_slot_4,
            &self.assign_slot_5,
            &self.assign_slot_6,
            &self.assign_slot_7,
            &self.assign_slot_8,
            &self.assign_slot_9,
            &self.open_candidates,
            &self.new_editor,
            &self.toggle_tab_focus,
            &self.next_decision,
            &self.end_chat,
            &self.previous_decision,
            &self.quick_chat,
            &self.go_back,
            &self.go_forward,
            &self.go_to_line,
            &self.search_files,
            &self.review_next_pull_request,
            &self.review_previous_pull_request,
        ]
    }

    /// Replaces one registered action's chords; call the full validator before saving.
    pub fn set_action(&mut self, index: usize, chords: Vec<String>) {
        match index {
            0 => self.new_terminal = chords,
            1 => self.new_channel = chords,
            2 => self.clone_pane = chords,
            3 => self.close_focused_column = chords,
            4 => self.search_projects = chords,
            5 => self.find_in_pane = chords,
            6 => self.previous_column = chords,
            7 => self.next_column = chords,
            8 => self.cycle_pane_width = chords,
            9 => self.previous_workspace = chords,
            10 => self.next_workspace = chords,
            11 => self.review_toggle_viewed = chords,
            12 => self.review_next_file = chords,
            13 => self.review_previous_file = chords,
            14 => self.review_next_unviewed = chords,
            15 => self.review_next_change = chords,
            16 => self.review_previous_change = chords,
            17 => self.command_palette = chords,
            18 => self.new_native_thread = chords,
            19 => self.chat_permissions = chords,
            20 => self.chat_model = chords,
            21 => self.chat_account = chords,
            22 => self.toggle_inspector = chords,
            23 => self.open_settings = chords,
            24 => self.move_pane_left = chords,
            25 => self.move_pane_right = chords,
            26 => self.reopen_pane = chords,
            27 => self.focus_pane_1 = chords,
            28 => self.focus_pane_2 = chords,
            29 => self.focus_pane_3 = chords,
            30 => self.focus_pane_4 = chords,
            31 => self.focus_pane_5 = chords,
            32 => self.focus_pane_6 = chords,
            33 => self.focus_pane_7 = chords,
            34 => self.focus_pane_8 = chords,
            35 => self.focus_pane_9 = chords,
            36 => self.toggle_projects = chords,
            37 => self.rename_pane = chords,
            38 => self.open_worktrees = chords,
            39 => self.dictate = chords,
            40 => self.filter_attention = chords,
            41 => self.open_project = chords,
            42 => self.toggle_checkouts = chords,
            43 => self.run_command = chords,
            44 => self.fit_panes = chords,
            45 => self.toggle_all_inspectors = chords,
            46 => self.toggle_workspace = chords,
            47 => self.assign_slot_1 = chords,
            48 => self.assign_slot_2 = chords,
            49 => self.assign_slot_3 = chords,
            50 => self.assign_slot_4 = chords,
            51 => self.assign_slot_5 = chords,
            52 => self.assign_slot_6 = chords,
            53 => self.assign_slot_7 = chords,
            54 => self.assign_slot_8 = chords,
            55 => self.assign_slot_9 = chords,
            56 => self.open_candidates = chords,
            57 => self.new_editor = chords,
            58 => self.toggle_tab_focus = chords,
            59 => self.next_decision = chords,
            60 => self.end_chat = chords,
            61 => self.previous_decision = chords,
            62 => self.quick_chat = chords,
            63 => self.go_back = chords,
            64 => self.go_forward = chords,
            65 => self.go_to_line = chords,
            66 => self.search_files = chords,
            67 => self.review_next_pull_request = chords,
            68 => self.review_previous_pull_request = chords,
            _ => panic!("unknown shortcut action"),
        }
    }

    pub(super) fn yield_conflicts_to(&mut self, preferred: &KeyboardShortcuts) {
        while let Some(ShortcutFault {
            action,
            conflicts_with: Some(owner),
            ..
        }) = self.fault()
        {
            let mut changed = false;
            for index in [action, owner] {
                if self.actions()[index] != preferred.actions()[index] {
                    self.set_action(index, preferred.actions()[index].clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            // Each continuing pass makes at least one more action equal to
            // preferred and never changes it again, so the loop terminates.
        }
    }

    pub(super) fn validate(&self) -> Result<(), SettingsError> {
        self.fault().map_or(Ok(()), |fault| Err(fault.error))
    }

    /// Drops the chords of the action at `index` that another action holds,
    /// so an action the person cannot see never refuses them a chord.
    pub(super) fn yield_chords_of(&mut self, index: usize) {
        let held = self.held_by_others(index);
        let mut chords = self.actions()[index].clone();
        chords
            .retain(|chord| parse_shortcut(chord).map_or(true, |binding| !held.contains(&binding)));
        if chords != *self.actions()[index] {
            self.set_action(index, chords);
        }
    }

    /// Binds the action at `index` to its default chords that no other
    /// action holds.
    pub(super) fn restore_default_where_free(&mut self, index: usize) {
        let held = self.held_by_others(index);
        let chords = Self::default().actions()[index]
            .iter()
            .filter(|chord| parse_shortcut(chord).is_ok_and(|binding| !held.contains(&binding)))
            .cloned()
            .collect();
        self.set_action(index, chords);
    }

    /// The chords every action but the one at `index` holds.
    fn held_by_others(&self, index: usize) -> Vec<ShortcutBinding> {
        self.actions()
            .into_iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .flat_map(|(_, chords)| chords.iter())
            .filter_map(|chord| parse_shortcut(chord).ok())
            .collect()
    }

    /// The first action this table cannot bind, and why: by index into
    /// `actions()`, and for a conflict, the earlier action whose chord it
    /// repeats.
    pub fn fault(&self) -> Option<ShortcutFault> {
        self.fault_on(ShortcutPlatform::CURRENT)
    }

    pub(super) fn fault_on(&self, platform: ShortcutPlatform) -> Option<ShortcutFault> {
        let mut parsed: Vec<(ShortcutBinding, usize)> = Vec::new();
        for (index, chords) in self.actions().into_iter().enumerate() {
            let fault = |error, conflicts_with| {
                Some(ShortcutFault {
                    action: index,
                    conflicts_with,
                    error: SettingsError::InvalidShortcut(error),
                })
            };
            if chords.is_empty() && !INTRODUCED_SHORTCUT_ACTIONS.contains(&SHORTCUT_ACTIONS[index])
            {
                // Newly introduced actions may remain unbound so migration
                // never steals a user's existing custom chord.
                return fault("every keyboard shortcut needs at least one chord", None);
            }
            for chord in chords {
                let binding = match parse_shortcut(chord) {
                    Ok(binding) => binding,
                    Err(error) => return fault(error, None),
                };
                if let Some(message) = shortcut_chord_refusal_on(binding, platform) {
                    return fault(message, None);
                }
                if let Some(&(_, owner)) = parsed.iter().find(|(other, _)| *other == binding) {
                    return fault("keyboard shortcuts must not conflict", Some(owner));
                }
                parsed.push((binding, index));
            }
        }
        None
    }
}

/// The serialized name of each action, in `KeyboardShortcuts::actions` order.
pub(super) const SHORTCUT_ACTIONS: [&str; 69] = [
    "new_terminal",
    "new_channel",
    "clone_pane",
    "close_focused_column",
    "search_projects",
    "find_in_pane",
    "previous_column",
    "next_column",
    "cycle_pane_width",
    "previous_workspace",
    "next_workspace",
    "review_toggle_viewed",
    "review_next_file",
    "review_previous_file",
    "review_next_unviewed",
    "review_next_change",
    "review_previous_change",
    "command_palette",
    "new_native_thread",
    "chat_permissions",
    "chat_model",
    "chat_account",
    "toggle_inspector",
    "open_settings",
    "move_pane_left",
    "move_pane_right",
    "reopen_pane",
    "focus_pane_1",
    "focus_pane_2",
    "focus_pane_3",
    "focus_pane_4",
    "focus_pane_5",
    "focus_pane_6",
    "focus_pane_7",
    "focus_pane_8",
    "focus_pane_9",
    "toggle_projects",
    "rename_pane",
    "open_worktrees",
    "dictate",
    "filter_attention",
    "open_project",
    "toggle_checkouts",
    "run_command",
    "fit_panes",
    "toggle_all_inspectors",
    "toggle_workspace",
    "assign_slot_1",
    "assign_slot_2",
    "assign_slot_3",
    "assign_slot_4",
    "assign_slot_5",
    "assign_slot_6",
    "assign_slot_7",
    "assign_slot_8",
    "assign_slot_9",
    "open_candidates",
    "new_editor",
    "toggle_tab_focus",
    "next_decision",
    "end_chat",
    "previous_decision",
    "quick_chat",
    "go_back",
    "go_forward",
    "go_to_line",
    "search_files",
    "review_next_pull_request",
    "review_previous_pull_request",
];

/// Whether a window offers the shortcut action at `index` in
/// `KeyboardShortcuts::actions`, given which experiments are on: not one whose
/// experiment is off. One it does not offer is hidden in Settings, does
/// nothing when pressed, and yields its chords to any action the person binds
/// them to.
pub fn offers_shortcut_action(index: usize, experiment: impl Fn(Experiment) -> bool) -> bool {
    Experiment::of_shortcut_action(index).is_none_or(experiment)
}

/// An action a shortcut table cannot bind.
#[derive(Debug)]
pub struct ShortcutFault {
    pub action: usize,
    pub conflicts_with: Option<usize>,
    pub error: SettingsError,
}

/// A chord handled directly by a native surface rather than the action table.
#[derive(Debug, Clone, Copy)]
pub struct FixedShortcut {
    pub label: &'static str,
    pub chords: &'static [&'static str],
    pub scope: &'static str,
    pub refusal: &'static str,
    /// Native font zoom also accepts logical keypad keys. Its filter uses the
    /// same handler instead of the configurable number-row binding policy.
    pub font_zoom_delta: Option<i8>,
}

/// The chords native surfaces handle on this build's platform.
pub const FIXED_SHORTCUTS: &[FixedShortcut] = ShortcutPlatform::CURRENT.fixed_shortcuts();

pub(super) const LINUX_FIXED_SHORTCUTS: &[FixedShortcut] = &[
    FixedShortcut {
        label: "Cycle recent panes",
        chords: &["Ctrl+Tab", "Ctrl+Shift+Tab"],
        scope: "Navigation",
        refusal: "This chord is reserved for Cycle recent panes",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Answer a request from the message box",
        chords: &["Shift+Tab"],
        scope: "Chat",
        refusal: "This chord is reserved for Answer a request from the message box",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Increase font size",
        chords: &["Ctrl+=", "Ctrl+Plus", "Ctrl+Shift+=", "Ctrl+Shift+Plus"],
        scope: "Editor",
        refusal: "This chord is reserved for Increase font size",
        font_zoom_delta: Some(1),
    },
    FixedShortcut {
        label: "Decrease font size",
        chords: &["Ctrl+-"],
        scope: "Editor",
        refusal: "This chord is reserved for Decrease font size",
        font_zoom_delta: Some(-1),
    },
    FixedShortcut {
        label: "Reset font size",
        chords: &["Ctrl+0"],
        scope: "Editor",
        refusal: "This chord is reserved for Reset font size",
        font_zoom_delta: Some(0),
    },
    FixedShortcut {
        label: "Save file",
        chords: &["Ctrl+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Save file",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Stage / unstage the open file",
        chords: &["Ctrl+Shift+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Stage / unstage the open file",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Copy terminal selection",
        chords: &["Ctrl+Shift+C"],
        scope: "Panes",
        refusal: "This chord is reserved for Copy terminal selection",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Paste into terminal",
        chords: &["Ctrl+Shift+V"],
        scope: "Panes",
        refusal: "This chord is reserved for Paste into terminal",
        font_zoom_delta: None,
    },
];

/// macOS keeps Control+Tab for recent panes, as its tabbed apps do, and moves
/// the rest to Command. A terminal copies and pastes with Command+C and
/// Command+V, leaving every Control chord to the program inside it.
pub(super) const MACOS_FIXED_SHORTCUTS: &[FixedShortcut] = &[
    FixedShortcut {
        label: "Cycle recent panes",
        chords: &["Ctrl+Tab", "Ctrl+Shift+Tab"],
        scope: "Navigation",
        refusal: "This chord is reserved for Cycle recent panes",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Answer a request from the message box",
        chords: &["Shift+Tab"],
        scope: "Chat",
        refusal: "This chord is reserved for Answer a request from the message box",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Increase font size",
        chords: &["Cmd+=", "Cmd+Plus", "Cmd+Shift+=", "Cmd+Shift+Plus"],
        scope: "Editor",
        refusal: "This chord is reserved for Increase font size",
        font_zoom_delta: Some(1),
    },
    FixedShortcut {
        label: "Decrease font size",
        chords: &["Cmd+-"],
        scope: "Editor",
        refusal: "This chord is reserved for Decrease font size",
        font_zoom_delta: Some(-1),
    },
    FixedShortcut {
        label: "Reset font size",
        chords: &["Cmd+0"],
        scope: "Editor",
        refusal: "This chord is reserved for Reset font size",
        font_zoom_delta: Some(0),
    },
    FixedShortcut {
        label: "Save file",
        chords: &["Cmd+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Save file",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Stage / unstage the open file",
        chords: &["Cmd+Shift+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Stage / unstage the open file",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Copy terminal selection",
        chords: &["Cmd+C"],
        scope: "Panes",
        refusal: "This chord is reserved for Copy terminal selection",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Paste into terminal",
        chords: &["Cmd+V"],
        scope: "Panes",
        refusal: "This chord is reserved for Paste into terminal",
        font_zoom_delta: None,
    },
];

/// The same refusal is used by the recorder, typed edits and file validation.
pub fn shortcut_chord_refusal(binding: ShortcutBinding) -> Option<&'static str> {
    shortcut_chord_refusal_on(binding, ShortcutPlatform::CURRENT)
}

pub(super) fn shortcut_chord_refusal_on(
    binding: ShortcutBinding,
    platform: ShortcutPlatform,
) -> Option<&'static str> {
    if let Some(reason) = withheld_from_the_card(binding) {
        return Some(reason);
    }
    if let Some((_, reason)) = platform
        .system_chords()
        .iter()
        .find(|(chord, _)| parse_shortcut(chord).is_ok_and(|system| system == binding))
    {
        return Some(reason);
    }
    platform
        .fixed_shortcuts()
        .iter()
        .find(|fixed| {
            fixed
                .chords
                .iter()
                .any(|chord| parse_shortcut(chord).is_ok_and(|fixed| fixed == binding))
        })
        .map(|fixed| fixed.refusal)
}

/// Legacy actions that must retain a route back to the workspace.
pub fn shortcut_required(index: usize) -> bool {
    !INTRODUCED_SHORTCUT_ACTIONS.contains(&SHORTCUT_ACTIONS[index])
}

/// Why a chord must not be bound, or `None` when binding it is safe.
///
/// A bound chord is also a reserved one: the card widget captures it and never
/// forwards it to the process inside the card. That is the point for
/// `Ctrl+Shift+W`, but the control characters that carry a signal or end
/// input are how a user stops a runaway program, and a card that swallows
/// them offers no clue that it is doing so.
pub(super) fn withheld_from_the_card(binding: ShortcutBinding) -> Option<&'static str> {
    if !binding.control || binding.alt || binding.shift || binding.logo {
        // Only the bare `Ctrl` chord reaches a child as a control character.
        // `Ctrl+Shift+C` is the conventional copy gesture and sends nothing,
        // and adding Alt or Super makes it an escape sequence instead.
        return None;
    }
    match binding.key {
        ShortcutKey::Character('c') => Some("Ctrl+C interrupts the program in a card"),
        ShortcutKey::Character('d') => Some("Ctrl+D ends input to the program in a card"),
        ShortcutKey::Character('z') => Some("Ctrl+Z suspends the program in a card"),
        ShortcutKey::Character('s') | ShortcutKey::Character('q') => {
            Some("Ctrl+S and Ctrl+Q control the flow of output in a card")
        }
        _ => None,
    }
}

/// Renders a chord list as the single line the settings pane edits.
pub fn format_chords(chords: &[String]) -> String {
    chords.join(CHORD_SEPARATOR)
}

/// Reads back the line `format_chords` writes.
///
/// Empty entries are dropped rather than kept as blanks, so a trailing
/// separator left mid-edit does not read as an unparsable chord; a line with no
/// chord at all is rejected by [`KeyboardShortcuts::validate`].
pub fn parse_chords(raw: &str) -> Vec<String> {
    let mut chords = Vec::new();
    let mut start = 0;
    for (index, ch) in raw.char_indices() {
        if ch == ',' && !raw[..index].ends_with('+') {
            let chord = raw[start..index].trim();
            if !chord.is_empty() {
                chords.push(chord.to_owned());
            }
            start = index + 1;
        }
    }
    let chord = raw[start..].trim();
    if !chord.is_empty() {
        chords.push(chord.to_owned());
    }
    chords
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub key: ShortcutKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutKey {
    Character(char),
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Tab,
    Space,
    PageUp,
    PageDown,
    Function(u8),
}

pub fn parse_shortcut(raw: &str) -> Result<ShortcutBinding, &'static str> {
    let (chord, key) = lex_chord(raw, true)?;
    let key = match key {
        Some(ShownKey::Bound(key)) => Some(key),
        Some(_) => return Err(UNBINDABLE_KEY),
        None => None,
    };
    if !(chord.control || chord.alt || chord.logo) && !matches!(key, Some(ShortcutKey::Function(_)))
    {
        return Err(if cfg!(target_os = "macos") {
            "keyboard shortcut must include Cmd, Ctrl, or Option"
        } else {
            "keyboard shortcut must include Ctrl, Alt, or Super"
        });
    }
    Ok(ShortcutBinding {
        control: chord.control,
        alt: chord.alt,
        shift: chord.shift,
        logo: chord.logo,
        key: key.ok_or("keyboard shortcut must contain a key")?,
    })
}

pub(super) const UNBINDABLE_KEY: &str = "keyboard shortcut key must be a letter, digit, punctuation, arrow, Tab, Space, PageUp, PageDown, or F1-F12 (use Comma and Plus for separator keys)";

/// Reads a chord in the grammar shortcuts are written in, without asking
/// whether a binding could take it: `Shift+Enter` is a find field's chord,
/// though no action may be bound to it.
pub(super) fn parse_chord(raw: &str) -> Result<ShownChord, &'static str> {
    let (chord, key) = lex_chord(raw, false)?;
    Ok(ShownChord {
        key: key.ok_or("keyboard shortcut must contain a key")?,
        ..chord
    })
}

/// [`parse_chord`]'s modifiers, with its key where it names one; the chord
/// returned holds a placeholder key. With `bindable`, a key no binding takes
/// is refused where it is read, ahead of any later error in the chord.
pub(super) fn lex_chord(
    raw: &str,
    bindable: bool,
) -> Result<(ShownChord, Option<ShownKey>), &'static str> {
    let mut control = false;
    let mut alt = false;
    let mut shift = false;
    let mut logo = false;
    let mut key = None;
    for token in raw.trim().split('+').map(str::trim) {
        let modifier =
            if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
                Some(&mut control)
            } else if token.eq_ignore_ascii_case("alt")
                || token.eq_ignore_ascii_case("option")
                || token.eq_ignore_ascii_case("opt")
            {
                Some(&mut alt)
            } else if token.eq_ignore_ascii_case("shift") {
                Some(&mut shift)
            } else if ["super", "meta", "cmd", "command"]
                .iter()
                .any(|name| token.eq_ignore_ascii_case(name))
            {
                Some(&mut logo)
            } else {
                None
            };
        if let Some(held) = modifier {
            if std::mem::replace(held, true) {
                return Err("keyboard shortcut repeats a modifier");
            }
            continue;
        }
        if key.is_some() {
            return Err("keyboard shortcut must contain exactly one key");
        }
        key = match parse_key(token) {
            Some(ShownKey::Bound(key)) => Some(ShownKey::Bound(key)),
            Some(key) if !bindable => Some(key),
            _ => return Err(UNBINDABLE_KEY),
        };
    }
    let chord = ShownChord {
        control,
        alt,
        shift,
        logo,
        key: ShownKey::Escape,
    };
    Ok((chord, key))
}

/// One key of a chord by the name it is written with.
pub(super) fn parse_key(token: &str) -> Option<ShownKey> {
    let named = |name: &str| token.eq_ignore_ascii_case(name);
    let bound = if named("left") {
        ShortcutKey::ArrowLeft
    } else if named("right") {
        ShortcutKey::ArrowRight
    } else if named("up") {
        ShortcutKey::ArrowUp
    } else if named("down") {
        ShortcutKey::ArrowDown
    } else if named("tab") {
        ShortcutKey::Tab
    } else if named("space") {
        ShortcutKey::Space
    } else if named("pageup") {
        ShortcutKey::PageUp
    } else if named("pagedown") {
        ShortcutKey::PageDown
    } else if named("comma") {
        ShortcutKey::Character(',')
    } else if named("plus") {
        ShortcutKey::Character('+')
    } else if named("enter") || named("return") {
        return Some(ShownKey::Enter);
    } else if named("escape") || named("esc") {
        return Some(ShownKey::Escape);
    } else if named("backspace") {
        return Some(ShownKey::Backspace);
    } else if named("delete") {
        return Some(ShownKey::Delete);
    } else if let Some(number) = token
        .to_ascii_lowercase()
        .strip_prefix('f')
        .and_then(|number| number.parse::<u8>().ok())
        .filter(|number| (1..=12).contains(number))
    {
        ShortcutKey::Function(number)
    } else {
        let mut characters = token.chars();
        match (characters.next(), characters.next()) {
            (Some(character), None) => {
                ShortcutKey::Character(normalize_shortcut_character(character)?)
            }
            _ => return None,
        }
    };
    Some(ShownKey::Bound(bound))
}

/// A chord as people read it: the modifiers held and the key pressed with
/// them. Beside every chord a binding can take, it covers the fixed ones
/// controls answer, such as Enter or Escape in a find field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShownChord {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub key: ShownKey,
}

/// The key of a [`ShownChord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownKey {
    /// A key a shortcut can be bound to.
    Bound(ShortcutKey),
    Enter,
    Escape,
    Backspace,
    Delete,
}

impl ShownChord {
    /// Reads `raw` in the grammar shortcuts are written in, such as
    /// `Ctrl+Shift+T`, `cmd+comma` or `Shift+Enter`.
    pub fn parse(raw: &str) -> Option<Self> {
        parse_chord(raw).ok()
    }

    /// The keys as `platform`'s keyboards print them, one per key cap, in the
    /// order its menus give them: `Ctrl`, `Shift`, `T` on Linux, and `⇧`,
    /// `⌘`, `T` on macOS.
    pub fn keys(self, platform: ShortcutPlatform) -> Vec<&'static str> {
        let mut keys: Vec<&'static str> = match platform {
            ShortcutPlatform::Linux => [
                (self.control, "Ctrl"),
                (self.alt, "Alt"),
                (self.logo, "Super"),
                (self.shift, "Shift"),
            ]
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect(),
            // Apple's order: Control, Option, Shift, Command.
            ShortcutPlatform::MacOs => [
                (self.control, "⌃"),
                (self.alt, "⌥"),
                (self.shift, "⇧"),
                (self.logo, "⌘"),
            ]
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect(),
        };
        keys.push(self.key.name(platform));
        keys
    }

    /// The chord as one line of text, as a menu prints it: `Ctrl+Shift+T` on
    /// Linux and `⇧⌘T` on macOS.
    pub fn label(self, platform: ShortcutPlatform) -> String {
        let keys = self.keys(platform);
        match platform {
            ShortcutPlatform::Linux => keys.join("+"),
            ShortcutPlatform::MacOs => keys.concat(),
        }
    }

    /// The chord in words, as a screen reader says it: `Control Shift P` on
    /// Linux and `Shift Command P` on macOS. A reader passes over the symbols
    /// and punctuation a key cap prints, so no key here is left as one.
    pub fn spoken(self, platform: ShortcutPlatform) -> String {
        let modifiers = match platform {
            ShortcutPlatform::Linux => [
                (self.control, "Control"),
                (self.alt, "Alt"),
                (self.logo, "Super"),
                (self.shift, "Shift"),
            ],
            ShortcutPlatform::MacOs => [
                (self.control, "Control"),
                (self.alt, "Option"),
                (self.shift, "Shift"),
                (self.logo, "Command"),
            ],
        };
        modifiers
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .chain([self.key.spoken(platform)])
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl From<ShortcutBinding> for ShownChord {
    fn from(binding: ShortcutBinding) -> Self {
        Self {
            control: binding.control,
            alt: binding.alt,
            shift: binding.shift,
            logo: binding.logo,
            key: ShownKey::Bound(binding.key),
        }
    }
}

impl ShownKey {
    /// The key as `platform`'s keyboards print it.
    pub fn name(self, platform: ShortcutPlatform) -> &'static str {
        let mac = platform == ShortcutPlatform::MacOs;
        match self {
            Self::Bound(ShortcutKey::Character(character)) => {
                character_name(character).unwrap_or("?")
            }
            Self::Bound(ShortcutKey::ArrowLeft) => "←",
            Self::Bound(ShortcutKey::ArrowRight) => "→",
            Self::Bound(ShortcutKey::ArrowUp) => "↑",
            Self::Bound(ShortcutKey::ArrowDown) => "↓",
            Self::Bound(ShortcutKey::Tab) if mac => "⇥",
            Self::Bound(ShortcutKey::Tab) => "Tab",
            Self::Bound(ShortcutKey::Space) => "Space",
            Self::Bound(ShortcutKey::PageUp) if mac => "⇞",
            Self::Bound(ShortcutKey::PageUp) => "Page Up",
            Self::Bound(ShortcutKey::PageDown) if mac => "⇟",
            Self::Bound(ShortcutKey::PageDown) => "Page Down",
            Self::Bound(ShortcutKey::Function(number)) => FUNCTION_KEYS
                .get(usize::from(number).wrapping_sub(1))
                .copied()
                .unwrap_or("F?"),
            Self::Enter if mac => "↩",
            Self::Enter => "Enter",
            Self::Escape => "Esc",
            Self::Backspace if mac => "⌫",
            Self::Backspace => "Backspace",
            Self::Delete if mac => "⌦",
            Self::Delete => "Delete",
        }
    }

    /// The key in words, by the name `platform` calls it.
    fn spoken(self, platform: ShortcutPlatform) -> &'static str {
        let mac = platform == ShortcutPlatform::MacOs;
        match self {
            Self::Bound(ShortcutKey::Character(character)) => character_words(character),
            Self::Bound(ShortcutKey::ArrowLeft) => "Left Arrow",
            Self::Bound(ShortcutKey::ArrowRight) => "Right Arrow",
            Self::Bound(ShortcutKey::ArrowUp) => "Up Arrow",
            Self::Bound(ShortcutKey::ArrowDown) => "Down Arrow",
            Self::Bound(ShortcutKey::Tab) => "Tab",
            Self::Bound(ShortcutKey::PageUp) => "Page Up",
            Self::Bound(ShortcutKey::PageDown) => "Page Down",
            Self::Bound(ShortcutKey::Space | ShortcutKey::Function(_)) => self.name(platform),
            Self::Enter if mac => "Return",
            Self::Enter => "Enter",
            Self::Escape => "Escape",
            Self::Backspace if mac => "Delete",
            Self::Backspace => "Backspace",
            Self::Delete if mac => "Forward Delete",
            Self::Delete => "Delete",
        }
    }
}

pub(super) const FUNCTION_KEYS: [&str; 12] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
];

// The printable characters used by the standard US and French AZERTY
// layouts. Keep recording, matching and key-cap labels in the same grammar.
pub(super) const SHORTCUT_CHARACTERS: &str =
    "!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`{|}~ÀÇÈÉÙ§°£µ²";

/// The canonical character stored in a binding, if it can be bound.
pub fn normalize_shortcut_character(character: char) -> Option<char> {
    if character.is_ascii_graphic() {
        return Some(character.to_ascii_lowercase());
    }
    let cap = character_name(character)?;
    cap.chars().next()?.to_lowercase().next()
}

/// A printable key as its key cap prints it: letters in capitals.
pub(super) fn character_name(character: char) -> Option<&'static str> {
    // Some symbols (such as µ) have an uppercase letter in Unicode.
    let index = SHORTCUT_CHARACTERS.find(character).or_else(|| {
        let mut upper = character.to_uppercase();
        let first = upper.next()?;
        upper
            .next()
            .is_none()
            .then(|| SHORTCUT_CHARACTERS.find(first))?
    })?;
    let tail = &SHORTCUT_CHARACTERS[index..];
    tail.get(..tail.chars().next()?.len_utf8())
}

/// A printable key in words: punctuation and signs by name, letters and
/// digits as their key cap prints them.
fn character_words(character: char) -> &'static str {
    match character {
        '!' => "Exclamation Mark",
        '"' => "Quotation Mark",
        '#' => "Number Sign",
        '$' => "Dollar Sign",
        '%' => "Percent",
        '&' => "Ampersand",
        '\'' => "Apostrophe",
        '(' => "Left Parenthesis",
        ')' => "Right Parenthesis",
        '*' => "Asterisk",
        '+' => "Plus",
        ',' => "Comma",
        '-' => "Minus",
        '.' => "Period",
        '/' => "Slash",
        ':' => "Colon",
        ';' => "Semicolon",
        '<' => "Less Than",
        '=' => "Equals",
        '>' => "Greater Than",
        '?' => "Question Mark",
        '@' => "At Sign",
        '[' => "Left Bracket",
        '\\' => "Backslash",
        ']' => "Right Bracket",
        '^' => "Caret",
        '_' => "Underscore",
        '`' => "Backtick",
        '{' => "Left Brace",
        '|' => "Vertical Bar",
        '}' => "Right Brace",
        '~' => "Tilde",
        '§' => "Section Sign",
        '°' => "Degree Sign",
        '£' => "Pound Sign",
        _ => character_name(character).unwrap_or("Unknown key"),
    }
}

/// Canonical keys for searching bindings accepted with aliases, whitespace or
/// reordered modifiers. Display text remains exactly as the user entered it.
pub fn shortcut_search_keywords(value: &str) -> String {
    parse_chords(value)
        .iter()
        .filter_map(|chord| parse_shortcut(chord).ok())
        .map(|binding| {
            let mut parts: Vec<String> = ModifierNames::CURRENT
                .held(binding.control, binding.alt, binding.logo, binding.shift)
                .map(str::to_owned)
                .collect();
            parts.push(match binding.key {
                ShortcutKey::Character(',') => "Comma".into(),
                ShortcutKey::Character('+') => "Plus".into(),
                ShortcutKey::Character(character) => {
                    character_name(character).unwrap_or("?").into()
                }
                ShortcutKey::ArrowLeft => "Left".into(),
                ShortcutKey::ArrowRight => "Right".into(),
                ShortcutKey::ArrowUp => "Up".into(),
                ShortcutKey::ArrowDown => "Down".into(),
                ShortcutKey::Tab => "Tab".into(),
                ShortcutKey::Space => "Space".into(),
                ShortcutKey::PageUp => "PageUp".into(),
                ShortcutKey::PageDown => "PageDown".into(),
                ShortcutKey::Function(number) => format!("F{number}"),
            });
            parts.join("+")
        })
        .collect::<Vec<_>>()
        .join(" ")
}
