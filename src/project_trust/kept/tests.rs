use super::*;

/// What `trust` holds a conversation to, as its server's record passes it on.
fn passed_on(trust: &CodexTrust) -> KeptLimits {
    let record = serde_json::to_string(&KeptLimits::of(trust)).unwrap();
    serde_json::from_str(&record).unwrap()
}

/// With something in all that a record keeps.
fn off() -> CodexTrust {
    let settings = json!({"web_search": "disabled", "sandbox_workspace_write": {}});
    CodexTrust {
        projects: json!({"/work": {"trust_level": "untrusted"}}),
        modes: [("approvalPolicy", "on-request"), ("sandbox", "read-only")].into(),
        limits: [("approvalPolicy", "untrusted")].into(),
        resumed: [("approvalPolicy", "untrusted")].into(),
        saved: Some(SavedSandbox {
            mode: Some("workspace-write"),
            workspace: WORKSPACE
                .map(|setting| (setting, setting != "networkAccess"))
                .into(),
            ..Default::default()
        }),
        settings: settings.as_object().unwrap().clone(),
        ..Default::default()
    }
}

#[test]
fn a_chat_is_held_to_the_same_once_its_record_was_passed_on() {
    let off = off();
    assert_eq!(passed_on(&off).restored(None), off);
    // A project nobody trusted leaves the chat its mode, whichever that is.
    let untrusted = CodexTrust {
        saved: None,
        limits: Default::default(),
        resumed: Default::default(),
        ..off
    };
    for picked in [None, Some("yolo")] {
        assert_eq!(passed_on(&untrusted).restored(picked), untrusted);
    }
}

#[test]
fn a_mode_this_version_does_not_know_holds_as_the_strictest() {
    let mut record = serde_json::to_value(KeptLimits::of(&off())).unwrap();
    record["limits"] = json!({"approvalPolicy": "sometimes", "sandbox": "container", "more": "a"});
    record["resumed"] = json!({"sandbox": "container"});
    record["off"]["mode"] = json!("container");
    record["off"]["workspace"]["more"] = json!(true);
    let kept: KeptLimits = serde_json::from_value(record).unwrap();
    let held = kept.restored(None);
    let strictest = [("approvalPolicy", "untrusted"), ("sandbox", "read-only")];
    assert_eq!(held.limits, BTreeMap::from(strictest));
    assert_eq!(held.resumed, BTreeMap::from([strictest[1]]));
    let saved = held.saved.unwrap();
    assert_eq!(saved.mode, Some("read-only"));
    assert_eq!(saved.workspace, off().saved.unwrap().workspace);
}
