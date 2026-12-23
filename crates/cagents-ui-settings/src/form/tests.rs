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
fn panes_side_by_side_takes_the_whole_count_the_stepper_writes() {
    let settings = AppSettings::default();
    // The stepper writes three decimals; the default reads as unchanged.
    assert_eq!(
        settings_update(&settings, SettingsField::PanesSideBySide, "6.000"),
        SettingsDecision::Unchanged
    );
    for (value, count) in [("4.000", 4), ("8", 8), ("2.000", 2)] {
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
            "Scroll size must be 1–10 lines.",
        ),
        (
            SettingsField::TerminalScrollSize,
            "lots",
            "Scroll size must be 1–10 lines.",
        ),
        (
            SettingsField::TerminalScrollbackMib,
            "1025",
            "Scrollback must be 0–1,024 MiB.",
        ),
        (
            SettingsField::TerminalFontFamily,
            long_family.as_str(),
            "Font family must be at most 128 bytes.",
        ),
        (
            SettingsField::ManagedWorktreeDirectory,
            " ",
            "Enter a directory for managed worktrees.",
        ),
        (
            SettingsField::MaxHotCards,
            "0",
            "Maximum hot panes must be a whole number, at least 1.",
        ),
        (
            SettingsField::PanesSideBySide,
            "9",
            "Panes side by side must be 2–8 panes.",
        ),
        (
            SettingsField::PanesSideBySide,
            "1",
            "Panes side by side must be 2–8 panes.",
        ),
        (
            SettingsField::PanesSideBySide,
            "4.5",
            "Panes side by side must be 2–8 panes.",
        ),
        (
            SettingsField::PanesSideBySide,
            "-3",
            "Panes side by side must be 2–8 panes.",
        ),
        (
            SettingsField::PanesSideBySide,
            "lots",
            "Panes side by side must be 2–8 panes.",
        ),
    ] {
        assert_eq!(refusal(field, value), explanation, "{value:?}");
    }
    assert!(refusal(SettingsField::DefaultColumnFraction, "not a number").contains("number"));
    for message in [
        refusal(SettingsField::MaxHotCards, "0"),
        refusal(SettingsField::HibernationDelayMs, "-1"),
        refusal(SettingsField::ShortcutNewTerminal, "Ctrl+"),
    ] {
        assert!(!message.contains('_'), "{message} quotes a settings key");
        assert!(message.ends_with('.'), "{message} is not a sentence");
    }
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
