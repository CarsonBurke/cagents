use super::*;

#[test]
fn valid_settings_edits_request_persistence_and_unchanged_values_do_not() {
    let settings = AppSettings::default();
    assert_eq!(
        settings_update(
            &settings,
            SettingsField::TerminalFontSize,
            &settings.terminal_font_size.to_string(),
        ),
        SettingsDecision::Unchanged
    );
    let SettingsDecision::Persist(updated) =
        settings_update(&settings, SettingsField::TerminalFontSize, "16")
    else {
        panic!("a valid changed setting must request persistence");
    };
    assert_eq!(updated.terminal_font_size, 16.0);
    assert_eq!(updated.sidebar_width, settings.sidebar_width);
}

/// The file holds an address whichever way it was chosen, so any version
/// searches with it.
#[test]
fn a_search_engine_is_chosen_by_name_and_kept_as_its_address() {
    let engine = SettingsField::BrowserSearchEngine;
    let address = SettingsField::BrowserSearchUrl;
    let settings = AppSettings::default();
    assert_eq!(
        SearchEngine::at(&settings.browser_search_url).map(|engine| engine.name),
        Some("DuckDuckGo")
    );
    for offered in &SearchEngine::ALL {
        let chosen = AppSettings {
            browser_search_url: offered.address.into(),
            ..settings.clone()
        };
        assert!(chosen.clone().validate().is_ok(), "{offered:?}");
        assert!(!SettingsDraft::from_settings(&chosen).offers(address));
        let from = AppSettings {
            browser_search_url: "https://example.com/?q={query}".into(),
            ..settings.clone()
        };
        let SettingsDecision::Persist(updated) = settings_update(&from, engine, offered.name)
        else {
            panic!("choosing {offered:?} must change the address");
        };
        assert_eq!(updated.browser_search_url, offered.address);
    }

    // Choosing to write one starts at the address in use and saves nothing.
    let mut draft = SettingsDraft::from_settings(&settings);
    assert_eq!(
        settings_update(&settings, engine, SearchEngine::CUSTOM),
        SettingsDecision::Unchanged
    );
    draft.set(engine, SearchEngine::CUSTOM.into());
    assert_eq!(draft.browser_search_url, settings.browser_search_url);
    assert_eq!(draft.offers(address), cfg!(target_os = "linux"));
    // The field stays while what is in it passes through a known address.
    draft.set(address, "https://www.google.com/search?q={query}".into());
    assert!(draft.browser_search_custom);
    draft.set(engine, "Kagi".into());
    assert!(!draft.browser_search_custom);

    // One the person wrote before engines had names.
    let own = AppSettings {
        browser_search_url: "https://example.com/?q={query}".into(),
        ..settings
    };
    assert!(SettingsDraft::from_settings(&own).browser_search_custom);
}

#[test]
fn account_usage_display_edits_apply_to_settings_and_draft() {
    let settings = AppSettings::default();
    let field = SettingsField::AccountUsageDisplay;
    assert_eq!(field.category(), SettingsCategory::Accounts);
    assert_eq!(
        settings_update(&settings, field, "left"),
        SettingsDecision::Unchanged
    );
    let SettingsDecision::Persist(updated) = settings_update(&settings, field, "used") else {
        panic!("changing account usage display must request persistence");
    };
    assert_eq!(
        updated.account_usage_display,
        settings::AccountUsageDisplay::Used
    );
    let mut draft = SettingsDraft::from_settings(&settings);
    draft.set(field, "used".into());
    assert_eq!(draft, SettingsDraft::from_settings(&updated));
    assert!(matches!(
        settings_update(&updated, field, "unknown"),
        SettingsDecision::Invalid(_)
    ));
    draft.set(field, "unknown".into());
    assert_eq!(draft, SettingsDraft::from_settings(&updated));
}

#[test]
fn terminal_minimum_contrast_edits_apply_to_settings_and_draft() {
    let settings = AppSettings::default();
    let field = SettingsField::TerminalMinimumContrast;
    assert_eq!(field.category(), SettingsCategory::Terminal);
    assert_eq!(
        settings_update(&settings, field, "standard"),
        SettingsDecision::Unchanged
    );
    let SettingsDecision::Persist(off) = settings_update(&settings, field, "off") else {
        panic!("choosing Off must request persistence");
    };
    assert_eq!(
        off.terminal_minimum_contrast,
        terminal::TerminalMinimumContrast::Off
    );
    let SettingsDecision::Persist(high) = settings_update(&off, field, "high") else {
        panic!("choosing 4.5:1 must request persistence");
    };
    assert_eq!(
        high.terminal_minimum_contrast,
        terminal::TerminalMinimumContrast::High
    );
    let mut draft = SettingsDraft::from_settings(&settings);
    draft.set(field, "high".into());
    assert_eq!(draft, SettingsDraft::from_settings(&high));
    assert!(matches!(
        settings_update(&high, field, "bogus"),
        SettingsDecision::Invalid(_)
    ));
}

#[test]
fn composer_status_bar_edits_and_reset_apply_to_settings_and_draft() {
    let settings = AppSettings::default();
    let mut current = settings.clone();
    let mut draft = SettingsDraft::from_settings(&settings);

    for item in settings::ComposerStatusBarItem::ALL {
        let field = SettingsField::ComposerStatusBar(item);
        assert_eq!(field.category(), SettingsCategory::NativeChat);
        let initial = item.default_shown();
        assert_eq!(
            settings_update(&current, field, &initial.to_string()),
            SettingsDecision::Unchanged
        );
        let toggled = !initial;
        let SettingsDecision::Persist(updated) =
            settings_update(&current, field, &toggled.to_string())
        else {
            panic!("toggling {item:?} must request persistence");
        };
        assert_eq!(updated.composer_status_bar.shows(item), toggled);
        draft.set(field, toggled.to_string());
        assert_eq!(draft, SettingsDraft::from_settings(&updated));
        current = updated;
    }

    let SettingsDecision::Persist(reset) =
        settings_update(&current, SettingsField::ResetComposerStatusBar, "")
    else {
        panic!("resetting customized status bar must request persistence");
    };
    assert_eq!(
        reset.composer_status_bar,
        settings::ComposerStatusBar::default()
    );
    draft.set(SettingsField::ResetComposerStatusBar, String::new());
    assert_eq!(draft, SettingsDraft::from_settings(&reset));
    assert_eq!(
        settings_update(&reset, SettingsField::ResetComposerStatusBar, ""),
        SettingsDecision::Unchanged
    );
}

#[test]
fn default_pane_preferences_update_independently_and_reject_invalid_choices() {
    let settings = AppSettings::default();
    for field in [
        SettingsField::DefaultWorktreePane,
        SettingsField::DefaultChannelPane,
    ] {
        assert_eq!(
            settings_update(&settings, field, "native_chat"),
            SettingsDecision::Unchanged
        );
        let SettingsDecision::Persist(updated) = settings_update(&settings, field, "terminal")
        else {
            panic!("changing the default pane must request persistence");
        };
        let mut draft = SettingsDraft::from_settings(&settings);
        draft.set(field, "terminal".into());
        assert_eq!(draft, SettingsDraft::from_settings(&updated));
        if field == SettingsField::DefaultWorktreePane {
            assert_eq!(
                updated.default_worktree_pane,
                settings::DefaultPane::Terminal
            );
            assert_eq!(
                updated.default_channel_pane,
                settings::DefaultPane::NativeChat
            );
        } else {
            assert_eq!(
                updated.default_worktree_pane,
                settings::DefaultPane::NativeChat
            );
            assert_eq!(
                updated.default_channel_pane,
                settings::DefaultPane::Terminal
            );
        }
        assert!(matches!(
            settings_update(&updated, field, "unknown"),
            SettingsDecision::Invalid(_)
        ));
        draft.set(field, "unknown".into());
        assert_eq!(draft, SettingsDraft::from_settings(&updated));
    }
}

#[test]
fn the_terminal_keys_choice_applies_to_settings_and_draft() {
    let mut settings = AppSettings::default();
    let mut draft = SettingsDraft::from_settings(&settings);
    assert!(draft.terminal_keeps_shell_keys);
    for keeps in [false, true] {
        let field = SettingsField::TerminalKeepsShellKeys;
        draft.set(field, keeps.to_string());
        let SettingsDecision::Persist(updated) =
            settings_update(&settings, field, &keeps.to_string())
        else {
            panic!("changing which program gets the keys must request persistence");
        };
        settings = updated;
        assert_eq!(draft.terminal_keeps_shell_keys, keeps);
        assert_eq!(settings.terminal_keeps_shell_keys, keeps);
    }
}

#[test]
fn panes_side_by_side_takes_the_whole_count_the_stepper_writes() {
    let settings = AppSettings::default();
    assert_eq!(
        settings_update(&settings, SettingsField::PanesSideBySide, "6"),
        SettingsDecision::Unchanged
    );
    for (value, count) in [("4", 4), ("8", 8), ("2.000", 2)] {
        let SettingsDecision::Persist(updated) =
            settings_update(&settings, SettingsField::PanesSideBySide, value)
        else {
            panic!("{value:?} must request persistence");
        };
        assert_eq!(updated.panes_side_by_side, count, "{value:?}");
    }
}

#[test]
fn how_tiled_panes_look_is_saved_as_chosen() {
    let settings = AppSettings::default();
    let changed = |field, value| match settings_update(&settings, field, value) {
        SettingsDecision::Persist(updated) => updated,
        decision => panic!("{field:?} = {value:?} gave {decision:?}"),
    };
    assert_eq!(changed(SettingsField::PaneGap, "0").pane_gap, 0);
    assert_eq!(
        changed(SettingsField::PaneCornerRadius, "24.000").pane_corner_radius,
        24
    );
    assert_eq!(
        changed(SettingsField::PaneOutlineWidth, "2").pane_outline_width,
        2
    );
    assert!(!changed(SettingsField::PaneHighlightActive, "false").pane_highlight_active);
}

#[test]
fn refused_values_are_explained_with_the_label_and_range_the_pane_shows() {
    let settings = AppSettings::default();
    let refusal = |field, value: &str| match settings_update(&settings, field, value) {
        SettingsDecision::Invalid(message) => message,
        decision => panic!("{value:?} was not refused: {decision:?}"),
    };
    let long_family = "F".repeat(129);
    for (field, value, explanation) in [
        // Out of range and unparsable read the same: both say what fits.
        (
            SettingsField::TerminalScrollSpeed,
            "lots",
            "Scroll speed must be 25%–400%.",
        ),
        (
            SettingsField::TerminalScrollbackMib,
            "1025",
            "Output to keep must be 0–1,024 MB.",
        ),
        (
            SettingsField::TerminalFontFamily,
            long_family.as_str(),
            "Font must be at most 128 bytes.",
        ),
        (
            SettingsField::EditorFontSize,
            "100",
            "Font size must be 8–40, or empty to follow the terminal.",
        ),
        (
            SettingsField::EditorFontSize,
            "big",
            "Font size must be 8–40, or empty to follow the terminal.",
        ),
        (
            SettingsField::EditorFontFamily,
            long_family.as_str(),
            "Font must be at most 128 bytes.",
        ),
        (
            SettingsField::BrowserSearchUrl,
            "https://example.com/search",
            "Enter an address that starts with https:// or http:// and has {query} where the search words go.",
        ),
        (
            SettingsField::BrowserSearchUrl,
            "example.com/search?q={query}",
            "Enter an address that starts with https:// or http:// and has {query} where the search words go.",
        ),
        (
            SettingsField::BrowserSearchUrl,
            "file:///{query}",
            "Enter an address that starts with https:// or http:// and has {query} where the search words go.",
        ),
        (
            SettingsField::ManagedWorktreeDirectory,
            " ",
            "Enter a folder for worktrees.",
        ),
        (
            SettingsField::PanesSideBySide,
            "9",
            "Most panes side by side must be 2–8.",
        ),
        (
            SettingsField::PanesSideBySide,
            "1",
            "Most panes side by side must be 2–8.",
        ),
        (
            SettingsField::PanesSideBySide,
            "4.5",
            "Most panes side by side must be 2–8.",
        ),
        (
            SettingsField::PanesSideBySide,
            "-3",
            "Most panes side by side must be 2–8.",
        ),
        (
            SettingsField::PaneGap,
            "33",
            "Space between panes must be 0–32 px.",
        ),
        (
            SettingsField::PaneCornerRadius,
            "70000",
            "Pane corner radius must be 0–24 px.",
        ),
        (
            SettingsField::PaneOutlineWidth,
            "1.5",
            "Pane outline must be 0–4 px.",
        ),
        (
            SettingsField::UiScale,
            "2.0",
            "Interface size must be 80%–150%.",
        ),
        (
            SettingsField::UiScale,
            "huge",
            "Interface size must be 80%–150%.",
        ),
        (
            SettingsField::TerminalFontSize,
            "100",
            "Font size must be 8–40 px.",
        ),
        (
            SettingsField::TerminalLineHeight,
            "3.0",
            "Line height must be 100%–200%.",
        ),
        (
            SettingsField::TerminalPadding,
            "30",
            "Space around the text must be 0–24 px.",
        ),
        (
            SettingsField::TerminalScrollSpeed,
            "10",
            "Scroll speed must be 25%–400%.",
        ),
        (
            SettingsField::DefaultColumnFraction,
            "1.5",
            "New panes must take 25%–100% of the window.",
        ),
        (
            SettingsField::DefaultColumnFraction,
            "not a number",
            "New panes must take 25%–100% of the window.",
        ),
        (
            SettingsField::ChatContentFraction,
            "0.1",
            "Chat content width must be 25%–100%.",
        ),
        (
            SettingsField::InspectorWidth,
            "not a number",
            "Width must be 200–480 px.",
        ),
        (
            SettingsField::InspectorWidth,
            "NaN",
            "Width must be 200–480 px.",
        ),
        (
            SettingsField::TerminalTheme,
            "custom",
            "Choose one of the listed color themes, or define a custom theme in settings.toml.",
        ),
        (
            SettingsField::PanesSideBySide,
            "lots",
            "Most panes side by side must be 2–8.",
        ),
    ] {
        assert_eq!(refusal(field, value), explanation, "{value:?}");
    }
    let message = refusal(SettingsField::ShortcutNewTerminal, "Ctrl+");
    assert!(!message.contains('_'), "{message} quotes a settings key");
    assert!(message.ends_with('.'), "{message} is not a sentence");
}

fn contains_toml_key(message: &str) -> bool {
    message.as_bytes().windows(3).any(|window| {
        window[0].is_ascii_lowercase() && window[1] == b'_' && window[2].is_ascii_lowercase()
    })
}

/// Invalid inputs that exercise both parse-error and `AppSettings::validate()`
/// refusals for every [`SettingsField`] variant. Kept exhaustive (no wildcard)
/// so adding a new [`SettingsField`] cannot bypass the plain-language check.
fn invalid_inputs_for(field: SettingsField) -> Vec<String> {
    let too_long = "F".repeat(settings::MAX_TERMINAL_FONT_FAMILY_BYTES + 1);
    match field {
        SettingsField::Notifications(_)
        | SettingsField::TerminalScrollOnInput
        | SettingsField::TerminalClipboardWrite
        | SettingsField::TerminalKeepsShellKeys
        | SettingsField::ConfirmMultilinePaste
        | SettingsField::NotifyMergedWorktrees
        | SettingsField::DeleteFinishedWorktrees
        | SettingsField::EditorAutoSave
        | SettingsField::EditorAutoClose
        | SettingsField::EditorWrapLines
        | SettingsField::EditorWrapProse
        | SettingsField::DiffHideUnchanged
        | SettingsField::DiffIgnoreWhitespace
        | SettingsField::ChatEnterSends
        | SettingsField::ChatExpandToolGroups
        | SettingsField::ShowResetCountdown
        | SettingsField::ComposerStatusBar(_)
        | SettingsField::DictationSends
        | SettingsField::PaneHighlightActive
        | SettingsField::ShowStatusBar
        | SettingsField::ShowWorktreeChangesIcons
        | SettingsField::ShowMentionedPullRequests
        | SettingsField::InspectorOpenByDefault
        | SettingsField::InspectorShowWork
        | SettingsField::RelaunchAgentsOnUpgrade
        | SettingsField::ResumeSessionsAfterReboot
        | SettingsField::CreditCagentsInCommits
        | SettingsField::SendProblemsBack
        | SettingsField::TrustProjectsInChats
        | SettingsField::CheckForUpdates
        | SettingsField::EarlyUpdates
        | SettingsField::Confirm(_)
        | SettingsField::UseProvider(_)
        | SettingsField::Experiment(_)
        | SettingsField::FocusFollowsMouse => vec!["maybe".into()],
        SettingsField::AppTheme
        | SettingsField::TerminalCursorStyle
        | SettingsField::TerminalMinimumContrast
        | SettingsField::WorktreeSort
        | SettingsField::SidebarWorktrees
        | SettingsField::DefaultWorktreePane
        | SettingsField::DefaultChannelPane
        | SettingsField::LinkOpenDestination
        | SettingsField::DictationModel
        | SettingsField::AccountUsageDisplay
        | SettingsField::ContextUsageDisplay
        | SettingsField::PullRequestCopyFormat
        | SettingsField::EditorSyntaxTheme
        | SettingsField::LinkOpenGesture
        | SettingsField::PullRequestOpenTarget => vec!["not-a-choice".into()],
        SettingsField::TerminalTheme => vec!["not-a-theme".into(), "custom".into()],
        SettingsField::UiScale => vec![
            "not a number".into(),
            "0.5".into(),
            "2.0".into(),
            "NaN".into(),
        ],
        SettingsField::TerminalLineHeight => {
            vec![
                "not a number".into(),
                "0.5".into(),
                "3.0".into(),
                "NaN".into(),
            ]
        }
        SettingsField::TerminalPadding => {
            vec![
                "not a number".into(),
                "-1".into(),
                "30".into(),
                "NaN".into(),
            ]
        }
        SettingsField::TerminalScrollSpeed => {
            vec![
                "not a number".into(),
                "0.1".into(),
                "5.0".into(),
                "NaN".into(),
            ]
        }
        SettingsField::WorkStaleAfterDays => vec!["soon".into(), "0".into(), "999".into()],
        SettingsField::DeleteFinishedWorktreesAfterHours => {
            vec!["soon".into(), "0".into(), "2".into(), "721".into()]
        }
        SettingsField::TerminalFontSize => {
            vec!["big".into(), "4".into(), "100".into(), "NaN".into()]
        }
        SettingsField::EditorFontSize | SettingsField::ChatFontSize => {
            vec!["big".into(), "4".into(), "100".into(), "NaN".into()]
        }
        SettingsField::InterfaceFontSize => {
            vec!["big".into(), "9".into(), "17".into(), "NaN".into()]
        }
        SettingsField::TerminalFontFamily
        | SettingsField::EditorFontFamily
        | SettingsField::InterfaceFontFamily
        | SettingsField::ChatFontFamily => vec![too_long],
        SettingsField::BrowserSearchEngine => vec!["AltaVista".into()],
        SettingsField::BrowserSearchUrl => {
            vec!["not-a-url".into(), "https://example.com/search".into()]
        }
        SettingsField::TerminalScrollbackMib => vec!["lots".into(), "2000".into()],
        SettingsField::ManagedWorktreeDirectory => vec![" ".into(), "\x07bad".into()],
        SettingsField::DefaultColumnFraction | SettingsField::ChatContentFraction => {
            vec![
                "not a number".into(),
                "0.1".into(),
                "1.5".into(),
                "NaN".into(),
            ]
        }
        SettingsField::PanesSideBySide => {
            vec!["lots".into(), "1".into(), "9".into(), "4.5".into()]
        }
        SettingsField::PaneGap
        | SettingsField::PaneCornerRadius
        | SettingsField::PaneOutlineWidth => {
            vec!["wide".into(), "-1".into(), "0.5".into(), "99999".into()]
        }
        SettingsField::InspectorWidth => vec!["wide".into(), "NaN".into()],
        // One-shot reset action that ignores its value and always succeeds.
        SettingsField::ResetComposerStatusBar => Vec::new(),
        SettingsField::ShortcutNewTerminal
        | SettingsField::ShortcutNewChannel
        | SettingsField::ShortcutClonePane
        | SettingsField::ShortcutCloseFocusedColumn
        | SettingsField::ShortcutSearchProjects
        | SettingsField::ShortcutFindInPane
        | SettingsField::ShortcutPreviousColumn
        | SettingsField::ShortcutNextColumn
        | SettingsField::ShortcutCyclePaneWidth
        | SettingsField::ShortcutFitPanes
        | SettingsField::ShortcutPreviousWorkspace
        | SettingsField::ShortcutNextWorkspace
        | SettingsField::ShortcutReviewToggleViewed
        | SettingsField::ShortcutReviewNextFile
        | SettingsField::ShortcutReviewPreviousFile
        | SettingsField::ShortcutReviewNextUnviewed
        | SettingsField::ShortcutReviewNextChange
        | SettingsField::ShortcutReviewPreviousChange
        | SettingsField::ShortcutCommandPalette
        | SettingsField::ShortcutNewThread
        | SettingsField::ShortcutChatPermissions
        | SettingsField::ShortcutChatModel
        | SettingsField::ShortcutChatAccount
        | SettingsField::ShortcutToggleInspector
        | SettingsField::ShortcutOpenSettings
        | SettingsField::ShortcutMovePaneLeft
        | SettingsField::ShortcutMovePaneRight
        | SettingsField::ShortcutReopenPane
        | SettingsField::ShortcutFocusPane1
        | SettingsField::ShortcutFocusPane2
        | SettingsField::ShortcutFocusPane3
        | SettingsField::ShortcutFocusPane4
        | SettingsField::ShortcutFocusPane5
        | SettingsField::ShortcutFocusPane6
        | SettingsField::ShortcutFocusPane7
        | SettingsField::ShortcutFocusPane8
        | SettingsField::ShortcutFocusPane9
        | SettingsField::ShortcutToggleProjects
        | SettingsField::ShortcutRenamePane
        | SettingsField::ShortcutOpenWorktrees
        | SettingsField::ShortcutDictate
        | SettingsField::ShortcutFilterAttention
        | SettingsField::ShortcutOpenProject
        | SettingsField::ShortcutToggleCheckouts
        | SettingsField::ShortcutRunCommand
        | SettingsField::ShortcutToggleAllInspectors
        | SettingsField::ShortcutToggleWorkspace
        | SettingsField::ShortcutAssignSlot1
        | SettingsField::ShortcutAssignSlot2
        | SettingsField::ShortcutAssignSlot3
        | SettingsField::ShortcutAssignSlot4
        | SettingsField::ShortcutAssignSlot5
        | SettingsField::ShortcutAssignSlot6
        | SettingsField::ShortcutAssignSlot7
        | SettingsField::ShortcutAssignSlot8
        | SettingsField::ShortcutAssignSlot9
        | SettingsField::ShortcutOpenCandidates
        | SettingsField::ShortcutNewEditor
        | SettingsField::ShortcutToggleTabFocus
        | SettingsField::ShortcutNextDecision
        | SettingsField::ShortcutEndChat
        | SettingsField::ShortcutPreviousDecision
        | SettingsField::ShortcutQuickChat
        | SettingsField::ShortcutGoBack
        | SettingsField::ShortcutGoForward
        | SettingsField::ShortcutGoToLine
        | SettingsField::ShortcutSearchFiles
        | SettingsField::ShortcutReviewNextPullRequest
        | SettingsField::ShortcutReviewPreviousPullRequest => vec!["Ctrl+".into()],
    }
}

#[test]
fn every_settings_field_refusal_is_plain_language_without_toml_keys() {
    use notifications::Field as Notify;

    let mut settings = AppSettings::default();
    for &experiment in settings::Experiment::ALL {
        settings.set_experiment(experiment, true);
    }

    let mut fields = vec![
        SettingsField::AppTheme,
        SettingsField::UiScale,
        SettingsField::TerminalLineHeight,
        SettingsField::TerminalPadding,
        SettingsField::TerminalScrollSpeed,
        SettingsField::TerminalScrollOnInput,
        SettingsField::TerminalClipboardWrite,
        SettingsField::TerminalCursorStyle,
        SettingsField::TerminalTheme,
        SettingsField::TerminalMinimumContrast,
        SettingsField::WorkStaleAfterDays,
        SettingsField::TerminalKeepsShellKeys,
        SettingsField::TerminalFontSize,
        SettingsField::TerminalFontFamily,
        SettingsField::ConfirmMultilinePaste,
        SettingsField::BrowserSearchEngine,
        SettingsField::BrowserSearchUrl,
        SettingsField::EditorFontFamily,
        SettingsField::EditorFontSize,
        SettingsField::InterfaceFontFamily,
        SettingsField::InterfaceFontSize,
        SettingsField::ChatFontFamily,
        SettingsField::ChatFontSize,
        SettingsField::TerminalScrollbackMib,
        SettingsField::ManagedWorktreeDirectory,
        SettingsField::NotifyMergedWorktrees,
        SettingsField::DeleteFinishedWorktrees,
        SettingsField::DeleteFinishedWorktreesAfterHours,
        SettingsField::WorktreeSort,
        SettingsField::SidebarWorktrees,
        SettingsField::DefaultWorktreePane,
        SettingsField::DefaultChannelPane,
        SettingsField::DefaultColumnFraction,
        SettingsField::LinkOpenDestination,
        SettingsField::EditorAutoSave,
        SettingsField::EditorAutoClose,
        SettingsField::EditorWrapLines,
        SettingsField::EditorWrapProse,
        SettingsField::DiffHideUnchanged,
        SettingsField::DiffIgnoreWhitespace,
        SettingsField::ChatEnterSends,
        SettingsField::ChatExpandToolGroups,
        SettingsField::ChatContentFraction,
        SettingsField::ResetComposerStatusBar,
        SettingsField::DictationModel,
        SettingsField::DictationSends,
        SettingsField::PanesSideBySide,
        SettingsField::PaneGap,
        SettingsField::PaneCornerRadius,
        SettingsField::PaneOutlineWidth,
        SettingsField::PaneHighlightActive,
        SettingsField::ShowStatusBar,
        SettingsField::AccountUsageDisplay,
        SettingsField::ShowResetCountdown,
        SettingsField::ContextUsageDisplay,
        SettingsField::ShowWorktreeChangesIcons,
        SettingsField::ShowMentionedPullRequests,
        SettingsField::PullRequestCopyFormat,
        SettingsField::InspectorOpenByDefault,
        SettingsField::InspectorShowWork,
        SettingsField::InspectorWidth,
        SettingsField::RelaunchAgentsOnUpgrade,
        SettingsField::ResumeSessionsAfterReboot,
        SettingsField::CreditCagentsInCommits,
        SettingsField::SendProblemsBack,
        SettingsField::TrustProjectsInChats,
        SettingsField::CheckForUpdates,
        SettingsField::EarlyUpdates,
        SettingsField::EditorSyntaxTheme,
        SettingsField::FocusFollowsMouse,
        SettingsField::LinkOpenGesture,
        SettingsField::PullRequestOpenTarget,
    ];
    for notify in [
        Notify::Enabled,
        Notify::Success,
        Notify::Failure,
        Notify::Waiting,
        Notify::WhileFocused,
        Notify::ReviewRequests,
        Notify::MessagePreviews,
    ] {
        fields.push(SettingsField::Notifications(notify));
    }
    for item in settings::ComposerStatusBarItem::ALL {
        fields.push(SettingsField::ComposerStatusBar(item));
    }
    for kind in settings::Confirmation::ALL {
        fields.push(SettingsField::Confirm(kind));
    }
    for provider in agent::Provider::ALL {
        fields.push(SettingsField::UseProvider(provider));
    }
    for &experiment in settings::Experiment::ALL {
        fields.push(SettingsField::Experiment(experiment));
    }
    fields.extend(SettingsField::SHORTCUTS);

    for field in fields {
        for bad in invalid_inputs_for(field) {
            let SettingsDecision::Invalid(message) = settings_update(&settings, field, &bad) else {
                panic!("{field:?} did not refuse {bad:?}");
            };
            assert!(
                !message.is_empty(),
                "{field:?} produced an empty refusal for {bad:?}"
            );
            assert!(
                !contains_toml_key(&message),
                "{field:?} refusal for {bad:?} leaked a TOML key: {message:?}"
            );
            assert!(
                !message.starts_with("invalid settings:"),
                "{field:?} refusal for {bad:?} leaked a raw validator error: {message:?}"
            );
        }
    }

    // `settings_update` trims whitespace before validation, so cover the
    // blank-spaces `TerminalFontFamily` refusal arm directly as well.
    let blank_font = AppSettings {
        terminal_font_family: "   ".into(),
        ..AppSettings::default()
    };
    let blank_refusal = refusal(SettingsField::TerminalFontFamily, &blank_font)
        .expect("blank terminal font family has a plain-language refusal");
    assert_eq!(
        blank_refusal,
        "Font must be the name of a font, or empty for the system monospace font."
    );
    assert!(!contains_toml_key(&blank_refusal));
}

#[test]
fn editor_font_size_steps_within_bounds_and_resets_to_follow_terminal() {
    let settings = AppSettings::default();
    assert_eq!(settings.editor_font_size, None);

    // Step up from unset (terminal default 14 -> 15).
    let SettingsDecision::Persist(up) =
        settings_update(&settings, SettingsField::EditorFontSize, "15")
    else {
        panic!("stepping editor font size up must persist");
    };
    assert_eq!(up.editor_font_size, Some(15.0));

    // Step down to minimum bound 8 and up to maximum bound 40.
    let SettingsDecision::Persist(at_min) =
        settings_update(&up, SettingsField::EditorFontSize, "8")
    else {
        panic!("minimum editor font size 8 must persist");
    };
    assert_eq!(at_min.editor_font_size, Some(8.0));
    assert!(matches!(
        settings_update(&at_min, SettingsField::EditorFontSize, "7"),
        SettingsDecision::Invalid(_)
    ));

    let SettingsDecision::Persist(at_max) =
        settings_update(&at_min, SettingsField::EditorFontSize, "40")
    else {
        panic!("maximum editor font size 40 must persist");
    };
    assert_eq!(at_max.editor_font_size, Some(40.0));
    assert!(matches!(
        settings_update(&at_max, SettingsField::EditorFontSize, "41"),
        SettingsDecision::Invalid(_)
    ));

    // Resetting to empty returns to following the terminal.
    let SettingsDecision::Persist(reset) =
        settings_update(&at_max, SettingsField::EditorFontSize, "")
    else {
        panic!("resetting editor font size to follow terminal must persist");
    };
    assert_eq!(reset.editor_font_size, None);
    assert_eq!(
        settings_update(&reset, SettingsField::EditorFontSize, ""),
        SettingsDecision::Unchanged
    );
}

#[test]
fn a_shortcut_clash_names_the_chord_and_the_action_that_holds_it() {
    let settings = AppSettings::default();
    let taken = settings.keyboard_shortcuts.new_channel[0].clone();
    // The edited action sorts before its rival here, so the table reports
    // the rival as the fault and the message must look past that.
    assert_eq!(
        settings_update(
            &settings,
            SettingsField::ShortcutNewTerminal,
            &format!("Ctrl+Alt+J, {taken}")
        ),
        SettingsDecision::Invalid(format!(
            "{taken} is already the shortcut for “New channel”."
        ))
    );
    let earlier = settings.keyboard_shortcuts.new_terminal[0].clone();
    assert_eq!(
        settings_update(&settings, SettingsField::ShortcutNewChannel, &earlier),
        SettingsDecision::Invalid(format!(
            "{earlier} is already the shortcut for “New terminal”."
        ))
    );
    assert_eq!(
        settings_update(
            &settings,
            SettingsField::ShortcutNewChannel,
            "Ctrl+Alt+K, Ctrl+Alt+J, ctrl+alt+j"
        ),
        SettingsDecision::Invalid("ctrl+alt+j is listed twice.".into())
    );
}

#[test]
fn shortcut_fields_follow_the_order_of_the_shortcut_table() {
    let settings = AppSettings::default();
    for (index, field) in SettingsField::SHORTCUTS.into_iter().enumerate() {
        let SettingsDecision::Persist(edited) =
            settings_update(&settings, field, "Ctrl+Alt+Shift+9")
        else {
            panic!("{field:?} did not take a free chord");
        };
        assert_eq!(
            edited.keyboard_shortcuts.actions()[index],
            &vec!["Ctrl+Alt+Shift+9".to_owned()],
            "{field:?}"
        );
        assert_eq!(field.category(), SettingsCategory::Keyboard);
    }
    assert_eq!(grouped_digits(1_000_000), "1,000,000");
    assert_eq!(grouped_digits(999), "999");
}

#[test]
fn an_experiment_settings_does_not_offer_keeps_its_choice() {
    let withheld = settings::Experiment::MultiDeviceWindow;
    assert!(!settings::Experiment::ALL.contains(&withheld));
    let mut settings = AppSettings::default();
    settings.set_experiment(withheld, true);
    let offered = SettingsField::Experiment(settings::Experiment::WorkspaceView);
    let SettingsDecision::Persist(updated) = settings_update(&settings, offered, "true") else {
        panic!("turning an experiment on must request persistence");
    };
    assert!(updated.experiment(withheld));
}

#[test]
fn experiment_toggles_apply_to_settings_and_draft() {
    let settings = AppSettings::default();
    assert!(SettingsCategory::Experimental.shown());
    for &experiment in settings::Experiment::ALL {
        let field = SettingsField::Experiment(experiment);
        assert_eq!(field.category(), SettingsCategory::Experimental);
        assert_eq!(field.label(), experiment.title());
        assert_eq!(
            settings_update(&settings, field, "false"),
            SettingsDecision::Unchanged
        );
        let SettingsDecision::Persist(updated) = settings_update(&settings, field, "true") else {
            panic!("turning an experiment on must request persistence");
        };
        assert!(updated.experiment(experiment));
        let mut draft = SettingsDraft::from_settings(&settings);
        draft.set(field, "true".into());
        // Turning this one on also shows the worktrees, which the window
        // brings to the draft, and which stays chosen while it is off.
        draft.set(
            SettingsField::SidebarWorktrees,
            updated.sidebar_worktrees.key().into(),
        );
        assert_eq!(draft, SettingsDraft::from_settings(&updated));
        let SettingsDecision::Persist(reverted) = settings_update(&updated, field, "false") else {
            panic!("turning an experiment off must request persistence");
        };
        let sidebar_worktrees = updated.sidebar_worktrees;
        assert_eq!(
            reverted,
            AppSettings {
                sidebar_worktrees,
                ..settings.clone()
            }
        );
        assert!(matches!(
            settings_update(&settings, field, "maybe"),
            SettingsDecision::Invalid(_)
        ));
    }
}

/// Fitting the panes is listed beside cycling one pane's width, and
/// showing or hiding every inspector beside toggling one, though the stored
/// table adds them at the end; every shortcut is still listed once.
#[test]
fn newer_shortcuts_are_listed_beside_the_ones_they_belong_with() {
    let listed = SettingsField::shortcuts_in_display_order().collect::<Vec<_>>();
    for (beside, placed) in [
        (
            SettingsField::ShortcutCyclePaneWidth,
            SettingsField::ShortcutFitPanes,
        ),
        (
            SettingsField::ShortcutToggleInspector,
            SettingsField::ShortcutToggleAllInspectors,
        ),
        (
            SettingsField::ShortcutFilterAttention,
            SettingsField::ShortcutNextDecision,
        ),
        (
            SettingsField::ShortcutNextDecision,
            SettingsField::ShortcutPreviousDecision,
        ),
        (
            SettingsField::ShortcutNewThread,
            SettingsField::ShortcutQuickChat,
        ),
    ] {
        let at = listed.iter().position(|field| *field == beside).unwrap();
        assert_eq!(listed[at + 1], placed);
    }
    let mut sorted = listed.clone();
    sorted.sort_by_key(|field| {
        SettingsField::SHORTCUTS
            .iter()
            .position(|other| other == field)
    });
    assert_eq!(sorted, SettingsField::SHORTCUTS);
}

/// A settings file as 0.2.19 wrote it, with every choice changed from its
/// default.
const SETTINGS_0_2_19: &str = include_str!("settings-0.2.19.toml");

/// [`SETTINGS_0_2_19`] as this build loads it, from a copy in a folder of its
/// own, and again after this build saved it.
pub(crate) fn settings_from_0_2_19() -> (AppSettings, AppSettings) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    std::fs::write(&path, SETTINGS_0_2_19).unwrap();
    let loaded = settings::load(&path).unwrap();
    settings::save(&path, &loaded).unwrap();
    let saved = settings::load(&path).unwrap();
    (loaded, saved)
}

#[test]
fn every_choice_saved_by_0_2_19_keeps_its_value() {
    use agent::Provider;
    use notifications::Field;
    use settings::{ComposerStatusBarItem as Item, Confirmation, Experiment};

    let (loaded, saved) = settings_from_0_2_19();
    assert_eq!(loaded, saved, "saving again changes nothing");
    // Set only in the file, so no control of Settings reads them back.
    assert_eq!(
        (
            saved.max_hot_cards,
            saved.hibernation_delay_ms,
            saved.terminal_scroll_size
        ),
        (72, 12345, 4)
    );
    let defaults = AppSettings::default();
    for (field, value) in [
        (SettingsField::FocusFollowsMouse, "false"),
        (SettingsField::AppTheme, "nord"),
        (SettingsField::UiScale, "1.125"),
        (SettingsField::TerminalLineHeight, "1.4"),
        (SettingsField::TerminalScrollSpeed, "1.1"),
        (SettingsField::TerminalPadding, "5"),
        (SettingsField::TerminalCursorStyle, "block"),
        (SettingsField::TerminalTheme, "light"),
        (SettingsField::TerminalMinimumContrast, "high"),
        (SettingsField::TerminalFontSize, "15.5"),
        (SettingsField::TerminalFontFamily, "Fira Code"),
        (SettingsField::InspectorWidth, "405"),
        (SettingsField::DefaultColumnFraction, "0.55"),
        (SettingsField::TerminalScrollbackMib, "77"),
        (SettingsField::LinkOpenDestination, "system_default"),
        (SettingsField::LinkOpenGesture, "control_shift_click"),
        (SettingsField::PullRequestOpenTarget, "link"),
        (SettingsField::ManagedWorktreeDirectory, "../worktrees/"),
        (SettingsField::NotifyMergedWorktrees, "true"),
        (SettingsField::WorktreeSort, "alphabetical"),
        (SettingsField::SidebarWorktrees, "expanded"),
        (SettingsField::DefaultWorktreePane, "terminal"),
        (SettingsField::DefaultChannelPane, "terminal"),
        (SettingsField::EditorAutoSave, "false"),
        (SettingsField::EditorFontFamily, "Iosevka"),
        (SettingsField::EditorFontSize, "13.5"),
        (SettingsField::ConfirmMultilinePaste, "false"),
        (
            SettingsField::BrowserSearchUrl,
            "https://example.com/search?q={query}",
        ),
        (SettingsField::EditorWrapLines, "true"),
        (SettingsField::EditorWrapProse, "false"),
        (SettingsField::DiffHideUnchanged, "false"),
        (SettingsField::EditorSyntaxTheme, "ocean"),
        (SettingsField::ChatEnterSends, "false"),
        (SettingsField::DictationModel, "parakeet-tdt-0.6b-v2"),
        (SettingsField::DictationSends, "true"),
        (SettingsField::ChatExpandToolGroups, "true"),
        (SettingsField::ChatContentFraction, "0.8"),
        (SettingsField::PanesSideBySide, "3"),
        (SettingsField::ShowStatusBar, "false"),
        (SettingsField::AccountUsageDisplay, "used"),
        (SettingsField::ContextUsageDisplay, "left"),
        (SettingsField::ShowWorktreeChangesIcons, "false"),
        (SettingsField::ShowMentionedPullRequests, "true"),
        (SettingsField::PullRequestCopyFormat, "markdown"),
        (SettingsField::InspectorOpenByDefault, "false"),
        (SettingsField::InspectorShowWork, "false"),
        (SettingsField::RelaunchAgentsOnUpgrade, "false"),
        (SettingsField::ResumeSessionsAfterReboot, "true"),
        (SettingsField::CreditCagentsInCommits, "true"),
        (SettingsField::CheckForUpdates, "false"),
        (SettingsField::WorkStaleAfterDays, "21"),
        (SettingsField::ComposerStatusBar(Item::Branch), "true"),
        (SettingsField::ComposerStatusBar(Item::Account), "false"),
        (SettingsField::ComposerStatusBar(Item::Model), "false"),
        (SettingsField::ComposerStatusBar(Item::Permissions), "false"),
        (SettingsField::ComposerStatusBar(Item::Context), "false"),
        (SettingsField::ComposerStatusBar(Item::Cost), "true"),
        (SettingsField::ComposerStatusBar(Item::Schedule), "true"),
        (SettingsField::ShortcutRenamePane, "Ctrl+Alt+F8"),
        (SettingsField::Notifications(Field::Enabled), "false"),
        (SettingsField::Notifications(Field::Success), "false"),
        (SettingsField::Notifications(Field::Failure), "false"),
        (SettingsField::Notifications(Field::Waiting), "false"),
        (SettingsField::Notifications(Field::WhileFocused), "true"),
        (SettingsField::Notifications(Field::ReviewRequests), "false"),
        (SettingsField::Notifications(Field::MessagePreviews), "true"),
        (
            SettingsField::Confirm(Confirmation::StopWorkingChat),
            "false",
        ),
        (
            SettingsField::Confirm(Confirmation::CloseActiveTerminal),
            "false",
        ),
        (SettingsField::UseProvider(Provider::Codex), "false"),
        (
            SettingsField::Experiment(Experiment::SidebarCheckouts),
            "true",
        ),
        (SettingsField::Experiment(Experiment::WorkspaceView), "true"),
    ] {
        assert_eq!(
            settings_update(&saved, field, value),
            SettingsDecision::Unchanged,
            "{field:?} is no longer {value}"
        );
        assert!(
            matches!(
                settings_update(&defaults, field, value),
                SettingsDecision::Persist(_)
            ),
            "{field:?}: {value} is the default, so losing it would go unnoticed"
        );
    }
}

/// Lowering the inspector width also narrows one dragged wider in a narrower
/// pane; raising it leaves that one alone.
#[test]
fn only_a_lower_inspector_width_narrows_dragged_ones() {
    let mut settings = AppSettings {
        inspector_width: 380.0,
        ..AppSettings::default()
    };
    settings.inspector_fit.medium_width = Some(460.0);
    for (chosen, kept) in [("400", 460.0), ("250", 250.0)] {
        let SettingsDecision::Persist(updated) =
            settings_update(&settings, SettingsField::InspectorWidth, chosen)
        else {
            panic!("{chosen} is a width");
        };
        assert_eq!(updated.inspector_fit.medium_width, Some(kept), "{chosen}");
    }
}

#[test]
fn resume_sessions_refusal_uses_chats_and_agents_wording() {
    let settings = AppSettings::default();
    assert_eq!(
        settings_update(&settings, SettingsField::ResumeSessionsAfterReboot, "maybe"),
        SettingsDecision::Invalid(
            "Choose whether chats and agents reopen when this computer starts.".to_owned()
        )
    );
}

#[test]
fn interface_and_chat_font_size_step_within_bounds_and_reset() {
    let settings = AppSettings::default();
    let SettingsDecision::Persist(ui_up) =
        settings_update(&settings, SettingsField::InterfaceFontSize, "16")
    else {
        panic!("stepping interface font size must persist");
    };
    assert_eq!(ui_up.interface_font_size, 16.0);
    assert_eq!(ui_up.chat_font_size(), 17.0);
    assert!(matches!(
        settings_update(&ui_up, SettingsField::InterfaceFontSize, "9"),
        SettingsDecision::Invalid(_)
    ));
    assert!(matches!(
        settings_update(&ui_up, SettingsField::InterfaceFontSize, "17"),
        SettingsDecision::Invalid(_)
    ));

    let SettingsDecision::Persist(chat_set) =
        settings_update(&ui_up, SettingsField::ChatFontSize, "20")
    else {
        panic!("explicit chat font size must persist");
    };
    assert_eq!(chat_set.chat_font_size, Some(20.0));
    assert!(matches!(
        settings_update(&chat_set, SettingsField::ChatFontSize, "7"),
        SettingsDecision::Invalid(_)
    ));
    assert!(matches!(
        settings_update(&chat_set, SettingsField::ChatFontSize, "41"),
        SettingsDecision::Invalid(_)
    ));
    let SettingsDecision::Persist(chat_reset) =
        settings_update(&chat_set, SettingsField::ChatFontSize, "")
    else {
        panic!("clearing chat font size must persist");
    };
    assert_eq!(chat_reset.chat_font_size, None);
    assert_eq!(chat_reset.chat_font_size(), 17.0);
}
