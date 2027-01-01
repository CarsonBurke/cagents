use super::*;

#[test]
fn portable_permissions_resolve_without_escalating_and_respect_ceilings() {
    for name in PortablePermission::NAMES {
        let level = PortablePermission::parse(name).expect(name);
        assert_eq!(level.name(), name);
        for provider in Provider::ALL {
            match level.resolve(provider) {
                Ok(mode) => {
                    assert!(
                        provider.check_permission_mode(mode).is_ok(),
                        "{provider:?} rejected {mode:?} for {name}"
                    );
                    let parsed = Mode::parse(provider, mode)
                        .unwrap_or_else(|| panic!("{provider:?} mode {mode:?} not rankable"));
                    assert_eq!(
                        parsed.tier(),
                        level.tier(),
                        "{provider:?} {name} -> {mode:?} changed tier"
                    );
                }
                Err(message) => {
                    assert!(
                        matches!(
                            (level, provider),
                            (PortablePermission::ReadOnly, Provider::Omp | Provider::Vibe)
                                | (PortablePermission::Edit, Provider::Muse)
                                | (_, Provider::OpenCode)
                        ),
                        "unexpected refusal for {provider:?} {name}: {message}"
                    );
                }
            }
        }
    }
    assert_eq!(
        PortablePermission::parse("FULL"),
        Some(PortablePermission::Full)
    );
    assert_eq!(PortablePermission::parse("unknown"), None);

    // Every agent that only reads can start another that does.
    for (provider, mode) in [
        (Provider::Claude, READ_ONLY),
        (Provider::Claude, "plan"),
        (Provider::Codex, "untrusted/read-only"),
        (Provider::Codex, "on-request/read-only"),
        (Provider::Muse, crate::agent::muse::READ_ONLY),
    ] {
        let ceiling = Ceiling::confirmed(provider, Some(mode));
        for child in [
            Provider::Claude,
            Provider::Codex,
            Provider::Antigravity,
            Provider::Muse,
        ] {
            let named = PortablePermission::ReadOnly.resolve(child).unwrap();
            assert_eq!(
                ceiling.child(child, Some(named)).as_deref(),
                Ok(named),
                "{provider:?} {mode} starting {child:?}"
            );
        }
    }

    // Translated modes remain bound by the caller's ceiling.
    let ask_ceiling = Ceiling::confirmed(Provider::Claude, Some("default"));
    let codex_full = PortablePermission::Full.resolve(Provider::Codex).unwrap();
    assert!(
        ask_ceiling
            .child(Provider::Codex, Some(codex_full))
            .is_err()
    );

    let full_ceiling = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    assert_eq!(
        full_ceiling
            .child(Provider::Codex, Some(codex_full))
            .unwrap(),
        "never/danger-full-access"
    );
}

#[test]
fn muse_portable_permissions_cover_acp_and_terminal_launch_paths() {
    use crate::agent::muse::READ_ONLY as MUSE_READ_ONLY;
    use crate::chat::{apply_acp_permission_mode, apply_terminal_permission_mode};
    use crate::model::LaunchRecipe;

    assert_eq!(
        PortablePermission::ReadOnly.resolve(Provider::Muse),
        Ok(MUSE_READ_ONLY)
    );
    assert_eq!(
        PortablePermission::Ask.resolve(Provider::Muse),
        Ok("manual")
    );
    assert_eq!(
        PortablePermission::Full.resolve(Provider::Muse),
        Ok("bypassPermissions")
    );
    let edit_err = PortablePermission::Edit
        .resolve(Provider::Muse)
        .unwrap_err();
    assert!(
        edit_err.contains("edit-only"),
        "Edit must remain explicitly refused for Muse: {edit_err}"
    );

    let blank = || LaunchRecipe {
        program: "muse".into(),
        arguments: Vec::new(),
        working_directory: "/work".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };

    // ACP launch path: ReadOnly maps to dontAsk + --disable-write --disable-shell.
    let mut acp_ro = blank();
    assert!(apply_acp_permission_mode(
        &mut acp_ro,
        Provider::Muse,
        MUSE_READ_ONLY
    ));
    assert_eq!(
        acp_ro.arguments,
        [
            "--approval-mode",
            "dontAsk",
            "--disable-write",
            "--disable-shell"
        ]
    );

    // ACP launch path: Ask -> untrusted, Full -> never.
    let mut acp_ask = blank();
    assert!(apply_acp_permission_mode(
        &mut acp_ask,
        Provider::Muse,
        "manual"
    ));
    assert_eq!(acp_ask.arguments, ["--approval-mode", "untrusted"]);

    let mut acp_full = blank();
    assert!(apply_acp_permission_mode(
        &mut acp_full,
        Provider::Muse,
        "bypassPermissions"
    ));
    assert_eq!(acp_full.arguments, ["--approval-mode", "never"]);

    // Terminal handoff path: Ask and Full translate cleanly; ReadOnly is explicitly refused
    // because Muse's TUI has no `denyUnmatched`/`dontAsk` mode.
    let mut term_ask = blank();
    assert!(apply_terminal_permission_mode(&mut term_ask, Provider::Muse, Some("manual")).is_ok());
    assert_eq!(term_ask.arguments, ["--approval-mode", "untrusted"]);

    let mut term_full = blank();
    assert!(
        apply_terminal_permission_mode(&mut term_full, Provider::Muse, Some("bypassPermissions"))
            .is_ok()
    );
    assert_eq!(term_full.arguments, ["--approval-mode", "never"]);

    let mut term_ro = blank();
    assert!(
        apply_terminal_permission_mode(&mut term_ro, Provider::Muse, Some(MUSE_READ_ONLY)).is_err()
    );
}

#[test]
fn a_stated_ceiling_reads_back_as_the_same_ceiling() {
    let providers = [
        Provider::Omp,
        Provider::Claude,
        Provider::Codex,
        Provider::Antigravity,
        Provider::Muse,
        Provider::OpenCode,
        Provider::Vibe,
    ];
    let mut ceilings = vec![Ceiling::unknown()];
    for provider in providers {
        ceilings.push(Ceiling {
            provider: Some(provider),
            mode: None,
            capped: None,
            reported: None,
            sandbox: None,
            provider_sandbox: false,
            unproven_origin: false,
            keeps_sandbox: KeepsSandbox::No,
        });
        let modes = provider
            .permission_modes()
            .iter()
            .filter_map(|mode| Mode::parse(provider, mode));
        for mode in Mode::strictest(provider).into_iter().chain(modes) {
            ceilings.push(Ceiling {
                provider: Some(provider),
                mode: Some(mode),
                capped: None,
                reported: None,
                sandbox: None,
                provider_sandbox: false,
                unproven_origin: false,
                keeps_sandbox: KeepsSandbox::No,
            });
        }
    }
    // Antigravity's bypass switch.
    ceilings.push(Ceiling {
        provider: Some(Provider::Antigravity),
        mode: Some(Mode::Acp(Claude::BypassPermissions, BYPASS)),
        capped: None,
        reported: None,
        sandbox: None,
        provider_sandbox: false,
        unproven_origin: false,
        keeps_sandbox: KeepsSandbox::No,
    });
    for ceiling in ceilings {
        assert_eq!(
            Ceiling::from_stated(&ceiling.stated()).as_ref(),
            Ok(&ceiling),
            "{ceiling:?}"
        );
    }
    for unreadable in [
        StatedCeiling {
            provider: Some(Provider::Codex),
            mode: Some("never".into()),
        },
        StatedCeiling {
            provider: None,
            mode: Some("bypassPermissions".into()),
        },
        StatedCeiling {
            provider: Some(Provider::Claude),
            mode: Some("yolo".into()),
        },
    ] {
        assert!(Ceiling::from_stated(&unreadable).is_err(), "{unreadable:?}");
    }
}

#[test]
fn every_rankable_mode_reaches_its_tier() {
    use Tier::*;
    for (provider, mode, tier) in [
        (Provider::Claude, "dontAsk/read-only", ReadOnly),
        (Provider::Claude, "plan", ReadOnly),
        (Provider::Claude, "dontAsk", Ask),
        (Provider::Claude, "default", Ask),
        (Provider::Claude, "manual", Ask),
        (Provider::Claude, "acceptEdits", AutoEdit),
        (Provider::Claude, "auto", AutoRun),
        (Provider::Claude, "bypassPermissions", Full),
        (Provider::Codex, "untrusted/read-only", ReadOnly),
        (Provider::Codex, "on-request/read-only", ReadOnly),
        (Provider::Codex, "on-failure/read-only", ReadOnly),
        (Provider::Codex, "never/read-only", ReadOnly),
        (Provider::Codex, "untrusted/workspace-write", Ask),
        (Provider::Codex, "on-request/workspace-write", AutoEdit),
        (Provider::Codex, "on-failure/workspace-write", AutoEdit),
        (Provider::Codex, "never/workspace-write", AutoEdit),
        (Provider::Codex, "untrusted/danger-full-access", Ask),
        (Provider::Codex, "on-request/danger-full-access", Full),
        (Provider::Codex, "on-failure/danger-full-access", Full),
        (Provider::Codex, "never/danger-full-access", Full),
        (Provider::Omp, "always-ask", Ask),
        (Provider::Omp, "write", AutoEdit),
        (Provider::Omp, "yolo", Full),
        (Provider::Antigravity, "plan", ReadOnly),
        (Provider::Antigravity, "default", Ask),
        (Provider::Antigravity, "acceptEdits", AutoEdit),
        (Provider::Antigravity, "accept-edits", AutoEdit),
        (Provider::Antigravity, "auto", AutoRun),
        (Provider::Muse, "dontAsk/read-only", ReadOnly),
        (Provider::Muse, "dontAsk", Ask),
        (Provider::Muse, "manual", Ask),
        (Provider::Muse, "untrusted", Ask),
        (Provider::Muse, "auto", AutoRun),
        (Provider::Muse, "on-request", AutoRun),
        (Provider::Muse, "bypassPermissions", Full),
        (Provider::Muse, "never", Full),
    ] {
        assert_eq!(
            Mode::parse(provider, mode).map(Mode::tier),
            Some(tier),
            "{provider:?} {mode}"
        );
    }
}

#[test]
fn modes_cagents_cannot_rank_are_not_modes() {
    for (provider, mode) in [
        (Provider::Claude, "Default"),
        (Provider::Claude, "yolo"),
        (Provider::Claude, ""),
        (Provider::Codex, "on-request"),
        (Provider::Codex, "yolo"),
        (Provider::Codex, "never/full"),
        (Provider::Codex, "sometimes/read-only"),
        (Provider::Omp, "Write"),
        (Provider::Antigravity, "yolo"),
        (Provider::Muse, "default"),
        (Provider::Muse, "acceptEdits"),
        (Provider::Muse, "plan"),
    ] {
        assert_eq!(Mode::parse(provider, mode), None, "{provider:?} {mode}");
    }
}

/// Every mode this module names is one its provider takes, so a pinned
/// or inherited mode always launches.
#[test]
fn every_named_mode_is_one_its_provider_takes() {
    for provider in Provider::ALL {
        for mode in Mode::strictest(provider) {
            assert_eq!(
                provider.check_permission_mode(&mode.name()),
                Ok(()),
                "{provider:?} {mode:?}"
            );
        }
    }
    for sandbox in [
        Sandbox::ReadOnly,
        Sandbox::WorkspaceWrite,
        Sandbox::DangerFullAccess,
    ] {
        assert!(
            Provider::Codex
                .permission_sandboxes()
                .contains(&sandbox.name())
        );
    }
    assert_eq!(Provider::Codex.permission_sandboxes().len(), 3);
    // A Muse child of a Claude agent is pinned to its tier, and a Muse
    // agent's own mode is inherited by its own name.
    assert_eq!(
        Ceiling::confirmed(Provider::Claude, Some("default"))
            .child(Provider::Muse, None)
            .as_deref(),
        Ok("manual")
    );
    let claude = Ceiling::confirmed(Provider::Claude, Some("acceptEdits"));
    assert_eq!(claude.child(Provider::Muse, None).as_deref(), Ok("manual"));
    assert!(claude.child(Provider::Muse, Some("never")).is_err());
    assert_eq!(
        claude.child(Provider::Muse, Some("untrusted")).as_deref(),
        Ok("untrusted")
    );
    assert!(
        Ceiling::confirmed(Provider::Claude, Some("plan"))
            .child(Provider::Muse, None)
            .is_err()
    );
    let muse = Ceiling::confirmed(Provider::Muse, Some("bypassPermissions"));
    assert_eq!(muse.tier(), Tier::AutoEdit);
    assert!(!muse.may_approve());
    assert_eq!(
        muse.child(Provider::Muse, None).as_deref(),
        Ok("bypassPermissions")
    );
    assert!(
        muse.child(Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert_eq!(
        muse.child(Provider::Claude, Some("acceptEdits")).as_deref(),
        Ok("acceptEdits")
    );
}

#[test]
fn native_conversations_confirm_their_modes() {
    for (provider, mode, tier) in [
        (Provider::Claude, Some("plan"), Tier::ReadOnly),
        (Provider::Claude, Some("acceptEdits"), Tier::AutoEdit),
        (Provider::Claude, Some("bypassPermissions"), Tier::Full),
        (Provider::Claude, Some("auto"), Tier::AutoRun),
        (Provider::Claude, Some("dontAsk"), Tier::Ask),
        (Provider::Claude, Some("yolo"), Tier::Ask),
        (Provider::Claude, None, Tier::Ask),
        (Provider::Codex, Some("readOnly"), Tier::ReadOnly),
        (Provider::Codex, Some("workspaceWrite"), Tier::AutoEdit),
        (Provider::Codex, Some("yolo"), Tier::Full),
        // A pair that isn't a named mode, as its thread names it.
        (
            Provider::Codex,
            Some("on-request/danger-full-access"),
            Tier::Full,
        ),
        (
            Provider::Codex,
            Some("never/workspace-write"),
            Tier::AutoEdit,
        ),
        (Provider::Codex, Some("untrusted/read-only"), Tier::ReadOnly),
        (Provider::Codex, None, Tier::Ask),
        (Provider::Antigravity, Some("acceptEdits"), Tier::AutoEdit),
        (Provider::Antigravity, Some("auto"), Tier::AutoRun),
        (Provider::Antigravity, Some("yolo"), Tier::Ask),
        // Its native chat confirms its bypass switch by its meaning.
        (Provider::Antigravity, Some("bypassPermissions"), Tier::Full),
        (Provider::Muse, Some("dontAsk"), Tier::Ask),
        // Confirmed Muse sessions keep Muse's sandbox, capping at AutoEdit (#7872).
        (Provider::Muse, Some("auto"), Tier::AutoEdit),
        (Provider::Muse, Some("bypassPermissions"), Tier::AutoEdit),
    ] {
        assert_eq!(
            Ceiling::confirmed(provider, mode).tier(),
            tier,
            "{provider:?} {mode:?}"
        );
    }
}

#[test]
fn a_child_of_the_same_provider_compares_exactly() {
    let claude = |mode| Ceiling::confirmed(Provider::Claude, Some(mode));
    let child = |ceiling: &Ceiling, mode| ceiling.child(Provider::Claude, Some(mode));
    assert_eq!(child(&claude("default"), "plan").as_deref(), Ok("plan"));
    assert_eq!(child(&claude("default"), "manual").as_deref(), Ok("manual"));
    assert_eq!(
        child(&claude("default"), "bypassPermissions"),
        Err(
            "This agent runs in default mode, so it can't start a child in bypassPermissions. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
                .into()
        )
    );
    assert!(child(&claude("default"), "acceptEdits").is_err());
    assert!(child(&claude("acceptEdits"), "acceptEdits").is_ok());
    assert!(child(&claude("bypassPermissions"), "bypassPermissions").is_ok());
    // Each mode allows every stricter one and none looser.
    let order = [
        "dontAsk/read-only",
        "plan",
        "dontAsk",
        "default",
        "acceptEdits",
        "auto",
        "bypassPermissions",
    ];
    for (lead, own) in order.iter().enumerate() {
        for (other, requested) in order.iter().enumerate() {
            assert_eq!(
                child(&claude(own), requested).is_ok(),
                other <= lead,
                "{own} starting {requested}"
            );
        }
    }
    for unrankable in ["Default", "--dangerously-skip-permissions"] {
        assert_eq!(
            child(&claude("bypassPermissions"), unrankable),
            Err(format!(
                "cagents can't compare Claude Code mode {unrankable} with this agent's own, so an agent can't start a child in it; start it yourself."
            ))
        );
    }

    // Codex compares the approval policy and the sandbox each.
    let codex = |mode| Ceiling::confirmed(Provider::Codex, Some(mode));
    let child = |ceiling: &Ceiling, mode| ceiling.child(Provider::Codex, Some(mode));
    assert_eq!(
        child(&codex("workspaceWrite"), "untrusted").as_deref(),
        Ok("untrusted/workspace-write")
    );
    assert_eq!(
        child(&codex("workspaceWrite"), "on-failure").as_deref(),
        Ok("on-failure/workspace-write")
    );
    assert_eq!(
        child(&codex("workspaceWrite"), "on-request/read-only").as_deref(),
        Ok("on-request/read-only")
    );
    assert_eq!(
        child(&codex("workspaceWrite"), "never"),
        Err("This agent runs in on-request/workspace-write mode, so it can't start a child in never/workspace-write. Without --permission-mode it starts in on-request/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    assert!(child(&codex("workspaceWrite"), "on-request/danger-full-access").is_err());
    // Never leaving the sandbox does not make a read-only one writable.
    assert!(child(&codex("readOnly"), "never").is_err());
    assert!(child(&codex("yolo"), "never/danger-full-access").is_ok());
}

#[cfg(feature = "host")]
#[test]
fn a_saved_command_refusal_names_its_creator() {
    let requester = Ceiling::confirmed(Provider::Claude, Some("acceptEdits"));
    let creator = Ceiling::confirmed(Provider::Claude, Some("plan"));
    assert_eq!(
        requester.child_within_both(&creator, Provider::Claude, Some("acceptEdits")),
        Err("The command's creator runs in plan mode. This command cannot use Claude Code mode acceptEdits within its creator's permission ceiling.".into())
    );
    assert_eq!(
        requester
            .child_within_both(&creator, Provider::Claude, None)
            .as_deref(),
        Ok("plan")
    );
}

#[cfg(feature = "host")]
#[test]
fn an_approval_only_codex_command_uses_the_stricter_default_sandbox() {
    let requester = Ceiling::confirmed(Provider::Codex, Some("yolo"));
    let creator = Ceiling::confirmed(Provider::Codex, Some("readOnly"));
    for (requester, creator) in [(&requester, &creator), (&creator, &requester)] {
        assert_eq!(
            requester
                .child_within_both(creator, Provider::Codex, Some("on-request"))
                .as_deref(),
            Ok("on-request/read-only")
        );
    }
    assert_eq!(
        requester.child_within_both(
            &creator,
            Provider::Codex,
            Some("on-request/workspace-write")
        ),
        Err("The command's creator runs in on-request/read-only mode. This command cannot use Codex mode on-request/workspace-write within its creator's permission ceiling.".into())
    );
    assert_eq!(
        requester.child_within_both(&creator, Provider::Codex, Some("never")),
        Err("The command's creator runs in on-request/read-only mode. This command cannot use Codex mode never/read-only within its creator's permission ceiling.".into())
    );
}

/// Under Codex's `on-failure` only the person ever answers, and its own
/// reviewer can under `on-request`, which allows as much.
#[cfg(feature = "host")]
#[test]
fn a_codex_command_keeps_the_person_answering_for_either_agent() {
    let codex = |mode| Ceiling::confirmed(Provider::Codex, Some(mode));
    let on_failure = codex("on-failure/workspace-write");
    let on_request = codex("on-request/workspace-write");
    for (requester, creator) in [(&on_failure, &on_request), (&on_request, &on_failure)] {
        let child = |mode| requester.child_within_both(creator, Provider::Codex, mode);
        for mode in [None, Some("on-request"), Some("on-request/workspace-write")] {
            assert_eq!(
                child(mode).as_deref(),
                Ok("on-failure/workspace-write"),
                "{mode:?}"
            );
        }
        // Nothing but that policy changes.
        assert_eq!(
            child(Some("on-request/read-only")).as_deref(),
            Ok("on-failure/read-only")
        );
        assert_eq!(
            child(Some("untrusted")).as_deref(),
            Ok("untrusted/workspace-write")
        );
        assert!(child(Some("never")).is_err());
    }
    // Also where the mode is neither agent's own.
    for (requester, creator) in [
        (&on_failure, &codex("on-request/read-only")),
        (&codex("on-request/read-only"), &on_failure),
    ] {
        assert_eq!(
            requester
                .child_within_both(creator, Provider::Codex, None)
                .as_deref(),
            Ok("on-failure/read-only")
        );
    }
    let asks = on_request.child_within_both(&on_request, Provider::Codex, None);
    assert_eq!(asks.as_deref(), Ok("on-request/workspace-write"));
}

#[test]
fn an_omitted_mode_is_inherited_from_the_same_provider() {
    for (provider, mode, inherited) in [
        (Provider::Claude, "plan", "plan"),
        (Provider::Claude, "bypassPermissions", "bypassPermissions"),
        (Provider::Codex, "readOnly", "on-request/read-only"),
        (Provider::Codex, "yolo", "never/danger-full-access"),
    ] {
        assert_eq!(
            Ceiling::confirmed(provider, Some(mode))
                .child(provider, None)
                .as_deref(),
            Ok(inherited),
            "{provider:?} {mode}"
        );
    }
}

#[test]
fn another_provider_compares_and_pins_on_the_tier() {
    let claude = |mode| Ceiling::confirmed(Provider::Claude, Some(mode));
    for (mode, pinned) in [
        ("plan", "untrusted/read-only"),
        ("default", "untrusted/workspace-write"),
        ("acceptEdits", "on-request/workspace-write"),
        // Codex has nothing between leaving its sandbox unasked and
        // nothing asking, so `auto` keeps the sandbox.
        ("auto", "on-request/workspace-write"),
        // Where nothing asks, nothing asks of the child either.
        ("bypassPermissions", "never/danger-full-access"),
    ] {
        assert_eq!(
            claude(mode).child(Provider::Codex, None).as_deref(),
            Ok(pinned),
            "{mode}"
        );
    }
    assert_eq!(
        claude("default").child(Provider::Codex, Some("never")),
        Err("This agent runs in default mode, so it can't start a Codex child in never/workspace-write. Without --permission-mode it starts in untrusted/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    assert_eq!(
        claude("default")
            .child(Provider::Codex, Some("untrusted"))
            .as_deref(),
        Ok("untrusted/workspace-write")
    );
    assert_eq!(
        claude("bypassPermissions")
            .child(Provider::Codex, Some("never/danger-full-access"))
            .as_deref(),
        Ok("never/danger-full-access")
    );
    assert_eq!(
        claude("plan")
            .child(Provider::Codex, Some("never"))
            .as_deref(),
        Ok("never/read-only")
    );

    let codex = |mode| Ceiling::confirmed(Provider::Codex, Some(mode));
    for (mode, pinned) in [
        ("readOnly", "plan"),
        ("workspaceWrite", "acceptEdits"),
        ("yolo", "bypassPermissions"),
    ] {
        assert_eq!(
            codex(mode).child(Provider::Claude, None).as_deref(),
            Ok(pinned),
            "{mode}"
        );
    }
    assert!(
        codex("workspaceWrite")
            .child(Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert!(
        codex("yolo")
            .child(Provider::Claude, Some("bypassPermissions"))
            .is_ok()
    );
    // Oh My Pi has nothing read-only to pin.
    assert_eq!(
        claude("plan").child(Provider::Omp, None),
        Err("This agent runs in plan mode, and Oh My Pi has no mode that strict, so it can't start one.".into())
    );
}

/// An omitted mode carries the lead's tier to every other provider: the
/// child gets its provider's mode for that tier, or the nearest stricter
/// one it has.
#[test]
fn an_omitted_mode_carries_the_lead_s_tier_to_each_provider() {
    let none = "";
    // Lead, then its Claude, Codex, Antigravity, Muse and Oh My Pi child;
    // an empty one is a provider with no mode that strict.
    for ((provider, mode), [claude, codex, antigravity, muse, omp]) in [
        (
            (Provider::Claude, "plan"),
            ["plan", "untrusted/read-only", "plan", none, none],
        ),
        (
            (Provider::Claude, "default"),
            [
                "default",
                "untrusted/workspace-write",
                "default",
                "manual",
                "always-ask",
            ],
        ),
        (
            (Provider::Claude, "acceptEdits"),
            [
                "acceptEdits",
                "on-request/workspace-write",
                "acceptEdits",
                "manual",
                "always-ask",
            ],
        ),
        (
            (Provider::Claude, "auto"),
            [
                "auto",
                "on-request/workspace-write",
                "auto",
                "auto",
                "always-ask",
            ],
        ),
        (
            (Provider::Claude, "bypassPermissions"),
            [
                "bypassPermissions",
                "never/danger-full-access",
                "bypassPermissions",
                "bypassPermissions",
                "yolo",
            ],
        ),
        (
            (Provider::Codex, "readOnly"),
            ["plan", "on-request/read-only", "plan", none, none],
        ),
        (
            (Provider::Codex, "workspaceWrite"),
            [
                "acceptEdits",
                "on-request/workspace-write",
                "acceptEdits",
                "manual",
                "always-ask",
            ],
        ),
        (
            (Provider::Codex, "yolo"),
            [
                "bypassPermissions",
                "never/danger-full-access",
                "bypassPermissions",
                "bypassPermissions",
                "yolo",
            ],
        ),
        (
            (Provider::Antigravity, "auto"),
            [
                "acceptEdits",
                "on-request/workspace-write",
                "auto",
                "auto",
                "always-ask",
            ],
        ),
        (
            // Muse's default sandbox caps cross-provider children at AutoEdit
            // while keeping its own mode for same-sandbox Muse children (#7872).
            (Provider::Muse, "bypassPermissions"),
            [
                "acceptEdits",
                "on-request/workspace-write",
                "acceptEdits",
                "bypassPermissions",
                "always-ask",
            ],
        ),
        (
            (Provider::Omp, "yolo"),
            [
                "bypassPermissions",
                "never/danger-full-access",
                "bypassPermissions",
                "bypassPermissions",
                "yolo",
            ],
        ),
        (
            (Provider::Omp, "write"),
            [
                "acceptEdits",
                "on-request/workspace-write",
                "acceptEdits",
                "manual",
                "write",
            ],
        ),
        (
            (Provider::Omp, "always-ask"),
            [
                "default",
                "untrusted/workspace-write",
                "default",
                "manual",
                "always-ask",
            ],
        ),
    ] {
        let lead = Ceiling::confirmed(provider, Some(mode));
        for (child, expected) in [
            (Provider::Claude, claude),
            (Provider::Codex, codex),
            (Provider::Antigravity, antigravity),
            (Provider::Muse, muse),
            (Provider::Omp, omp),
        ] {
            assert_eq!(
                lead.child(child, None).ok().as_deref(),
                (!expected.is_empty()).then_some(expected),
                "{provider:?} {mode} starting {child:?}"
            );
        }
    }
    // An Antigravity conversation with permissions bypassed, as its
    // native chat confirms it, gives a child its own bypass, or any mode
    // of any provider (#7753).
    let switch = Ceiling::confirmed(Provider::Antigravity, Some(BYPASS));
    assert_eq!(switch.tier(), Tier::Full);
    assert_eq!(
        switch.child(Provider::Antigravity, None).as_deref(),
        Ok(BYPASS)
    );
    for (provider, requested) in [
        (Provider::Antigravity, "auto"),
        (Provider::Antigravity, BYPASS),
        (Provider::Claude, "auto"),
        (Provider::Claude, "bypassPermissions"),
        (Provider::Codex, "never/danger-full-access"),
    ] {
        assert_eq!(
            switch.child(provider, Some(requested)).as_deref(),
            Ok(requested),
            "{provider:?} {requested}"
        );
    }
    assert_eq!(
        switch.child(Provider::Codex, None).as_deref(),
        Ok("never/danger-full-access")
    );
    // Nothing short of nothing asking gives an Antigravity child its
    // bypass.
    assert!(
        Ceiling::confirmed(Provider::Claude, Some("auto"))
            .child(Provider::Antigravity, Some(BYPASS))
            .is_err()
    );
    // A Codex policy named alone, from a lead of another provider,
    // keeps the workspace sandbox however loose the lead is: a stricter
    // policy asked for is not a request to leave the sandbox.
    let bypass = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    for (requested, resolved) in [
        ("untrusted", "untrusted/workspace-write"),
        ("on-request", "on-request/workspace-write"),
        ("never", "never/workspace-write"),
        ("never/danger-full-access", "never/danger-full-access"),
    ] {
        assert_eq!(
            bypass.child(Provider::Codex, Some(requested)).as_deref(),
            Ok(resolved),
            "{requested}"
        );
    }
    assert_eq!(
        Ceiling::confirmed(Provider::Claude, Some("plan"))
            .child(Provider::Codex, Some("untrusted"))
            .as_deref(),
        Ok("untrusted/read-only")
    );
}

/// Whatever the lead and the child's provider, an omitted mode is the
/// highest the child's provider has within the lead's tier, and the
/// lead could have asked for it.
#[test]
fn an_omitted_mode_never_exceeds_the_lead() {
    use Approval::*;
    use Sandbox::*;
    let mut leads = vec![
        Ceiling::unknown(),
        // Antigravity's bypass switch, and a mode cagents can't rank.
        Ceiling {
            provider: Some(Provider::Antigravity),
            mode: Some(Mode::Acp(Claude::BypassPermissions, BYPASS)),
            capped: None,
            reported: None,
            sandbox: None,
            provider_sandbox: false,
            unproven_origin: false,
            keeps_sandbox: KeepsSandbox::No,
        },
        Ceiling::confirmed(Provider::Omp, Some("write")),
    ];
    // Every Codex approval and sandbox pair.
    for approval in [Untrusted, OnRequest, OnFailure, Never] {
        for sandbox in [ReadOnly, WorkspaceWrite, DangerFullAccess] {
            leads.push(Ceiling {
                provider: Some(Provider::Codex),
                mode: Some(Mode::Codex(approval, sandbox)),
                capped: None,
                reported: None,
                sandbox: None,
                provider_sandbox: false,
                unproven_origin: false,
                keeps_sandbox: KeepsSandbox::No,
            });
        }
    }
    for provider in Provider::ALL {
        leads.push(Ceiling {
            provider: Some(provider),
            mode: None,
            capped: None,
            reported: None,
            sandbox: None,
            provider_sandbox: false,
            unproven_origin: false,
            keeps_sandbox: KeepsSandbox::No,
        });
        let named = provider
            .permission_modes()
            .iter()
            .chain(provider.permission_mode_aliases())
            .filter_map(|mode| Mode::parse(provider, mode));
        for mode in Mode::strictest(provider).into_iter().chain(named) {
            leads.push(Ceiling {
                provider: Some(provider),
                mode: Some(mode),
                capped: None,
                reported: None,
                sandbox: None,
                provider_sandbox: false,
                unproven_origin: false,
                keeps_sandbox: KeepsSandbox::No,
            });
        }
    }
    for lead in &leads {
        for provider in Provider::ALL {
            let Ok(omitted) = lead.child(provider, None) else {
                // Only when the provider has nothing that strict.
                assert!(
                    Mode::strictest(provider)
                        .iter()
                        .all(|mode| mode.reach(provider) > lead.tier()),
                    "{lead:?} starting {provider:?}"
                );
                continue;
            };
            let mode = Mode::parse(provider, &omitted).expect("a pinned mode parses");
            assert!(mode.tier() <= lead.tier(), "{lead:?} starting {provider:?}");
            if let Some(own) = lead.mode.filter(|_| lead.provider == Some(provider)) {
                assert!(mode.within(own), "{lead:?} starting {provider:?}");
            }
            assert_eq!(
                lead.child(provider, Some(&omitted)).as_deref(),
                Ok(omitted.as_str()),
                "{lead:?} asking for {provider:?} {omitted}"
            );
            if lead.provider != Some(provider) {
                let highest = Mode::strictest(provider)
                    .iter()
                    .map(|mode| mode.reach(provider))
                    .filter(|reach| *reach <= lead.tier())
                    .max();
                assert_eq!(
                    Some(mode.reach(provider)),
                    highest,
                    "{lead:?} starting {provider:?}"
                );
            }
        }
    }
}

#[test]
fn a_refusal_names_the_mode_an_omitted_one_gives() {
    // An Antigravity lead in Auto-accept edits asking for Codex and
    // Claude children where nothing asks.
    let lead = Ceiling::confirmed(Provider::Antigravity, Some("acceptEdits"));
    assert_eq!(
        lead.child(Provider::Codex, Some("never/danger-full-access")),
        Err("This agent runs in acceptEdits mode, so it can't start a Codex child in never/danger-full-access. Without --permission-mode it starts in on-request/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    assert_eq!(
        lead.child(Provider::Claude, Some("bypassPermissions")),
        Err("This agent runs in acceptEdits mode, so it can't start a Claude Code child in bypassPermissions. Without --permission-mode it starts in acceptEdits, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    // An inherited mode that never asks is named without a person's
    // approval to offer.
    let never = Ceiling {
        provider: Some(Provider::Codex),
        mode: Some(Mode::Codex(Approval::Never, Sandbox::WorkspaceWrite)),
        capped: None,
        reported: None,
        sandbox: None,
        provider_sandbox: false,
        unproven_origin: false,
        keeps_sandbox: KeepsSandbox::No,
    };
    assert_eq!(
        never.child(Provider::Codex, Some("never/danger-full-access")),
        Err("This agent runs in never/workspace-write mode, so it can't start a child in never/danger-full-access. Without --permission-mode it starts in never/workspace-write. Only a person can start it in that mode.".into())
    );
    // With no mode to offer, only the person's remedy is named.
    assert_eq!(
        Ceiling::confirmed(Provider::Claude, Some("plan")).child(Provider::Omp, Some("yolo")),
        Err("This agent runs in plan mode, so it can't start an Oh My Pi child in yolo. Only a person can start it in that mode.".into())
    );
}

/// Loosening a lead's mode never tightens what it may start: an
/// Antigravity lead moved from accept-edits to auto keeps every child the
/// former allowed.
#[test]
fn an_antigravity_lead_in_auto_keeps_its_children() {
    let lead = Ceiling::confirmed(Provider::Antigravity, Some("auto"));
    let accept = Ceiling::confirmed(Provider::Antigravity, Some("acceptEdits"));
    assert_eq!(lead.tier(), Tier::AutoRun);
    for (provider, requested) in [
        (Provider::Antigravity, "plan"),
        (Provider::Antigravity, "default"),
        (Provider::Antigravity, "acceptEdits"),
        (Provider::Antigravity, "auto"),
        (Provider::Claude, "acceptEdits"),
        (Provider::Claude, "auto"),
        (Provider::Codex, "on-request/workspace-write"),
        (Provider::Codex, "never/workspace-write"),
    ] {
        assert_eq!(
            lead.child(provider, Some(requested)).as_deref(),
            Ok(requested),
            "{provider:?} {requested}"
        );
        if accept.child(provider, Some(requested)).is_ok() {
            assert!(lead.child(provider, Some(requested)).is_ok());
        }
    }
    // Its own mode is inherited, and another provider's pinned.
    assert_eq!(
        lead.child(Provider::Antigravity, None).as_deref(),
        Ok("auto")
    );
    assert_eq!(
        lead.child(Provider::Codex, None).as_deref(),
        Ok("on-request/workspace-write")
    );
    // Claude's `auto` may not be available to the child, so not `auto`.
    assert_eq!(
        lead.child(Provider::Claude, None).as_deref(),
        Ok("acceptEdits")
    );
    assert_eq!(lead.child(Provider::Muse, None).as_deref(), Ok("auto"));
    // Nothing where nothing asks, and accept-edits can't start auto.
    assert_eq!(
        lead.child(Provider::Codex, Some("never/danger-full-access")),
        Err("This agent runs in auto mode, so it can't start a Codex child in never/danger-full-access. Without --permission-mode it starts in on-request/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    assert!(
        lead.child(Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert!(
        lead.child(Provider::Muse, Some("bypassPermissions"))
            .is_err()
    );
    assert!(!lead.may_approve());
    // A mode that only accepts edits starts no agent that judges which
    // commands to run unasked, of any provider.
    for (provider, mode) in [
        (Provider::Antigravity, "acceptEdits"),
        (Provider::Claude, "acceptEdits"),
    ] {
        let accept = Ceiling::confirmed(provider, Some(mode));
        for child in [Provider::Antigravity, Provider::Claude, Provider::Muse] {
            assert!(
                accept.child(child, Some("auto")).is_err(),
                "{provider:?} {mode} starting {child:?} auto"
            );
        }
    }
    for mode in ["workspaceWrite", "readOnly"] {
        assert!(
            Ceiling::confirmed(Provider::Codex, Some(mode))
                .child(Provider::Claude, Some("auto"))
                .is_err()
        );
    }
}

/// A lead that denies what it isn't allowed asks no one, and its refusal
/// offers no person's approval for the mode it passes on.
#[test]
fn a_dont_ask_lead_passes_on_denial() {
    let lead = Ceiling::confirmed(Provider::Claude, Some("dontAsk"));
    assert_eq!(lead.tier(), Tier::Ask);
    assert_eq!(
        lead.child(Provider::Claude, Some("plan")).as_deref(),
        Ok("plan")
    );
    assert_eq!(
        lead.child(Provider::Claude, Some("default")),
        Err("This agent runs in dontAsk mode, so it can't start a child in default. Without --permission-mode it starts in dontAsk. Only a person can start it in that mode.".into())
    );
    // Another provider's child is pinned to one that asks a person.
    assert_eq!(
        lead.child(Provider::Codex, None).as_deref(),
        Ok("untrusted/workspace-write")
    );
}

/// A mode the provider reported but cagents can't rank counts as asking,
/// and the refusal names it rather than calling it unconfirmed.
#[test]
fn an_unrankable_reported_mode_is_named() {
    let lead = Ceiling::confirmed(Provider::Antigravity, Some("yolo"));
    assert_eq!(lead.tier(), Tier::Ask);
    assert_eq!(
        lead.child(Provider::Codex, Some("never/danger-full-access")),
        Err("This agent runs in yolo mode, which cagents can't rank, so it counts as asking for approval, and it can't start a Codex child in never/danger-full-access. Without --permission-mode it starts in untrusted/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    assert_eq!(
        lead.approval_refusal(),
        "This agent runs in yolo mode, which cagents can't rank, so it counts as asking for approval, and it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
    assert_eq!(
        lead.child(Provider::Antigravity, None).as_deref(),
        Ok("default")
    );
}

#[test]
fn a_session_of_unknown_mode_counts_as_asking() {
    let unknown = Ceiling::unknown();
    assert_eq!(unknown.tier(), Tier::Ask);
    assert!(!unknown.may_approve());
    assert_eq!(
        unknown.child(Provider::Claude, None).as_deref(),
        Ok("default")
    );
    assert_eq!(
        unknown.child(Provider::Codex, None).as_deref(),
        Ok("untrusted/workspace-write")
    );
    assert_eq!(
        unknown.child(Provider::Claude, Some("acceptEdits")),
        Err("This agent's own permission mode isn't confirmed, so it counts as asking for approval, and it can't start a Claude Code child in acceptEdits. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
    );
    assert!(unknown.child(Provider::Claude, Some("plan")).is_ok());
}

#[test]
fn only_a_session_where_nothing_asks_may_approve() {
    for (provider, mode, approves) in [
        (Provider::Claude, "default", false),
        (Provider::Claude, "acceptEdits", false),
        (Provider::Claude, "bypassPermissions", true),
        (Provider::Codex, "workspaceWrite", false),
        (Provider::Codex, "yolo", true),
    ] {
        assert_eq!(
            Ceiling::confirmed(provider, Some(mode)).may_approve(),
            approves,
            "{provider:?} {mode}"
        );
    }
    assert_eq!(
        Ceiling::confirmed(Provider::Claude, Some("default")).approval_refusal(),
        "This agent runs in default mode, so it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
}

/// A terminal or browser pane the daemon starts runs outside any sandbox,
/// so a session may start its own only when nothing confines it (#7855).
#[test]
fn only_a_sandbox_keeps_a_session_from_its_own_terminals() {
    for (provider, mode, sandbox) in [
        (Provider::Claude, "plan", None),
        (Provider::Claude, "default", None),
        (Provider::Claude, "acceptEdits", None),
        (Provider::Omp, "always-ask", None),
        (
            Provider::Muse,
            "bypassPermissions",
            Some("inside Muse's sandbox"),
        ),
        (Provider::Antigravity, "default", None),
        (Provider::Codex, "untrusted/danger-full-access", None),
        (
            Provider::Codex,
            "on-request/workspace-write",
            Some("inside Codex's workspace-write sandbox"),
        ),
        (
            Provider::Codex,
            "untrusted/read-only",
            Some("inside Codex's read-only sandbox"),
        ),
    ] {
        assert_eq!(
            Ceiling::confirmed(provider, Some(mode))
                .sandbox()
                .as_deref(),
            sandbox,
            "{provider:?} {mode}"
        );
    }
    // What can't be told may confine it.
    for unknown in [
        Ceiling::unknown(),
        Ceiling::confirmed(Provider::Codex, Some("sometimes")),
        Ceiling::confirmed(Provider::Antigravity, None),
    ] {
        assert!(
            unknown
                .sandbox()
                .is_some_and(|sandbox| sandbox.contains("may keep it in a sandbox")),
            "{unknown:?}"
        );
    }
    assert_eq!(Ceiling::confirmed(Provider::Claude, None).sandbox(), None);
}

/// An Antigravity terminal's sandbox is its `--sandbox` switch or its
/// account settings', and settings cagents can't read may turn it on.
#[cfg(feature = "host")]
#[test]
fn an_antigravity_terminal_s_sandbox_follows_its_switch_and_settings() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&root).unwrap();
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: [("HOME".into(), home.path().display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let sandbox = |arguments: &[&str]| Ceiling::launched(&recipe(arguments)).sandbox();
    assert_eq!(sandbox(&[]), None);
    assert_eq!(
        sandbox(&["--sandbox"]).as_deref(),
        Some("inside Antigravity's sandbox")
    );
    assert!(
        sandbox(&["--settings", "/elsewhere.json"])
            .is_some_and(|sandbox| sandbox.contains("couldn't read"))
    );
    let settings = root.join("settings.json");
    std::fs::write(&settings, r#"{"enableTerminalSandbox": false}"#).unwrap();
    assert_eq!(sandbox(&[]), None);
    std::fs::write(&settings, r#"{"enableTerminalSandbox": true}"#).unwrap();
    assert_eq!(
        sandbox(&[]).as_deref(),
        Some("inside Antigravity's sandbox")
    );
    std::fs::write(&settings, "{").unwrap();
    assert!(sandbox(&[]).is_some_and(|sandbox| sandbox.contains("couldn't read")));
    // A conversation names its sandbox on its command line.
    assert_eq!(
        Ceiling::conversation(
            Provider::Antigravity,
            Some("default"),
            &recipe(&["--sandbox"])
        )
        .sandbox()
        .as_deref(),
        Some("inside Antigravity's sandbox")
    );
}

/// cagents' read-only Claude mode is within every session's own, also one that
/// itself only reads. Whoever may start it could already start a Claude agent
/// that plans, which may do more.
#[test]
fn any_agent_may_start_a_claude_agent_that_only_reads() {
    let mut leads = vec![Ceiling::unknown()];
    for provider in Provider::ALL {
        leads.push(Ceiling::confirmed(provider, None));
        leads.extend(
            provider
                .permission_modes()
                .iter()
                .map(|mode| Ceiling::confirmed(provider, Some(mode))),
        );
    }
    for mode in ["never/read-only", "untrusted/read-only"] {
        let lead = Ceiling::confirmed(Provider::Codex, Some(mode));
        assert_eq!(lead.tier(), Tier::ReadOnly, "{mode}");
        leads.push(lead);
    }
    for lead in &leads {
        for asked in [READ_ONLY, "plan"] {
            assert_eq!(
                lead.child(Provider::Claude, Some(asked)).as_deref(),
                Ok(asked),
                "{lead:?}"
            );
        }
    }
    // It gives nothing looser itself, and nobody is started in it unasked.
    let reads = Ceiling::confirmed(Provider::Claude, Some(READ_ONLY));
    assert_eq!(Ceiling::from_stated(&reads.stated()).as_ref(), Ok(&reads));
    for (provider, mode) in [
        (Provider::Claude, "plan"),
        (Provider::Claude, "dontAsk"),
        (Provider::Codex, "untrusted/workspace-write"),
    ] {
        assert!(reads.child(provider, Some(mode)).is_err(), "{mode}");
    }
    let plan = Ceiling::confirmed(Provider::Claude, Some("plan"));
    assert_eq!(plan.child(Provider::Claude, None).as_deref(), Ok("plan"));
    let codex = Ceiling::confirmed(Provider::Codex, Some("never/read-only"));
    assert_eq!(codex.child(Provider::Claude, None).as_deref(), Ok("plan"));
    // Its process runs in `dontAsk`, which stands for no more than that.
    assert_eq!(asks(Provider::Claude, READ_ONLY), Some(false));
    assert!(!allows_no_more(Provider::Claude, READ_ONLY, "dontAsk"));
}

/// Claude Code has no mode named so: it refuses the option, and starts in
/// `default` where its environment or settings name it. So neither makes a
/// terminal one that only reads.
#[cfg(feature = "host")]
#[test]
fn a_launch_that_only_names_the_read_only_mode_does_not_only_read() {
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".claude");
    std::fs::create_dir(&settings).unwrap();
    std::fs::write(
        settings.join("settings.json"),
        r#"{"permissions":{"defaultMode":"dontAsk/read-only"}}"#,
    )
    .unwrap();
    let recipe = |arguments: &[&str], mode: Option<&str>| {
        let mut recipe = crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: home.path().into(),
            environment: [("HOME".into(), home.path().display().to_string())].into(),
            unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
        };
        match mode {
            Some(mode) => {
                recipe
                    .environment
                    .insert("CLAUDE_CODE_PERMISSION_MODE".into(), mode.into());
            }
            None => {
                recipe
                    .unset_environment
                    .insert("CLAUDE_CODE_PERMISSION_MODE".into());
            }
        }
        recipe
    };
    let plan = Ceiling::confirmed(Provider::Claude, Some("plan"));
    for launch in [
        recipe(&["--permission-mode", READ_ONLY], None),
        recipe(&[], Some(READ_ONLY)),
        recipe(&[], None),
    ] {
        assert_eq!(Ceiling::launched(&launch).tier(), Tier::Ask, "{launch:?}");
        assert!(plan.terminal_child(&launch).is_err(), "{launch:?}");
    }
}

/// What a terminal runs is a child of the agent that starts it: a provider
/// CLI in a mode within the agent's own, named on its command line where
/// Claude's settings would choose it, and anything else as asking.
#[cfg(feature = "host")]
#[test]
fn a_terminal_runs_nothing_looser_than_the_agent_that_starts_it() {
    let home = tempfile::tempdir().unwrap();
    let recipe = |program: &str, arguments: &[&str]| crate::model::LaunchRecipe {
        program: program.into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: [("HOME".into(), home.path().display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let plan = Ceiling::confirmed(Provider::Claude, Some("plan"));
    let default = Ceiling::confirmed(Provider::Claude, Some("default"));
    let full = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    let shell = recipe("/bin/sh", &[]);
    assert_eq!(default.terminal_child(&shell), Ok(()));
    assert_eq!(
        plan.terminal_child(&shell),
        Err("This agent runs in plan mode, so it can't start a terminal, whose commands would count as asking. Ask the person to start the terminal.".into())
    );
    let named = recipe("claude", &["--permission-mode", "default"]);
    assert_eq!(default.terminal_child(&named), Ok(()));
    assert!(plan.terminal_child(&named).is_err());
    let bypass = recipe("claude", &["--dangerously-skip-permissions"]);
    assert_eq!(full.terminal_child(&bypass), Ok(()));
    assert_eq!(
        default.terminal_child(&bypass),
        Err("This agent runs in default mode, so it can't start a terminal running Claude Code in bypassPermissions mode. Start it in a mode within this agent's own, or ask the person to start the terminal.".into())
    );
    // Settings could change after the terminal starts, so an agent asks
    // for the mode by name, unless nothing asks it.
    let unnamed = recipe("claude", &[]);
    assert_eq!(
        default.terminal_child(&unnamed),
        Err("Name the mode Claude Code starts in, as with --permission-mode default: the settings that would choose it can change after the terminal starts.".into())
    );
    assert_eq!(full.terminal_child(&unnamed), Ok(()));
    // Settings the command line names decide it, unknown to cagents.
    let settings = recipe("claude", &["--settings", "/elsewhere.json"]);
    assert_eq!(default.terminal_child(&settings), Ok(()));
    assert!(plan.terminal_child(&settings).is_err());

    // Mistral Vibe's bypass holds whatever policy is named with it, and its
    // settings choose the policy none names.
    let asks = recipe("vibe", &["--approval-policy", "ask"]);
    assert_eq!(default.terminal_child(&asks), Ok(()));
    for loose in [
        &["--yolo", "--approval-policy", "ask"][..],
        &["--approval-policy=ask", "--auto-approve"],
        &["--agent", "auto-approve"],
        &["--approval-policy", "ask", "-p", "--yolo"],
    ] {
        let loose = recipe("vibe", loose);
        let refused = default.terminal_child(&loose).unwrap_err();
        assert!(refused.contains("bypassPermissions mode"), "{refused}");
        assert_eq!(full.terminal_child(&loose), Ok(()));
    }
    for unnamed in [&[][..], &["--agent", "reviewer"]] {
        let unnamed = recipe("vibe", unnamed);
        assert_eq!(
            default.terminal_child(&unnamed),
            Err("Name the mode Mistral Vibe starts in, as with --approval-policy ask: the settings that would choose it can change after the terminal starts.".into())
        );
        assert_eq!(full.terminal_child(&unnamed), Ok(()));
    }
    // A folder trusted without asking brings hooks and tool permissions.
    for trusts in [&["--trust"][..], &["--worktree"], &["--add-dir", "/else"]] {
        let trusts = recipe("vibe", &[&["--approval-policy", "ask"], trusts].concat());
        let refused = default.terminal_child(&trusts).unwrap_err();
        assert!(refused.contains("can't confirm"), "{refused}");
        assert_eq!(full.terminal_child(&trusts), Ok(()));
    }
    // The person's settings can turn off the asking a policy names.
    let vibe_home = home.path().join(".vibe");
    std::fs::create_dir(&vibe_home).unwrap();
    std::fs::write(
        vibe_home.join("config.toml"),
        "bypass_tool_permissions = true",
    )
    .unwrap();
    let mut bypasses = asks.clone();
    let refused = default.terminal_child(&bypasses).unwrap_err();
    assert!(refused.contains("bypass_tool_permissions"), "{refused}");
    assert_eq!(full.terminal_child(&bypasses), Ok(()));
    let variable = |value: &str| (crate::agent::vibe::BYPASS_ENV.to_owned(), value.to_owned());
    bypasses.environment.extend([variable("false")]);
    assert_eq!(default.terminal_child(&bypasses), Ok(()));
    std::fs::remove_dir_all(&vibe_home).unwrap();
    assert_eq!(default.terminal_child(&asks), Ok(()));
    let mut told = asks.clone();
    told.environment.extend([variable("1")]);
    assert!(default.terminal_child(&told).is_err());
}

/// Muse sandboxes its commands whatever its mode until its launch turns
/// the sandbox off, in a terminal or a conversation.
#[cfg(feature = "host")]
#[test]
fn a_muse_session_keeps_its_sandbox_unless_its_launch_turns_it_off() {
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "muse".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    for (arguments, sandboxed) in [
        (&[][..], true),
        (&["--approval-mode", "never"][..], true),
        (&["--disable-sandbox"][..], false),
        (&["--yolo"][..], false),
        (&["resume", "id", "--disable-sandbox"][..], false),
        (&["--", "--disable-sandbox"][..], true),
        (&["--disable-sandbox=true"][..], true),
        (&["--unknown", "--disable-sandbox"][..], true),
    ] {
        let recipe = recipe(arguments);
        for ceiling in [
            Ceiling::launched(&recipe),
            Ceiling::conversation(Provider::Muse, Some("bypassPermissions"), &recipe),
        ] {
            assert_eq!(
                ceiling.sandbox().as_deref(),
                sandboxed.then_some("inside Muse's sandbox"),
                "{arguments:?} {ceiling:?}"
            );
        }
    }
}

/// A restriction the reported mode omits caps the session at asking,
/// so it still starts children that ask (#7859); only a sandbox also
/// keeps it from its own terminals.
#[test]
fn a_restriction_caps_the_ceiling_at_asking() {
    for restriction in [
        Restriction::WithheldTools,
        Restriction::StrictReview,
        Restriction::Review,
        Restriction::PermissionRules,
        Restriction::UnreadableSettings,
    ] {
        let capped =
            Ceiling::confirmed(Provider::Antigravity, Some(BYPASS)).restricted(restriction);
        assert_eq!(capped.tier(), Tier::Ask, "{restriction:?}");
        assert_eq!(
            capped.child(Provider::Antigravity, None).as_deref(),
            Ok("default"),
            "{restriction:?}"
        );
        assert_eq!(
            capped.child(Provider::Claude, Some("default")).as_deref(),
            Ok("default")
        );
        let refusal = capped
            .child(Provider::Antigravity, Some("auto"))
            .unwrap_err();
        assert!(
            refusal.contains(&format!(
                "runs in bypassPermissions mode {}",
                restriction.describe()
            )),
            "{refusal}"
        );
        assert_eq!(
            capped.sandbox().is_some(),
            matches!(restriction, Restriction::UnreadableSettings)
        );
        // A stricter mode stays as it is.
        assert_eq!(
            Ceiling::confirmed(Provider::Antigravity, Some("plan"))
                .restricted(restriction)
                .tier(),
            Tier::ReadOnly
        );
    }
    // A provider sandbox on Antigravity ranks as AutoEdit (like Codex's
    // workspace-write) and still allows same-sandbox Antigravity children
    // at the parent's mode (#7872).
    let sandboxed =
        Ceiling::confirmed(Provider::Antigravity, Some(BYPASS)).restricted(Restriction::Sandbox);
    assert_eq!(sandboxed.tier(), Tier::AutoEdit);
    assert!(!sandboxed.may_approve());
    assert_eq!(sandboxed.keeps_sandbox(), KeepsSandbox::Yes);
    assert_eq!(
        sandboxed.child(Provider::Antigravity, None).as_deref(),
        Ok(BYPASS)
    );
    assert_eq!(
        sandboxed
            .child(Provider::Claude, Some("acceptEdits"))
            .as_deref(),
        Ok("acceptEdits")
    );
    assert!(
        sandboxed
            .child(Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert_eq!(
        sandboxed.sandbox().as_deref(),
        Some("inside Antigravity's sandbox")
    );
    // A later restriction never hides a sandbox and still caps at Ask.
    let both = Ceiling::confirmed(Provider::Antigravity, Some("auto"))
        .restricted(Restriction::Sandbox)
        .restricted(Restriction::StrictReview);
    assert_eq!(both.tier(), Tier::Ask);
    assert_eq!(
        both.sandbox().as_deref(),
        Some("inside Antigravity's sandbox")
    );
}

/// An Antigravity terminal started with its bypass switch still follows
/// its account settings' sandbox and rules, which cap it (#7859).
#[cfg(feature = "host")]
#[test]
fn a_bypassed_antigravity_terminal_follows_its_account_settings() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&root).unwrap();
    let settings = root.join("settings.json");
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: [("HOME".into(), home.path().display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let bypass = || Ceiling::launched(&recipe(&["--dangerously-skip-permissions"]));
    assert_eq!(bypass().tier(), Tier::Full);
    // Its bypass approves what strict review would ask.
    std::fs::write(&settings, r#"{"toolPermission": "strict"}"#).unwrap();
    assert_eq!(bypass().tier(), Tier::Full);
    std::fs::write(&settings, r#"{"enableTerminalSandbox": true}"#).unwrap();
    let sandboxed = bypass();
    assert_eq!(sandboxed.tier(), Tier::AutoEdit);
    assert_eq!(sandboxed.keeps_sandbox(), KeepsSandbox::Yes);
    assert_eq!(
        sandboxed.child(Provider::Antigravity, None).as_deref(),
        Ok(BYPASS)
    );
    assert!(
        sandboxed
            .child(Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    for document in [
        r#"{"permissions": {"deny": ["command(rm)"]}}"#,
        r#"{"permissions": {"ask": ["command(git push)"]}}"#,
        r#"{"enableTerminalSandbox": true, "permissions": {"deny": ["command(rm)"]}}"#,
        "{",
    ] {
        std::fs::write(&settings, document).unwrap();
        let capped = bypass();
        assert_eq!(capped.tier(), Tier::Ask, "{document}");
        assert_eq!(
            capped.child(Provider::Antigravity, None).as_deref(),
            Ok("default"),
            "{document}"
        );
    }
    // Without its bypass, strict review caps a looser mode too.
    std::fs::write(&settings, r#"{"toolPermission": "strict"}"#).unwrap();
    assert_eq!(
        Ceiling::launched(&recipe(&["--mode", "auto"])).tier(),
        Tier::Ask
    );
    // cagents' own review policy is a cap, not a refusal.
    std::fs::remove_file(&settings).unwrap();
    let reviewed = Ceiling::launched(&recipe(&[
        "--mode",
        "auto",
        "--settings",
        crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
    ]));
    assert_eq!(reviewed.tier(), Tier::Ask);
    assert_eq!(reviewed.sandbox(), None);
    // Under it, the account's settings keep their sandbox.
    std::fs::write(&settings, r#"{"enableTerminalSandbox": true}"#).unwrap();
    let reviewed = Ceiling::launched(&recipe(&[
        "--mode",
        "auto",
        "--settings",
        crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
    ]));
    assert_eq!(
        reviewed.sandbox().as_deref(),
        Some("inside Antigravity's sandbox")
    );
    // A cap its settings set could be lifted after it starts, so an agent
    // that asks can't start one in bypass.
    let asking = Ceiling::confirmed(Provider::Claude, Some("default"));
    assert!(
        asking
            .terminal_child(&recipe(&["--dangerously-skip-permissions"]))
            .is_err()
    );
    assert_eq!(
        asking.terminal_child(&recipe(&["--mode", "default"])),
        Ok(())
    );
    // The account's always-proceed is its bypass where the command line
    // names no mode, and settings cagents can't read may be.
    std::fs::write(&settings, r#"{"toolPermission": "always-proceed"}"#).unwrap();
    assert!(asking.terminal_child(&recipe(&[])).is_err());
    assert_eq!(
        asking.terminal_child(&recipe(&["--mode", "default"])),
        Ok(())
    );
    assert!(
        asking
            .terminal_child(&recipe(&["--settings", "/elsewhere.json"]))
            .is_err()
    );
    let refusal = asking
        .terminal_child(&recipe(&["--settings", "/elsewhere.json"]))
        .unwrap_err();
    assert!(
        refusal.contains("doesn't read the settings file"),
        "{refusal}"
    );
    std::fs::write(&settings, r#"{"toolPermission": "sometimes"}"#).unwrap();
    let refusal = asking.terminal_child(&recipe(&[])).unwrap_err();
    assert!(
        refusal.contains("doesn't recognize the toolPermission"),
        "{refusal}"
    );
    std::fs::write(&settings, "{").unwrap();
    let refusal = asking.terminal_child(&recipe(&[])).unwrap_err();
    assert!(refusal.contains("can't read this terminal's"), "{refusal}");
    std::fs::remove_file(&settings).unwrap();
    assert_eq!(asking.terminal_child(&recipe(&[])), Ok(()));
    // cagents' review policy on its command line stays for the terminal's
    // life, so a reviewed auto terminal counts as asking; its bypass
    // switch would approve what the policy reviews.
    let review = crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS;
    assert_eq!(
        asking.terminal_child(&recipe(&["--mode", "auto", "--settings", review])),
        Ok(())
    );
    assert!(
        asking
            .terminal_child(&recipe(&[
                "--dangerously-skip-permissions",
                "--settings",
                review
            ]))
            .is_err()
    );
    let planning = Ceiling::confirmed(Provider::Claude, Some("plan"));
    assert!(
        planning
            .terminal_child(&recipe(&["--mode", "auto", "--settings", review]))
            .is_err()
    );
    // A capped terminal's refusal names what caps it.
    let reviewed = Ceiling::launched(&recipe(&[
        "--mode",
        "auto",
        "--settings",
        crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
    ]));
    let refusal = reviewed
        .child(Provider::Antigravity, Some("auto"))
        .unwrap_err();
    assert!(
        refusal.contains("runs in auto mode with its tool actions reviewed"),
        "{refusal}"
    );
}

/// A terminal is refused when its command line can't be read, or names
/// permissions cagents can't rank, and not for an option that has no part in
/// them. Neither changes what a running session counts as.
#[cfg(feature = "host")]
#[test]
fn a_terminal_an_agent_starts_hides_no_permissions() {
    let home = tempfile::tempdir().unwrap();
    let recipe = |program: &str, arguments: &[&str]| crate::model::LaunchRecipe {
        program: program.into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: [("HOME".into(), home.path().display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let review = crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS;
    let asking = Ceiling::confirmed(Provider::Claude, Some("default"));
    let full = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    let refused: [(&str, &[&str]); 43] = [
        ("agy", &["--new-project", "--dangerously-skip-permissions"]),
        ("agy", &["-dangerously-skip-permissions"]),
        ("agy", &["--dangerously-skip-permissions=true"]),
        (
            "agy",
            &["--dangerously-skip-permissions=true", "--settings", review],
        ),
        (
            "agy",
            &[
                "--conversation",
                "--log-file",
                "--dangerously-skip-permissions",
            ],
        ),
        ("agy", &["--unknown", "--mode", "default"]),
        ("codex", &["--unknown", "--yolo"]),
        ("codex", &["--oss", "--yolo"]),
        ("codex", &["--image", "a.png", "b.png", "--yolo"]),
        ("codex", &["-s", "danger-full-access"]),
        ("codex", &["-a", "never"]),
        ("codex", &["-c", "approval_policy=\"never\""]),
        (
            "codex",
            &[
                "-a",
                "untrusted",
                "-s",
                "read-only",
                "--config=sandbox_mode=x",
            ],
        ),
        // A profile, a trusted project's configuration or a feature may set
        // anything.
        ("codex", &["-p", "full"]),
        ("codex", &["--profile=full"]),
        ("codex", &["-c", "profile=full"]),
        ("codex", &["-c", "profiles.x={approval_policy=\"never\"}"]),
        (
            "codex",
            &["-c", "projects.\"/repo\".trust_level=\"trusted\""],
        ),
        ("codex", &["-c", "features.x=true"]),
        ("codex", &["--enable", "x"]),
        // It asks nobody, whatever its policy says.
        ("codex", &["exec", "-s", "workspace-write"]),
        ("codex", &["-m", "x", "e", "-s", "workspace-write"]),
        (
            "codex",
            &["-a", "untrusted", "-s", "workspace-write", "exec", "fix it"],
        ),
        ("codex", &["exec", "fix it"]),
        ("codex", &["-s", "workspace-write", "review"]),
        ("codex", &["review"]),
        ("codex", &["review", "--uncommitted"]),
        ("codex", &["review", "--base", "main", "--title", "x"]),
        // Codex reads its subcommand after a prompt too.
        ("codex", &["hi", "exec", "-s", "workspace-write", "do it"]),
        ("codex", &["-m", "x", "hi", "e", "-s", "workspace-write"]),
        ("codex", &["hi", "review", "change it"]),
        (
            "codex",
            &["--image", "a.png", "exec", "-s", "workspace-write"],
        ),
        // What only prints is no cover for an agent.
        ("agy", &["--dangerously-skip-permissions", "--version"]),
        ("codex", &["--yolo", "--version"]),
        ("claude", &["fix it", "--help"]),
        ("muse", &["--unknown", "--approval-mode", "untrusted"]),
        ("muse", &["--approval-mode", "untrusted", "--yolo"]),
        (
            "muse",
            &["--approval-mode", "untrusted", "--disable-approval"],
        ),
        (
            "muse",
            &["--approval-mode", "untrusted", "-c", "approval.mode=never"],
        ),
        (
            "muse",
            &["--approval-mode", "untrusted", "--permission-profile", "x"],
        ),
        ("omp", &["--plan-yolo", "--approval-mode", "always-ask"]),
        ("omp", &["--print", "--auto-approve"]),
        ("omp", &["--approval-mode", "always-ask", "--yolo"]),
    ];
    for (program, arguments) in refused {
        let recipe = recipe(program, arguments);
        assert!(
            asking.terminal_child(&recipe).is_err(),
            "{program} {arguments:?}"
        );
        assert_eq!(
            full.terminal_child(&recipe),
            Ok(()),
            "{program} {arguments:?}"
        );
    }
    let refusal = asking
        .terminal_child(&recipe("codex", &["--unknown"]))
        .unwrap_err();
    assert!(
        refusal.contains("with options cagents can't confirm"),
        "{refusal}"
    );

    let admitted: [(&str, &[&str]); 23] = [
        ("agy", &["--new-project", "--mode", "default"]),
        ("agy", &["-p", "--dangerously-skip-permissions"]),
        ("codex", &[]),
        ("codex", &["--oss", "--image", "a.png", "b.png"]),
        ("codex", &["-c", "model=x"]),
        ("codex", &["-a", "untrusted", "-s", "workspace-write"]),
        ("codex", &["exec", "-s", "read-only", "explain it"]),
        ("codex", &["-s", "read-only", "review", "--uncommitted"]),
        ("codex", &["login", "--device-auth"]),
        ("codex", &["login", "--with-api-key"]),
        ("codex", &["exec", "--help"]),
        ("codex", &["--version"]),
        ("claude", &["--help"]),
        ("claude", &["--version"]),
        ("claude", &["mcp", "--help"]),
        ("agy", &["--help"]),
        ("agy", &["--version"]),
        ("muse", &["--help"]),
        ("muse", &["--version"]),
        ("omp", &["--version"]),
        ("muse", &["--approval-mode", "untrusted", "-w"]),
        ("muse", &["--approval-mode", "untrusted", "-c", "model=x"]),
        ("omp", &["--print", "--approval-mode", "always-ask"]),
    ];
    for (program, arguments) in admitted {
        assert_eq!(
            asking.terminal_child(&recipe(program, arguments)),
            Ok(()),
            "{program} {arguments:?}"
        );
    }

    let launched = Ceiling::launched(&recipe(
        "agy",
        &["--new-project", "--dangerously-skip-permissions"],
    ));
    assert_eq!(launched.tier(), Tier::Ask);
}

/// Approving a plan leaves the child in the mode the approval names, so
/// an agent may give it only a mode it could start that child in.
#[test]
fn a_plan_is_approved_only_into_a_mode_within_the_ceiling() {
    let manual = Ceiling::confirmed(Provider::Claude, Some("manual"));
    assert!(manual.may_approve_plan(Provider::Claude, "manual"));
    assert!(manual.may_approve_plan(Provider::Claude, "default"));
    assert!(!manual.may_approve_plan(Provider::Claude, "acceptEdits"));
    assert!(!manual.may_approve_plan(Provider::Claude, "bypassPermissions"));
    let edits = Ceiling::confirmed(Provider::Claude, Some("acceptEdits"));
    assert!(edits.may_approve_plan(Provider::Claude, "acceptEdits"));
    assert!(!edits.may_approve_plan(Provider::Claude, "auto"));
    // A planning lead can only keep its child planning too.
    let planning = Ceiling::confirmed(Provider::Claude, Some("plan"));
    assert!(!planning.may_approve_plan(Provider::Claude, "manual"));
    // Across providers the tiers compare; an unranked mode never passes.
    let codex = Ceiling::confirmed(Provider::Codex, Some("workspaceWrite"));
    assert!(codex.may_approve_plan(Provider::Claude, "acceptEdits"));
    assert!(!codex.may_approve_plan(Provider::Claude, "auto"));
    assert!(
        !Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"))
            .may_approve_plan(Provider::Claude, "everything")
    );
    assert_eq!(
        manual.plan_approval_refusal("acceptEdits", &["approve:manual"]),
        "This agent runs in default mode, so it can't approve its child's plan with `approve:acceptEdits`. It can approve with `approve:manual`, or keep the child planning (`deny`). Or ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
    assert_eq!(
        planning.plan_approval_refusal("manual", &[]),
        "This agent runs in plan mode, so it can't approve its child's plan with `approve:manual`. It can only keep the child planning (`deny`). Or ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
}

#[test]
fn a_codex_mode_launches_as_its_two_options() {
    assert_eq!(codex_launch("never"), ("never", None));
    assert_eq!(
        codex_launch("untrusted/workspace-write"),
        ("untrusted", Some("workspace-write"))
    );
    assert_eq!(codex_launch("never/everything"), ("never/everything", None));
}

#[cfg(feature = "host")]
#[test]
fn a_terminal_launch_names_its_mode() {
    let recipe = |program: &str, arguments: &[&str]| crate::model::LaunchRecipe {
        program: program.into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        // Tests never read the settings of whoever runs them.
        environment: [
            ("CLAUDE_CODE_PERMISSION_MODE".into(), "plan".into()),
            ("HOME".into(), "/nonexistent-home".into()),
        ]
        .into(),
        unset_environment: Default::default(),
    };
    let cases: [(&str, &[&str], Tier); 28] = [
        ("claude", &["--dangerously-skip-permissions"], Tier::Full),
        (
            "claude",
            &["--permission-mode", "acceptEdits"],
            Tier::AutoEdit,
        ),
        (
            "claude",
            &["--permission-mode=bypassPermissions"],
            Tier::Full,
        ),
        ("claude", &[], Tier::ReadOnly),
        ("claude", &["--permission-mode", "auto"], Tier::AutoRun),
        ("claude", &["--permission-mode", "dontAsk"], Tier::Ask),
        ("agy", &["--mode", "auto"], Tier::AutoRun),
        ("agy", &["--mode", "plan"], Tier::ReadOnly),
        // Nothing asks, whatever the mode says.
        (
            "agy",
            &["--mode", "plan", "--dangerously-skip-permissions"],
            Tier::Full,
        ),
        // Its sandbox caps bypass at AutoEdit (like Codex's workspace-write, #7872).
        (
            "agy",
            &["--dangerously-skip-permissions", "--sandbox"],
            Tier::AutoEdit,
        ),
        // Nor what Muse withholding writes leaves of its mode.
        ("muse", &["--disable-write"], Tier::Ask),
        ("codex", &["--yolo"], Tier::Full),
        ("codex", &["--full-auto"], Tier::AutoEdit),
        ("codex", &["-a", "never", "-s", "read-only"], Tier::ReadOnly),
        (
            "codex",
            &["--ask-for-approval=untrusted", "--sandbox=workspace-write"],
            Tier::Ask,
        ),
        // The configuration chooses what the command line leaves out.
        ("codex", &["-a", "never"], Tier::Ask),
        (
            "codex",
            &[
                "-a",
                "never",
                "-s",
                "read-only",
                "-c",
                "sandbox_mode=danger-full-access",
            ],
            Tier::Ask,
        ),
        ("omp", &["--auto-approve"], Tier::Full),
        ("omp", &["--approval-mode", "always-ask"], Tier::Ask),
        ("bash", &[], Tier::Ask),
        // A prompt or an option's value is not an option, even when it
        // reads like one.
        (
            "codex",
            &["-a", "untrusted", "-s", "workspace-write", "--", "--yolo"],
            Tier::Ask,
        ),
        (
            "claude",
            &["--", "--dangerously-skip-permissions"],
            Tier::ReadOnly,
        ),
        (
            "claude",
            &["--append-system-prompt", "--dangerously-skip-permissions"],
            Tier::ReadOnly,
        ),
        (
            "claude",
            &["--add-dir", "a", "b", "--permission-mode", "acceptEdits"],
            Tier::AutoEdit,
        ),
        // A conversation selector's value is optional.
        (
            "claude",
            &["--resume", "--permission-mode", "acceptEdits"],
            Tier::AutoEdit,
        ),
        (
            "codex",
            &["resume", "thread", "-a", "never", "-s", "read-only"],
            Tier::ReadOnly,
        ),
        // The reasoning effort an agent's launch names sets neither.
        (
            "codex",
            &[
                "-a",
                "untrusted",
                "-s",
                "read-only",
                "--config",
                "model_reasoning_effort=low",
            ],
            Tier::ReadOnly,
        ),
        // An option of unknown arity leaves what follows it unknown.
        (
            "claude",
            &["--unknown", "--permission-mode", "plan"],
            Tier::Ask,
        ),
    ];
    for (program, arguments, tier) in cases {
        assert_eq!(
            Ceiling::launched(&recipe(program, arguments)).tier(),
            tier,
            "{program} {arguments:?}"
        );
    }

    // An agent CLI run beneath another is held to the stricter of the two,
    // whichever order they nest in.
    let plan = Ceiling::launched(&recipe("claude", &["--permission-mode", "plan"]));
    let full = Ceiling::launched(&recipe("claude", &["--dangerously-skip-permissions"]));
    for (outer, inner) in [(plan.clone(), full.clone()), (full.clone(), plan.clone())] {
        assert_eq!(outer.within(inner).tier(), Tier::ReadOnly);
    }
    assert_eq!(full.clone().within(full.clone()).tier(), Tier::Full);
    assert_eq!(full.clone().within(full.clone()).sandbox(), None);
    // A sandbox either one runs in stays, whichever is stricter.
    let sandboxed = Ceiling::launched(&recipe("muse", &[]));
    assert!(sandboxed.sandbox().is_some());
    for (outer, inner) in [
        (plan.clone(), sandboxed.clone()),
        (sandboxed.clone(), plan.clone()),
    ] {
        let within = outer.within(inner);
        assert_eq!(within.tier(), Tier::ReadOnly);
        assert_eq!(within.sandbox(), sandboxed.sandbox());
    }
    assert_eq!(Ceiling::unknown().within(plan).tier(), Tier::ReadOnly);

    // An Antigravity lead that skips permissions starts any Antigravity
    // mode, and an omitted one inherits its bypass.
    let bypass = Ceiling::launched(&recipe("agy", &["--dangerously-skip-permissions"]));
    assert!(bypass.may_approve());
    assert_eq!(
        bypass.child(Provider::Antigravity, Some("auto")).as_deref(),
        Ok("auto")
    );
    assert_eq!(
        bypass.child(Provider::Antigravity, None).as_deref(),
        Ok(BYPASS)
    );
    assert_eq!(
        bypass
            .child(Provider::Codex, Some("never/danger-full-access"))
            .as_deref(),
        Ok("never/danger-full-access")
    );

    // Settings the command line chooses or leaves out are not the
    // account's, which here would bypass permissions.
    let config = tempfile::tempdir().unwrap();
    std::fs::write(
        config.path().join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    let account = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "claude".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: config.path().into(),
        environment: [(
            "CLAUDE_CONFIG_DIR".into(),
            config.path().display().to_string(),
        )]
        .into(),
        unset_environment: ["CLAUDE_CODE_PERMISSION_MODE".into()].into(),
    };
    for (arguments, tier) in [
        (&[][..], Tier::Full),
        // Neither switch leaves out the account's settings.
        (&["--bare"][..], Tier::Full),
        (&["--safe-mode"][..], Tier::Full),
        (&["--bare", "--setting-sources", ""][..], Tier::Ask),
        (&["--setting-sources", ""][..], Tier::Ask),
        (&["--settings", "strict.json"][..], Tier::Ask),
        (
            &["--setting-sources", "", "--permission-mode", "plan"][..],
            Tier::ReadOnly,
        ),
    ] {
        assert_eq!(
            Ceiling::launched(&account(arguments)).tier(),
            tier,
            "{arguments:?}"
        );
    }

    // Observed agent CLIs (started inside a shell without a launch snapshot)
    // cap settings-derived Claude modes above Ask at Ask (#7870), while
    // preserving stricter settings modes and explicit CLI/env modes.
    for (default_mode, expected_tier) in [
        ("bypassPermissions", Tier::Ask),
        ("auto", Tier::Ask),
        ("acceptEdits", Tier::Ask),
        ("dontAsk", Tier::Ask),
        ("plan", Tier::ReadOnly),
    ] {
        std::fs::write(
            config.path().join("settings.json"),
            format!(r#"{{"permissions":{{"defaultMode":"{default_mode}"}}}}"#),
        )
        .unwrap();
        let observed = Ceiling::observed_terminal(&account(&[]), "observed-session");
        assert_eq!(observed.tier(), expected_tier, "{default_mode}");
        if default_mode == "dontAsk" {
            assert!(
                observed.child(Provider::Claude, Some("default")).is_err(),
                "observed dontAsk must keep its stricter refusal of default"
            );
        }
        // `--bare` reads the same mode, and is capped the same.
        assert_eq!(
            Ceiling::observed_terminal(&account(&["--bare"]), "observed-session").tier(),
            expected_tier,
            "--bare: {default_mode}"
        );
    }
    // The last of them, `plan`, limits a launch with `--bare` too.
    assert_eq!(
        Ceiling::launched(&account(&["--bare"])).tier(),
        Tier::ReadOnly
    );
    std::fs::write(
        config.path().join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    assert_eq!(
        Ceiling::observed_terminal(
            &account(&["--dangerously-skip-permissions"]),
            "observed-session"
        )
        .tier(),
        Tier::Full
    );
    assert_eq!(
        Ceiling::observed_terminal(
            &account(&["--permission-mode", "acceptEdits"]),
            "observed-session"
        )
        .tier(),
        Tier::AutoEdit
    );
    let mut env_bypass = account(&[]);
    env_bypass.unset_environment.clear();
    env_bypass.environment.insert(
        "CLAUDE_CODE_PERMISSION_MODE".into(),
        "bypassPermissions".into(),
    );
    assert_eq!(
        Ceiling::observed_terminal(&env_bypass, "observed-session").tier(),
        Tier::Full
    );
}

#[cfg(feature = "host")]
#[test]
fn claude_sandbox_enabled_confines_terminals_and_native_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("claude-config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let recipe = crate::model::LaunchRecipe {
        program: "claude".into(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: project,
        environment: [("CLAUDE_CONFIG_DIR".into(), config.display().to_string())].into(),
        unset_environment: ["HOME".into(), "CLAUDE_CODE_PERMISSION_MODE".into()].into(),
    };

    // Unsandboxed by default, including with native Claude CLI flags.
    assert_eq!(Ceiling::launched(&recipe).sandbox(), None);
    let mut native_recipe = recipe.clone();
    native_recipe.arguments.extend([
        "--include-partial-messages".into(),
        "--replay-user-messages".into(),
        "--permission-prompt-tool".into(),
        "stdio".into(),
        "--settings".into(),
        r#"{"attribution":false}"#.into(),
    ]);
    assert_eq!(
        Ceiling::conversation(Provider::Claude, Some("bypassPermissions"), &native_recipe)
            .sandbox(),
        None
    );

    // `sandbox.enabled: true` reports Claude Code's sandbox on both terminals
    // and native conversations and caps tier, approval, child delegation, and
    // linked-peer `StatedCeiling` (#7865, #8594).
    std::fs::write(
        config.join("settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    for (label, ceiling) in [
        ("terminal", Ceiling::launched(&recipe)),
        (
            "chat",
            Ceiling::conversation(Provider::Claude, Some("bypassPermissions"), &recipe),
        ),
    ] {
        assert_eq!(ceiling.tier(), Tier::AutoEdit, "{label}");
        assert!(!ceiling.may_approve(), "{label}");
        assert_eq!(
            ceiling.sandbox().as_deref(),
            Some("inside Claude Code's sandbox"),
            "{label}"
        );
        assert_eq!(
            ceiling.stated(),
            StatedCeiling {
                provider: Some(Provider::Claude),
                mode: None,
            },
            "{label}: sandboxed bypassPermissions must not be stated to a linked peer"
        );
        // Same-provider and cross-provider delegation are both capped at AutoEdit.
        assert_eq!(
            ceiling.child(Provider::Claude, None).as_deref(),
            Ok("acceptEdits"),
            "{label}"
        );
        assert!(
            ceiling
                .child(Provider::Claude, Some("bypassPermissions"))
                .is_err(),
            "{label}"
        );
        assert!(
            ceiling.child(Provider::Claude, Some("auto")).is_err(),
            "{label}"
        );
        assert_eq!(
            ceiling
                .child(Provider::Codex, Some("on-request/workspace-write"))
                .as_deref(),
            Ok("on-request/workspace-write"),
            "{label}"
        );
        assert!(
            ceiling
                .child(Provider::Codex, Some("never/danger-full-access"))
                .is_err(),
            "{label}"
        );
        assert!(
            ceiling.child(Provider::Omp, Some("yolo")).is_err(),
            "{label}"
        );
        assert!(
            !ceiling.may_approve_plan(Provider::Claude, "bypassPermissions"),
            "{label}"
        );
        assert!(
            ceiling.may_approve_plan(Provider::Claude, "acceptEdits"),
            "{label}"
        );
    }

    // Stricter modes (`dontAsk`, `plan`) keep their stricter restrictions under
    // `sandbox.enabled: true`.
    let sandboxed_dont_ask = Ceiling::conversation(Provider::Claude, Some("dontAsk"), &recipe);
    assert_eq!(sandboxed_dont_ask.tier(), Tier::Ask);
    assert!(
        sandboxed_dont_ask
            .child(Provider::Claude, Some("default"))
            .is_err()
    );
    let sandboxed_plan = Ceiling::conversation(Provider::Claude, Some("plan"), &recipe);
    assert_eq!(sandboxed_plan.tier(), Tier::ReadOnly);

    // Observed Claude CLI cannot escape user `sandbox.enabled: true` by
    // writing `sandbox.enabled: false` into writable project local settings.
    std::fs::create_dir_all(recipe.working_directory.join(".claude")).unwrap();
    let local_settings = recipe.working_directory.join(".claude/settings.local.json");
    std::fs::write(&local_settings, r#"{"sandbox":{"enabled":false}}"#).unwrap();
    let observed = Ceiling::observed_terminal(&recipe, "observed-sandbox-session");
    assert_eq!(
        observed.sandbox().as_deref(),
        Some("inside Claude Code's sandbox")
    );
    assert_eq!(observed.tier(), Tier::AutoEdit);
    assert!(!observed.may_approve());
    std::fs::remove_file(&local_settings).unwrap();

    // Launch snapshot retains both the sandbox and the delegation cap even if
    // settings are later edited to disable it.
    let snapshot = Ceiling::terminal_launch_snapshot(&recipe).unwrap();
    let chat_launch_restriction =
        Ceiling::conversation_launch_sandbox(Provider::Claude, &recipe).unwrap();
    std::fs::write(
        config.join("settings.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    let current = Ceiling::launched(&recipe);
    assert_eq!(current.sandbox(), None);
    assert_eq!(current.tier(), Tier::Full);
    let bounded_terminal = snapshot.within(current);
    assert_eq!(
        bounded_terminal.sandbox().as_deref(),
        Some("inside Claude Code's sandbox")
    );
    assert_eq!(bounded_terminal.tier(), Tier::AutoEdit);
    assert!(!bounded_terminal.may_approve());
    assert_eq!(bounded_terminal.stated().mode, None);

    let bounded_chat = Ceiling::conversation(Provider::Claude, Some("bypassPermissions"), &recipe)
        .restricted(chat_launch_restriction);
    assert_eq!(bounded_chat.tier(), Tier::AutoEdit);
    assert!(!bounded_chat.may_approve());
    assert_eq!(bounded_chat.stated().mode, None);

    // `child_within_both`, `terminal_child`, and `from_stated` all respect the
    // Claude sandbox cap.
    let full_claude = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    assert_eq!(
        bounded_chat
            .child_within_both(&full_claude, Provider::Claude, None)
            .as_deref(),
        Ok("acceptEdits")
    );
    assert!(
        bounded_chat
            .child_within_both(&full_claude, Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert!(
        full_claude
            .child_within_both(
                &bounded_chat,
                Provider::Codex,
                Some("never/danger-full-access")
            )
            .is_err()
    );
    assert!(
        bounded_chat
            .terminal_child(&crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: vec!["--permission-mode".into(), "bypassPermissions".into()],
                working_directory: recipe.working_directory.clone(),
                environment: recipe.environment.clone(),
                unset_environment: recipe.unset_environment.clone(),
            })
            .is_err()
    );
    assert!(
        bounded_chat
            .terminal_child(&crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: vec!["--permission-mode".into(), "acceptEdits".into()],
                working_directory: recipe.working_directory.clone(),
                environment: recipe.environment.clone(),
                unset_environment: recipe.unset_environment.clone(),
            })
            .is_ok()
    );
    let peer_ceiling = Ceiling::from_stated(&bounded_chat.stated()).unwrap();
    assert_eq!(peer_ceiling.tier(), Tier::Ask);
    assert!(!peer_ceiling.may_approve());

    // Combining `Sandbox` and `UnreadableSettings` keeps `UnreadableSettings`
    // (Tier::Ask) regardless of application order.
    let sandbox_then_unreadable = full_claude
        .clone()
        .restricted(Restriction::Sandbox)
        .restricted(Restriction::UnreadableSettings);
    let unreadable_then_sandbox = full_claude
        .clone()
        .restricted(Restriction::UnreadableSettings)
        .restricted(Restriction::Sandbox);
    for combined in [
        sandbox_then_unreadable.clone(),
        unreadable_then_sandbox.clone(),
        sandbox_then_unreadable
            .clone()
            .within(full_claude.clone().restricted(Restriction::Sandbox)),
        full_claude
            .clone()
            .restricted(Restriction::Sandbox)
            .within(unreadable_then_sandbox),
    ] {
        assert_eq!(combined.tier(), Tier::Ask);
        assert!(!combined.may_approve());
        assert_eq!(combined.stated().mode, None);
    }

    // Unreadable/malformed settings fail closed to Tier::Ask (not AutoEdit).
    std::fs::write(config.join("settings.json"), "{broken").unwrap();
    for ceiling in [
        Ceiling::launched(&recipe),
        Ceiling::conversation(Provider::Claude, Some("bypassPermissions"), &recipe),
    ] {
        assert!(
            ceiling
                .sandbox()
                .as_deref()
                .is_some_and(|reason| reason.contains("couldn't read"))
        );
        assert_eq!(ceiling.tier(), Tier::Ask);
        assert!(!ceiling.may_approve());
        assert_eq!(
            ceiling.child(Provider::Claude, None).as_deref(),
            Ok("default")
        );
        assert_eq!(ceiling.stated().mode, None);
    }

    // An observed Claude CLI cannot turn an outer unreadable settings layer
    // (Tier::Ask) into `sandbox.enabled: true` (Tier::AutoEdit) by writing
    // `{"sandbox":{"enabled":true}}` into project local settings.
    std::fs::write(&local_settings, r#"{"sandbox":{"enabled":true}}"#).unwrap();
    let observed_broken = Ceiling::observed_terminal(&recipe, "observed-broken-sandbox");
    assert!(
        observed_broken
            .sandbox()
            .as_deref()
            .is_some_and(|reason| reason.contains("couldn't read"))
    );
    assert_eq!(observed_broken.tier(), Tier::Ask);
    assert!(!observed_broken.may_approve());
    assert_eq!(observed_broken.stated().mode, None);
    std::fs::remove_file(&local_settings).unwrap();
}

/// A native conversation names only the modes its provider confirms, so
/// while it confirms none cagents ranks, its launch caps it below asking.
#[cfg(feature = "host")]
#[test]
fn an_unconfirmed_conversation_keeps_a_strict_launch() {
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "codex".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    // As an agent's launch names it, with a reasoning effort.
    let read_only = recipe(&[
        "--config",
        "model_reasoning_effort=low",
        "--ask-for-approval",
        "untrusted",
        "--sandbox",
        "read-only",
    ]);
    let ceiling = Ceiling::conversation(Provider::Codex, None, &read_only);
    assert_eq!(ceiling.tier(), Tier::ReadOnly);
    assert_eq!(
        ceiling.child(Provider::Codex, None).as_deref(),
        Ok("untrusted/read-only")
    );
    assert!(
        ceiling
            .child(Provider::Codex, Some("untrusted/workspace-write"))
            .is_err()
    );
    // A launch looser than asking is capped at asking.
    let full = recipe(&["-a", "never", "-s", "danger-full-access"]);
    assert_eq!(
        Ceiling::conversation(Provider::Codex, None, &full).tier(),
        Tier::Ask
    );
    // A confirmed mode is the provider's word, whatever the launch said.
    assert_eq!(
        Ceiling::conversation(Provider::Codex, Some("workspaceWrite"), &read_only).tier(),
        Tier::AutoEdit
    );
    // Unconfirmed, the launch's sandbox is the session's.
    let unsandboxed = recipe(&["-a", "untrusted", "-s", "danger-full-access"]);
    assert_eq!(
        Ceiling::conversation(Provider::Codex, None, &unsandboxed).sandbox(),
        None
    );
}

/// Newer versions of Codex have no `on-failure`, so a conversation launched
/// with it confirms `on-request`, with the person as who answers. Its child
/// gets `on-failure` too, under which nobody else ever answers.
#[cfg(feature = "host")]
#[test]
fn a_child_of_a_conversation_launched_with_on_failure_gets_that_too() {
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "codex".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let child = |confirmed, arguments: &[&str]| {
        Ceiling::conversation(Provider::Codex, Some(confirmed), &recipe(arguments))
            .child(Provider::Codex, None)
            .unwrap()
    };
    let launched = ["--ask-for-approval", "on-failure", "-s", "workspace-write"];
    // In the sandbox it has now, whatever it was launched with.
    for (confirmed, given) in [
        ("workspaceWrite", "on-failure/workspace-write"),
        ("readOnly", "on-failure/read-only"),
        (
            "on-request/danger-full-access",
            "on-failure/danger-full-access",
        ),
        // Another policy was chosen since.
        ("untrusted/read-only", "untrusted/read-only"),
        ("never/workspace-write", "never/workspace-write"),
    ] {
        assert_eq!(child(confirmed, &launched), given, "{confirmed}");
    }
    assert_eq!(
        child("readOnly", &["-a", "on-failure"]),
        "on-failure/read-only"
    );
    // The last one named counts.
    for launched in [
        &["-a", "on-failure", "-a", "on-request"][..],
        &["-a", "on-request", "-s", "read-only"],
        &[],
    ] {
        assert_eq!(
            child("workspaceWrite", launched),
            "on-request/workspace-write"
        );
    }
    // It admits what `on-request` does, and has the person answer there too.
    let ceiling =
        Ceiling::conversation(Provider::Codex, Some("workspaceWrite"), &recipe(&launched));
    for (mode, admitted) in [
        ("on-request", Some("on-failure/workspace-write")),
        ("on-request/read-only", Some("on-failure/read-only")),
        ("untrusted/read-only", Some("untrusted/read-only")),
        ("never/workspace-write", None),
        ("on-request/danger-full-access", None),
    ] {
        let given = ceiling.child(Provider::Codex, Some(mode));
        assert_eq!(given.ok().as_deref(), admitted, "{mode}");
    }
}

/// A native Muse conversation that withholds writes or the shell starts
/// no child above asking, whatever mode Muse confirms.
#[cfg(feature = "host")]
#[test]
fn a_muse_conversation_withholding_tools_counts_as_asking() {
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "muse".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    for withheld in ["--disable-write", "--disable-shell"] {
        let ceiling = Ceiling::conversation(Provider::Muse, Some("auto"), &recipe(&[withheld]));
        assert_eq!(ceiling.tier(), Tier::Ask, "{withheld}");
        assert_eq!(
            ceiling.child(Provider::Claude, Some("acceptEdits")),
            Err("This agent runs in auto mode with writes or the shell withheld, so it counts as asking for approval, and it can't start a Claude Code child in acceptEdits. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        // A stricter confirmed mode keeps its own ceiling.
        assert_eq!(
            Ceiling::conversation(Provider::Muse, Some("dontAsk"), &recipe(&[withheld])),
            Ceiling::confirmed(Provider::Muse, Some("dontAsk"))
        );
    }
    // Without either, and with either only as the prompt, the confirmed
    // mode stands (capped at AutoEdit while Muse's default sandbox is on,
    // and AutoRun when `--disable-sandbox` turns it off, #7872).
    for arguments in [&[][..], &["--", "--disable-write"][..]] {
        assert_eq!(
            Ceiling::conversation(Provider::Muse, Some("auto"), &recipe(arguments)).tier(),
            Tier::AutoEdit,
            "{arguments:?}"
        );
    }
    assert_eq!(
        Ceiling::conversation(
            Provider::Muse,
            Some("auto"),
            &recipe(&["--disable-sandbox"])
        )
        .tier(),
        Tier::AutoRun
    );
    // Only Muse's switches.
    assert_eq!(
        Ceiling::conversation(Provider::Omp, Some("yolo"), &recipe(&["--disable-write"])).tier(),
        Tier::Full
    );
}

#[cfg(feature = "host")]
#[test]
fn a_sandboxed_antigravity_conversation_cannot_delegate_unsandboxed_bypass() {
    let mut recipe = crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: vec!["--sandbox".into()],
        working_directory: "/".into(),
        environment: [("HOME".into(), "/nonexistent-home".into())].into(),
        unset_environment: Default::default(),
    };
    for mode in [BYPASS, "auto"] {
        let sandboxed = Ceiling::conversation(Provider::Antigravity, Some(mode), &recipe);
        assert_eq!(sandboxed.tier(), Tier::AutoEdit);
        assert!(!sandboxed.may_approve());
        assert_eq!(sandboxed.keeps_sandbox(), KeepsSandbox::Yes);
        assert_eq!(
            sandboxed.child(Provider::Antigravity, None).as_deref(),
            Ok(mode)
        );
        assert_eq!(
            sandboxed
                .child(Provider::Claude, Some("acceptEdits"))
                .as_deref(),
            Ok("acceptEdits")
        );
        assert!(
            sandboxed
                .child(Provider::Claude, Some("bypassPermissions"))
                .is_err()
        );
        assert!(
            sandboxed
                .child(Provider::Codex, Some("never/danger-full-access"))
                .is_err()
        );
    }

    // Unsandboxed, its bypass is nothing asking; restrictions its
    // account settings add are the native chat's to report.
    recipe.arguments.clear();
    let unrestricted = Ceiling::conversation(Provider::Antigravity, Some(BYPASS), &recipe);
    assert!(unrestricted.may_approve());
    assert_eq!(unrestricted.keeps_sandbox(), KeepsSandbox::No);
    assert_eq!(
        unrestricted.child(Provider::Antigravity, None).as_deref(),
        Ok(BYPASS)
    );
}

#[cfg(feature = "host")]
#[test]
fn a_restricted_antigravity_terminal_cannot_delegate_auto() {
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
        working_directory: "/".into(),
        environment: [("HOME".into(), "/nonexistent-home".into())].into(),
        unset_environment: Default::default(),
    };
    let sandboxed = Ceiling::launched(&recipe(&["--mode", "auto", "--sandbox"]));
    assert_eq!(sandboxed.tier(), Tier::AutoEdit);
    assert_eq!(sandboxed.keeps_sandbox(), KeepsSandbox::Yes);
    assert_eq!(
        sandboxed
            .child(Provider::Antigravity, Some("auto"))
            .as_deref(),
        Ok("auto")
    );
    assert!(sandboxed.child(Provider::Claude, Some("auto")).is_err());
    for restriction in [
        &[
            "--mode",
            "auto",
            "--settings",
            crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
        ][..],
        &[
            "--mode",
            "auto",
            "--settings",
            crate::agent::antigravity::TERMINAL_STRICT_SETTINGS,
        ],
        &[
            "--mode",
            "auto",
            "--sandbox",
            "--settings",
            crate::agent::antigravity::TERMINAL_STRICT_SETTINGS,
        ],
    ] {
        let ceiling = Ceiling::launched(&recipe(restriction));
        assert_eq!(ceiling.tier(), Tier::Ask);
        assert!(ceiling.child(Provider::Antigravity, Some("auto")).is_err());
    }
    assert_eq!(
        Ceiling::launched(&recipe(&["--mode", "plan", "--sandbox"])).tier(),
        Tier::ReadOnly
    );
}

/// Sandboxed Muse sessions rank as AutoEdit (matching Codex's workspace-write)
/// across providers, admit same-sandbox Muse children at their own mode, and
/// become Full only when `--disable-sandbox` or `--yolo` turns the sandbox off
/// (#7872).
#[cfg(feature = "host")]
#[test]
fn sandboxed_muse_delegation_ranking_and_same_sandbox_children() {
    let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "muse".into(),
        arguments: arguments.iter().map(|&arg| arg.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let sandboxed = Ceiling::conversation(Provider::Muse, Some(BYPASS), &recipe(&[]));
    assert_eq!(sandboxed.tier(), Tier::AutoEdit);
    assert!(!sandboxed.may_approve());
    assert_eq!(
        sandboxed.child(Provider::Muse, Some("never")).as_deref(),
        Ok("never")
    );
    assert_eq!(sandboxed.child(Provider::Muse, None).as_deref(), Ok(BYPASS));
    assert_eq!(
        sandboxed
            .child(Provider::Claude, Some("acceptEdits"))
            .as_deref(),
        Ok("acceptEdits")
    );
    assert_eq!(
        sandboxed
            .child(Provider::Codex, Some("on-request/workspace-write"))
            .as_deref(),
        Ok("on-request/workspace-write")
    );
    assert!(sandboxed.child(Provider::Claude, Some("auto")).is_err());
    assert!(
        sandboxed
            .child(Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert!(
        sandboxed
            .child(Provider::Codex, Some("never/danger-full-access"))
            .is_err()
    );
    assert!(sandboxed.child(Provider::Omp, Some("write")).is_err());
    // Terminal children cannot escape Muse's sandbox.
    assert!(
        sandboxed
            .terminal_child(&recipe(&["--approval-mode", "never"]))
            .is_ok()
    );
    assert!(
        sandboxed
            .terminal_child(&recipe(&["--approval-mode", "never", "--disable-sandbox"]))
            .is_err()
    );
    assert!(
        sandboxed
            .terminal_child(&recipe(&["--image", "a.png", "--disable-sandbox"]))
            .is_err()
    );

    // Turning off Muse's sandbox restores Full reach.
    for open_flag in ["--disable-sandbox", "--yolo"] {
        let open = Ceiling::conversation(Provider::Muse, Some(BYPASS), &recipe(&[open_flag]));
        assert_eq!(open.tier(), Tier::Full, "{open_flag}");
        assert!(open.may_approve(), "{open_flag}");
        assert_eq!(
            open.child(Provider::Claude, Some("bypassPermissions"))
                .as_deref(),
            Ok("bypassPermissions")
        );
    }
}

/// An Oh My Pi terminal whose command line names no approval mode works
/// in the one its settings name, as Oh My Pi reads them for its
/// directory, profile and configuration files.
#[cfg(all(feature = "host", unix))]
#[test]
fn an_omp_session_without_a_mode_works_in_its_settings_mode() {
    let directory = tempfile::tempdir().unwrap();
    let omp = directory.path().join("omp");
    // Names the mode in the last configuration file, else the profile's
    // file, else the directory's `mode`.
    let script = "#!/bin/sh\n\
             [ \"$*\" = 'config get tools.approvalMode --json' ] || exit 2\n\
             file=mode\n\
             [ -n \"$OMP_PROFILE\" ] && file=\"$OMP_PROFILE\"\n\
             [ -n \"$PI_CONFIG_FILES\" ] && file=\"${PI_CONFIG_FILES##*:}\"\n\
             printf '{\"key\":\"tools.approvalMode\",\"value\":\"%s\"}' \"$(cat \"$file\")\"\n";
    crate::test_fixture::write_script(&omp, script).unwrap();
    let project = |name: &str, files: &[(&str, &str)]| {
        let project = directory.path().join(name);
        for (file, mode) in files {
            let file = project.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, mode).unwrap();
        }
        project
    };
    let recipe = |project: &std::path::Path, arguments: &[&str]| crate::model::LaunchRecipe {
        program: omp.to_string_lossy().into_owned(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: project.into(),
        environment: Default::default(),
        unset_environment: ["OMP_PROFILE", "PI_PROFILE", "PI_CONFIG_FILES"]
            .map(str::to_owned)
            .into(),
    };
    let write = project(
        "write",
        &[
            ("mode", "write"),
            ("work", "yolo"),
            ("extra.yml", "always-ask"),
            ("sub/mode", "yolo"),
        ],
    );
    for (arguments, tier) in [
        (&[][..], Tier::AutoEdit),
        (&["--profile", "work"], Tier::Full),
        (&["--profile=work", "--config", "extra.yml"], Tier::Ask),
        (&["--cwd", "sub"], Tier::Full),
        // The command line's mode is not its settings'.
        (&["--approval-mode", "always-ask"], Tier::Ask),
    ] {
        assert_eq!(
            Ceiling::launched(&recipe(&write, arguments)).tier(),
            tier,
            "{arguments:?}"
        );
    }
    let yolo = project("yolo", &[("mode", "yolo")]);
    let terminal = Ceiling::launched(&recipe(&yolo, &[]));
    assert!(terminal.may_approve());
    assert_eq!(terminal.child(Provider::Omp, None).as_deref(), Ok("yolo"));
    // A value Oh My Pi doesn't know, or none at all, counts as asking.
    let unknown = project("unknown", &[("mode", "sometimes")]);
    assert_eq!(Ceiling::launched(&recipe(&unknown, &[])).tier(), Tier::Ask);
    let unreadable = project("unreadable", &[]);
    assert_eq!(
        Ceiling::launched(&recipe(&unreadable, &[])).tier(),
        Tier::Ask
    );

    // A terminal's is read as it starts, and an agent that then edits the
    // settings has no more for it, whichever daemon holds the terminal.
    let edited = project("edited", &[("mode", "write")]);
    let terminal = recipe(&edited, &[]);
    let launched = Ceiling::terminal_launch_snapshot(&terminal).unwrap();
    assert_eq!(launched.tier(), Tier::AutoEdit);
    std::fs::write(edited.join("mode"), "yolo").unwrap();
    assert_eq!(Ceiling::launched(&terminal).tier(), Tier::Full);
    let held = LaunchedCeiling::from(&launched);
    assert_eq!(
        Ceiling::terminal_taken_up(&terminal, Some(held)),
        Some(launched)
    );
    // One whose settings couldn't be read as it started asks.
    let unread = Ceiling::terminal_launch_snapshot(&recipe(&unreadable, &[]));
    assert_eq!(unread.unwrap().tier(), Tier::Ask);
    // So does one that an earlier version started, which noted nothing.
    assert_eq!(
        Ceiling::terminal_taken_up(&terminal, None).unwrap().tier(),
        Tier::Ask
    );
}

/// Oh My Pi's `write` approves edits, so a lead in it starts what
/// accepting edits allows. It also approves writes outside the workspace
/// and every MCP tool, so another provider's lead starts an Oh My Pi
/// child in it only where nothing asks.
#[test]
fn omp_write_gives_edits_and_takes_a_lead_where_nothing_asks() {
    let omp = Ceiling::confirmed(Provider::Omp, Some("write"));
    assert_eq!(omp.tier(), Tier::AutoEdit);
    assert!(!omp.may_approve());
    assert!(omp.child(Provider::Claude, Some("acceptEdits")).is_ok());
    assert!(
        omp.child(Provider::Codex, Some("on-request/workspace-write"))
            .is_ok()
    );
    assert!(omp.child(Provider::Claude, Some("auto")).is_err());
    // Its own provider compares exactly.
    assert_eq!(omp.child(Provider::Omp, None).as_deref(), Ok("write"));
    assert!(omp.child(Provider::Omp, Some("yolo")).is_err());
    for (provider, mode) in [
        (Provider::Claude, "acceptEdits"),
        (Provider::Claude, "auto"),
        (Provider::Codex, "on-request/workspace-write"),
    ] {
        let lead = Ceiling::confirmed(provider, Some(mode));
        assert_eq!(
            lead.child(Provider::Omp, Some("write")),
            Err(format!(
                "This agent runs in {mode} mode, so it can't start an Oh My Pi child in write. Without --permission-mode it starts in always-ask, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
            )),
        );
        assert_eq!(lead.child(Provider::Omp, None).as_deref(), Ok("always-ask"));
    }
    assert!(
        Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"))
            .child(Provider::Omp, Some("write"))
            .is_ok()
    );
}

/// OpenCode runs commands without asking in every mode it has, so only a
/// session where nothing asks starts one, or an OpenCode agent in a mode no
/// looser than its own.
#[test]
fn only_a_lead_where_nothing_asks_starts_opencode() {
    for (provider, mode) in [
        (Provider::Claude, "plan"),
        (Provider::Claude, "dontAsk"),
        (Provider::Claude, "default"),
        (Provider::Claude, "acceptEdits"),
        (Provider::Claude, "auto"),
        (Provider::Codex, "untrusted/read-only"),
        (Provider::Codex, "never/workspace-write"),
        (Provider::Antigravity, "default"),
        (Provider::Muse, "manual"),
        (Provider::Omp, "always-ask"),
        (Provider::Omp, "write"),
    ] {
        let lead = Ceiling::confirmed(provider, Some(mode));
        for requested in [None, Some("plan"), Some("default"), Some("build")] {
            assert!(
                lead.child(Provider::OpenCode, requested).is_err(),
                "{provider:?} {mode} {requested:?}"
            );
        }
    }
    assert!(
        Ceiling::unknown()
            .child(Provider::OpenCode, Some("plan"))
            .is_err()
    );
    assert_eq!(
        Ceiling::confirmed(Provider::Claude, Some("default")).child(Provider::OpenCode, None),
        Err("This agent runs in default mode, and OpenCode has no mode that strict, so it can't start one.".into())
    );
    let free = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    assert_eq!(
        free.child(Provider::OpenCode, None).as_deref(),
        Ok("default")
    );
    assert!(free.child(Provider::OpenCode, Some("plan")).is_ok());

    // Its own children compare exactly, and it gives no other provider's
    // agent more than asking: its settings may make it ask.
    let build = Ceiling::confirmed(Provider::OpenCode, Some("default"));
    let plan = Ceiling::confirmed(Provider::OpenCode, Some("plan"));
    assert_eq!(
        build.child(Provider::OpenCode, None).as_deref(),
        Ok("default")
    );
    assert!(build.child(Provider::OpenCode, Some("plan")).is_ok());
    assert_eq!(plan.child(Provider::OpenCode, None).as_deref(), Ok("plan"));
    assert!(plan.child(Provider::OpenCode, Some("default")).is_err());
    assert_eq!(
        build.child(Provider::Claude, None).as_deref(),
        Ok("default")
    );
    assert!(build.child(Provider::Claude, Some("acceptEdits")).is_err());
    assert_eq!(plan.child(Provider::Claude, None).as_deref(), Ok("plan"));
    assert_eq!(asks(Provider::OpenCode, "default"), None);
}

/// Nor does a terminal running OpenCode get round that.
#[cfg(feature = "host")]
#[test]
fn an_opencode_terminal_needs_a_lead_where_nothing_asks() {
    let terminal = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "opencode".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let claude = Ceiling::confirmed(Provider::Claude, Some("default"));
    assert_eq!(
        claude.terminal_child(&terminal(&["--agent", "plan"])),
        Err("This agent runs in default mode, so it can't start a terminal running OpenCode in plan mode. Ask the person to start the terminal.".into())
    );
    let free = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    let build = Ceiling::confirmed(Provider::OpenCode, Some("default"));
    for (arguments, from_build) in [
        (&["--agent", "build"][..], true),
        (&["--agent", "plan"], true),
        // Its settings choose the agent.
        (&[], false),
        // One of the person's own.
        (&["--agent", "reviewer"], false),
        // Approves what the mode would ask about.
        (&["--agent", "build", "--auto"], false),
    ] {
        let terminal = terminal(arguments);
        assert!(claude.terminal_child(&terminal).is_err(), "{arguments:?}");
        assert_eq!(free.terminal_child(&terminal), Ok(()), "{arguments:?}");
        assert_eq!(
            build.terminal_child(&terminal).is_ok(),
            from_build,
            "{arguments:?}"
        );
    }
}

/// An OpenCode session in an agent cagents doesn't know may be held to less
/// than Build is, so it starts no OpenCode agent of its own.
#[cfg(feature = "host")]
#[test]
fn an_opencode_session_in_an_unknown_agent_starts_no_opencode() {
    let launched = |arguments: &[&str]| crate::model::LaunchRecipe {
        program: "opencode".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    for arguments in [&[][..], &["--agent", "build"], &["--agent", "plan"]] {
        let recipe = launched(arguments);
        for ceiling in [
            Ceiling::conversation(Provider::OpenCode, Some("reviewer"), &recipe),
            Ceiling::ended_conversation(Provider::OpenCode, "reviewer", &recipe),
        ] {
            assert_eq!(ceiling.tier(), Tier::Ask, "{arguments:?}");
            for requested in [None, Some("plan"), Some("default")] {
                assert!(
                    ceiling.child(Provider::OpenCode, requested).is_err(),
                    "{arguments:?} {requested:?}"
                );
            }
        }
    }
    // One that confirmed its mode goes by that.
    assert_eq!(
        Ceiling::conversation(Provider::OpenCode, Some("default"), &launched(&[]))
            .child(Provider::OpenCode, None)
            .as_deref(),
        Ok("default")
    );
    // A terminal goes by its command line, and its settings choose the agent
    // when that names none.
    assert!(
        Ceiling::launched(&launched(&[]))
            .child(Provider::OpenCode, None)
            .is_err()
    );
    assert_eq!(
        Ceiling::launched(&launched(&["--agent", "plan"]))
            .child(Provider::OpenCode, None)
            .as_deref(),
        Ok("plan")
    );
}

/// An OpenCode terminal stays within the agent that started it, also once
/// that runs in a stricter mode than it did.
#[test]
fn an_opencode_session_under_another_agent_gives_no_more_than_that_one_does() {
    let lead = |mode| Ceiling::confirmed(Provider::Claude, Some(mode));
    for (mode, tier, claude) in [
        ("default", Tier::Ask, "default"),
        ("plan", Tier::ReadOnly, "plan"),
    ] {
        let own = Ceiling::confirmed(Provider::OpenCode, Some(mode));
        for strict in ["default", "acceptEdits", "auto"] {
            let held = own.clone().within(lead(strict));
            assert_eq!(held.tier(), tier, "{mode} {strict}");
            for requested in [None, Some("plan"), Some("default")] {
                assert!(
                    held.child(Provider::OpenCode, requested).is_err(),
                    "{mode} {strict} {requested:?}"
                );
            }
            assert_eq!(held.child(Provider::Claude, None).as_deref(), Ok(claude));
            assert_eq!(Ceiling::from_stated(&held.stated()), Ok(held));
        }
        // Where nothing asks the lead, it keeps its own mode.
        assert_eq!(own.clone().within(lead("bypassPermissions")), own);

        // So it does not under an OpenCode agent cagents doesn't know,
        // whichever of the two started the other, and whoever started both.
        let unknown = Ceiling::confirmed(Provider::OpenCode, Some("reviewer"));
        let bypass = lead("bypassPermissions");
        for held in [
            own.clone().within(unknown.clone()),
            unknown.clone().within(own.clone()),
            own.clone().within(unknown.clone()).within(bypass.clone()),
            own.clone().within(bypass.clone()).within(unknown.clone()),
            own.clone().within(bypass).within(lead("default")),
        ] {
            assert_eq!(held.tier(), tier, "{held:?}");
            for requested in [None, Some("plan"), Some("default")] {
                assert!(
                    held.child(Provider::OpenCode, requested).is_err(),
                    "{held:?} {requested:?}"
                );
            }
        }
    }
    // Between its own modes, the stricter one counts.
    let build = Ceiling::confirmed(Provider::OpenCode, Some("default"));
    let plan = Ceiling::confirmed(Provider::OpenCode, Some("plan"));
    assert_eq!(build.clone().within(plan.clone()), plan);
    assert_eq!(plan.clone().within(build), plan);

    // Oh My Pi's `write` reaches further than its tier too.
    let write = Ceiling::confirmed(Provider::Omp, Some("write"));
    let held = write.clone().within(lead("acceptEdits"));
    assert_eq!(held.tier(), Tier::AutoEdit);
    assert!(held.child(Provider::Omp, Some("write")).is_err());
    assert_eq!(held.child(Provider::Omp, None).as_deref(), Ok("always-ask"));
    let yolo = Ceiling::confirmed(Provider::Omp, Some("yolo"));
    assert_eq!(write.clone().within(yolo), write);
}

#[test]
fn a_draft_mode_allows_no_more_than_itself_and_the_freer_ones() {
    for (provider, freest_first) in [
        (
            Provider::Claude,
            &["bypassPermissions", "auto", "acceptEdits", "manual"][..],
        ),
        (Provider::Codex, &["yolo", "workspaceWrite", "readOnly"][..]),
    ] {
        for (index, chosen) in freest_first.iter().enumerate() {
            for (other, mode) in freest_first.iter().enumerate() {
                assert_eq!(
                    allows_no_more(provider, chosen, mode),
                    other >= index,
                    "{chosen} {mode}"
                );
            }
            assert!(!allows_no_more(provider, "future", chosen));
            assert!(!allows_no_more(provider, chosen, "future"));
        }
    }
    assert!(allows_no_more(Provider::Claude, "future", "future"));
    // An older name for the same mode.
    assert!(allows_no_more(Provider::Claude, "default", "manual"));
}

#[test]
fn a_chat_goes_on_only_without_a_mode_that_allows_more() {
    let goes_on = |asked, in_force| goes_on_without(Provider::Codex, asked, in_force);
    assert!(goes_on("yolo", Some("workspaceWrite")));
    assert!(!goes_on("readOnly", Some("workspaceWrite")));
    assert!(!goes_on("yolo", None));
    assert!(!goes_on("yolo", Some("future")));
    assert!(!goes_on("future", Some("readOnly")));
}

#[test]
fn within_picks_stricter_mode_within_the_same_tier() {
    let default = Ceiling::confirmed(Provider::Claude, Some("default"));
    let dont_ask = Ceiling::confirmed(Provider::Claude, Some("dontAsk"));
    assert_eq!(default.clone().within(dont_ask.clone()), dont_ask);
    assert_eq!(dont_ask.clone().within(default), dont_ask);
    let unranked = Ceiling::confirmed(Provider::Claude, None);
    assert_eq!(unranked.clone().within(dont_ask.clone()), dont_ask);
    assert_eq!(dont_ask.clone().within(unranked), dont_ask);
}

#[test]
fn a_ceiling_keeps_to_a_sandbox_through_any_provider() {
    let confirmed = |provider| Ceiling::confirmed(provider, Some("default"));
    let sandboxed = confirmed(Provider::Antigravity).restricted(Restriction::Sandbox);
    let unreadable = confirmed(Provider::Antigravity).restricted(Restriction::UnreadableSettings);
    for provider in Provider::ALL {
        let own = confirmed(provider);
        assert_eq!(own.keeps_sandbox(), KeepsSandbox::No, "{provider:?}");
        for (other, kept) in [
            (&sandboxed, KeepsSandbox::Yes),
            (&unreadable, KeepsSandbox::Unknown),
            (&Ceiling::unknown(), KeepsSandbox::Unknown),
        ] {
            let inner = own.clone().within(other.clone());
            assert_eq!(inner.keeps_sandbox(), kept, "{provider:?}");
            let outer = other.clone().within(own.clone());
            assert_eq!(outer.keeps_sandbox(), kept, "{provider:?}");
        }
    }
    assert_eq!(
        unreadable.within(sandboxed).keeps_sandbox(),
        KeepsSandbox::Yes
    );
}

#[cfg(feature = "host")]
#[test]
fn terminal_launch_snapshot_captures_file_settings() {
    let home = tempfile::tempdir().unwrap();
    let agy_dir = home.path().join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&agy_dir).unwrap();
    let agy_settings = agy_dir.join("settings.json");
    std::fs::write(&agy_settings, r#"{"permissions":{"deny":["command(rm)"]}}"#).unwrap();
    let agy = crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: "/".into(),
        environment: [("HOME".into(), home.path().display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let snapshot = Ceiling::terminal_launch_snapshot(&agy).expect("agy snapshot");
    assert_eq!(snapshot.tier(), Tier::Ask);

    // Removing the deny rule changes a live read, but the snapshot stays capped.
    std::fs::write(&agy_settings, r#"{}"#).unwrap();
    let current = Ceiling::launched(&agy);
    assert_eq!(current.tier(), Tier::Full);
    assert_eq!(snapshot.within(current).tier(), Tier::Ask);

    // A program that is no agent has none.
    let shell = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    assert_eq!(Ceiling::terminal_launch_snapshot(&shell), None);
}

#[test]
fn unknown_or_non_provider_child_ceiling_disables_unconfined_bypass() {
    let claude_default = Ceiling::confirmed(Provider::Claude, Some("default"));
    let claude_plan = Ceiling::confirmed(Provider::Claude, Some("plan"));
    let codex_ws = Ceiling::confirmed(Provider::Codex, Some("on-request/workspace-write"));

    assert!(claude_default.allows_unconfined_bypass());
    assert!(claude_plan.allows_unconfined_bypass());
    assert!(codex_ws.allows_unconfined_bypass());
    assert!(!Ceiling::unknown().allows_unconfined_bypass());

    // Absorbing `Ceiling::unknown()` in either argument position must disable
    // unconfined sandbox bypass even when `provider` stays `Some(...)`.
    assert!(
        !claude_default
            .clone()
            .within(Ceiling::unknown())
            .allows_unconfined_bypass()
    );
    assert!(
        !claude_plan
            .clone()
            .within(Ceiling::unknown())
            .allows_unconfined_bypass()
    );
    assert!(
        !Ceiling::unknown()
            .within(claude_plan.clone())
            .allows_unconfined_bypass()
    );
    assert!(
        !Ceiling::unknown()
            .within(codex_ws.clone())
            .allows_unconfined_bypass()
    );

    // Combining two known providers preserves unconfined bypass.
    assert!(
        claude_default
            .within(codex_ws.clone())
            .allows_unconfined_bypass()
    );

    // Non-provider child shell marker disables unconfined bypass and propagates
    // through `within()`.
    let child_shell = codex_ws.clone().without_provider_escalation();
    assert!(!child_shell.allows_unconfined_bypass());
    assert!(child_shell.sandbox().is_some());
    assert!(
        !child_shell
            .clone()
            .within(claude_plan.clone())
            .allows_unconfined_bypass()
    );
    assert!(!claude_plan.within(child_shell).allows_unconfined_bypass());
}

/// A ceiling of which only a part is known differs from one of which nothing
/// is, also where the mode of the known part is no longer named.
#[cfg(feature = "host")]
#[test]
fn a_partly_known_ceiling_is_told_apart_from_an_unknown_one() {
    let unknown = Ceiling::unknown;
    assert!(!unknown().names_mode());
    for mode in ["plan", "default", "acceptEdits", "bypassPermissions"] {
        let known = Ceiling::confirmed(Provider::Claude, Some(mode));
        assert!(known.names_mode(), "{mode}");
        for partly in [
            unknown().within(known.clone()),
            known.clone().within(unknown()),
        ] {
            assert_ne!(partly, unknown(), "{mode}");
            assert!(partly.tier() <= Tier::Ask, "{mode}");
        }
    }
    let silent = Ceiling::confirmed(Provider::Claude, None);
    assert!(!silent.names_mode());
    assert_ne!(silent, unknown());
}
