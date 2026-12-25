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
            SettingsField::TerminalScrollSize,
            "11",
            "Lines per wheel step must be 1–10 lines.",
        ),
        (
            SettingsField::TerminalScrollSize,
            "lots",
            "Lines per wheel step must be 1–10 lines.",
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
            SettingsField::PanesSideBySide,
            "lots",
            "Most panes side by side must be 2–8.",
        ),
    ] {
        assert_eq!(refusal(field, value), explanation, "{value:?}");
    }
    assert!(refusal(SettingsField::DefaultColumnFraction, "not a number").contains("number"));
    let message = refusal(SettingsField::ShortcutNewTerminal, "Ctrl+");
    assert!(!message.contains('_'), "{message} quotes a settings key");
    assert!(message.ends_with('.'), "{message} is not a sentence");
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
        assert_eq!(draft, SettingsDraft::from_settings(&updated));
        let SettingsDecision::Persist(reverted) = settings_update(&updated, field, "false") else {
            panic!("turning an experiment off must request persistence");
        };
        assert_eq!(reverted, settings);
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
        (saved.max_hot_cards, saved.hibernation_delay_ms),
        (72, 12345)
    );
    let defaults = AppSettings::default();
    for (field, value) in [
        (SettingsField::FocusFollowsMouse, "false"),
        (SettingsField::AppTheme, "nord"),
        (SettingsField::UiScale, "1.125"),
        (SettingsField::TerminalLineHeight, "1.4"),
        (SettingsField::TerminalScrollSpeed, "1.1"),
        (SettingsField::TerminalPadding, "5"),
        (SettingsField::TerminalScrollSize, "4"),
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
        (SettingsField::CandidatesEnabled, "false"),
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
fn long_sidebar_titles_are_chosen_by_name() {
    let settings = AppSettings::default();
    let field = SettingsField::SidebarTitles;
    assert_eq!(field.label(), "Long titles in the sidebar");
    assert_eq!(field.category(), SettingsCategory::Appearance);
    assert_eq!(
        settings_update(&settings, field, "two_lines"),
        SettingsDecision::Unchanged
    );
    let SettingsDecision::Persist(updated) = settings_update(&settings, field, "one_line") else {
        panic!("one line is a choice");
    };
    assert_eq!(updated.sidebar_titles, settings::SidebarTitles::OneLine);
    assert!(!matches!(
        settings_update(&settings, field, "three_lines"),
        SettingsDecision::Persist(_)
    ));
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
