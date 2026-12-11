use super::*;

fn device(n: u128) -> DeviceId {
    Uuid::from_u128(n).to_string().parse().unwrap()
}

fn at(device_number: u128, path: &str) -> Location {
    Location {
        device: device(device_number),
        path: PathBuf::from(path),
    }
}

fn forge(owner: &str, name: &str) -> RepositoryIdentity {
    RepositoryIdentity {
        forge: Some(GitHubRepoKey::new("github.com", None, owner, name).unwrap()),
        root_commit: Some("a".repeat(40)),
    }
}

fn unpublished(root: char) -> RepositoryIdentity {
    RepositoryIdentity {
        forge: None,
        root_commit: Some(root.to_string().repeat(40)),
    }
}

const LAPTOP: u128 = 1;
const FW16: u128 = 2;

#[test]
fn an_unorganized_location_is_its_own_stable_project() {
    let catalog = Catalog::default();
    let laptop = at(LAPTOP, "/home/user/cagents");
    let fw16 = at(FW16, "/home/user/cagents");
    let first = catalog.resolve(&laptop, "cagents");
    assert_eq!(first, catalog.resolve(&laptop, "cagents"));
    assert!(first.locations().eq([&laptop]));
    // The same path on another device is never the same project by itself.
    assert_ne!(first.id, catalog.resolve(&fw16, "cagents").id);
    assert!(!first.spans_devices());
    assert_eq!(
        catalog
            .arrange([
                (&laptop, "cagents"),
                (&fw16, "cagents"),
                (&laptop, "cagents")
            ])
            .len(),
        2
    );
}

#[test]
fn an_implicit_id_is_fixed_across_releases() {
    // Channels and saved projects refer to this ID, so its derivation must
    // never change.
    assert_eq!(
        CatalogProjectId::implicit(&at(LAPTOP, "/home/user/cagents")).0,
        Uuid::parse_str("32b81a45-8692-8a2a-88ec-b34afb5d550a").unwrap()
    );
}

#[test]
fn a_merged_project_is_listed_once_and_resolves_per_device() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/home/user/cagents");
    let fw16 = at(FW16, "/srv/cagents");
    let id = catalog
        .add_location(&laptop, "cagents", fw16.clone())
        .unwrap();
    assert_eq!(id, CatalogProjectId::implicit(&laptop));

    let arranged = catalog.arrange([(&laptop, "laptop name"), (&fw16, "other name")]);
    assert_eq!(arranged.len(), 1);
    let merged = &arranged[0];
    assert_eq!(merged.id, id);
    // The project keeps the daemon's name it was saved under.
    assert_eq!(merged.name, "cagents");
    assert!(merged.spans_devices());
    assert_eq!(merged.location_on(device(LAPTOP)), Some(&laptop));
    assert_eq!(merged.location_on(device(FW16)), Some(&fw16));
    // A device without a checkout gets nothing, never another device's path.
    assert_eq!(merged.location_on(device(3)), None);
}

#[test]
fn a_project_keeps_one_checkout_per_device_and_each_checkout_one_project() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    catalog.add_location(&laptop, "a", at(FW16, "/a")).unwrap();
    assert_eq!(
        catalog.add_location(&laptop, "a", at(FW16, "/b")),
        Err(CatalogError::DeviceTaken)
    );
    // An implicit project is refused a second checkout on its own device.
    assert_eq!(
        catalog.add_location(&at(3, "/c"), "c", at(3, "/d")),
        Err(CatalogError::DeviceTaken)
    );
    // A checkout in a project that spans devices stays there until a person
    // detaches it, whether it is the project's first checkout or a later one.
    for claimed in [laptop.clone(), at(FW16, "/a")] {
        assert_eq!(
            catalog.add_location(&at(3, "/c"), "c", claimed),
            Err(CatalogError::LocationTaken)
        );
    }
    assert_eq!(catalog.projects().len(), 1, "a refusal saves nothing");
}

#[test]
fn detaching_returns_a_checkout_to_its_own_project() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let id = catalog.add_location(&laptop, "a", fw16.clone()).unwrap();
    assert_eq!(catalog.detach(id, device(FW16)), Ok(fw16.clone()));
    assert_eq!(
        catalog.resolve(&fw16, "a").id,
        CatalogProjectId::implicit(&fw16)
    );
    assert_eq!(catalog.resolve(&laptop, "a").id, id);
    assert_eq!(
        catalog.detach(id, device(LAPTOP)),
        Err(CatalogError::LastLocation)
    );
    assert_eq!(catalog.detach(id, device(3)), Err(CatalogError::NoLocation));
    assert_eq!(
        catalog.detach(CatalogProjectId::fresh(), device(LAPTOP)),
        Err(CatalogError::UnknownProject)
    );
}

#[test]
fn detaching_the_checkout_a_project_grew_from_keeps_ids_unique() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let id = catalog.add_location(&laptop, "a", fw16.clone()).unwrap();
    assert_eq!(id, CatalogProjectId::implicit(&laptop));

    assert_eq!(catalog.detach(id, device(LAPTOP)), Ok(laptop.clone()));
    // The project keeps its ID and its remaining checkout.
    assert_eq!(catalog.resolve(&fw16, "a").id, id);
    // The detached checkout is a project of its own under another ID.
    let detached = catalog.resolve(&laptop, "a");
    assert_ne!(detached.id, id);
    assert!(detached.locations().eq([&laptop]));
    assert_eq!(
        catalog.arrange([(&laptop, "a"), (&fw16, "a")]).len(),
        2,
        "two projects, listed apart"
    );
    validate(&catalog).unwrap();
}

#[test]
fn merges_are_proposed_by_forge_then_root_commit_and_never_for_forks() {
    let catalog = Catalog::default();
    let laptop = at(LAPTOP, "/home/user/cagents");
    let fw16 = at(FW16, "/home/user/cagents");
    let fork = at(3, "/home/user/fork");
    let notes = at(LAPTOP, "/home/user/notes");
    let notes_copy = at(FW16, "/home/user/notes");
    let mirror = at(3, "/home/user/notes-mirror");
    let observed = [
        (laptop.clone(), "cagents"),
        (fw16.clone(), "cagents"),
        (fork.clone(), "fork"),
        (notes.clone(), "notes"),
        (notes_copy.clone(), "notes"),
        (mirror.clone(), "notes"),
    ];
    let mut identities = BTreeMap::new();
    identities.insert(laptop.clone(), forge("CarsonBurke", "cagents"));
    identities.insert(fw16.clone(), forge("carsonburke", "cagents.git"));
    // Same root commit, different forge repository: a fork.
    identities.insert(fork.clone(), forge("someone", "cagents"));
    identities.insert(notes.clone(), unpublished('b'));
    identities.insert(notes_copy.clone(), unpublished('b'));
    // Same root commit, but one side names a forge repository: not enough.
    identities.insert(
        mirror.clone(),
        RepositoryIdentity {
            forge: Some(GitHubRepoKey::new("github.com", None, "x", "notes").unwrap()),
            root_commit: Some("b".repeat(40)),
        },
    );

    let proposals = catalog.propose_merges(device(LAPTOP), &observed, &identities);
    assert_eq!(
        proposals,
        [
            MergeProposal {
                location: fw16.clone(),
                into: CatalogProjectId::implicit(&laptop),
                anchor: laptop.clone(),
                reason: MatchReason::Forge,
            },
            MergeProposal {
                location: notes_copy.clone(),
                into: CatalogProjectId::implicit(&notes),
                anchor: notes.clone(),
                reason: MatchReason::RootCommit,
            },
        ]
    );

    // Once merged, neither side is proposed again.
    let mut merged = catalog.clone();
    merged
        .add_location(&laptop, "cagents", fw16.clone())
        .unwrap();
    assert!(
        merged
            .propose_merges(device(LAPTOP), &observed, &identities)
            .iter()
            .all(|proposal| proposal.location != fw16 && proposal.location != laptop)
    );
}

#[test]
fn proposals_do_not_depend_on_which_device_answered_first() {
    let catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let identities = BTreeMap::from([
        (laptop.clone(), forge("owner", "a")),
        (fw16.clone(), forge("owner", "a")),
    ]);
    let expected = [MergeProposal {
        location: fw16.clone(),
        into: CatalogProjectId::implicit(&laptop),
        anchor: laptop.clone(),
        reason: MatchReason::Forge,
    }];
    for observed in [
        [(laptop.clone(), "a"), (fw16.clone(), "a")],
        [(fw16.clone(), "a"), (laptop.clone(), "a")],
    ] {
        // The primary's checkout receives, whichever was observed first.
        assert_eq!(
            catalog.propose_merges(device(LAPTOP), &observed, &identities),
            expected
        );
    }
    // With fw16 as primary, the laptop's checkout is the one offered.
    let observed = [(laptop.clone(), "a"), (fw16.clone(), "a")];
    assert_eq!(
        catalog.propose_merges(device(FW16), &observed, &identities)[0].location,
        laptop
    );
}

#[test]
fn a_checkout_is_offered_to_a_project_that_already_spans_devices() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let third = at(3, "/srv/a");
    let id = catalog.add_location(&laptop, "a", fw16.clone()).unwrap();
    let identities = BTreeMap::from([
        (laptop.clone(), forge("owner", "a")),
        (fw16.clone(), forge("owner", "a")),
        (third.clone(), forge("owner", "a")),
    ]);
    // Observed before the organized project, the third checkout still joins it.
    let observed = [(third.clone(), "a"), (laptop.clone(), "a"), (fw16, "a")];
    assert_eq!(
        catalog.propose_merges(device(3), &observed, &identities),
        [MergeProposal {
            location: third,
            into: id,
            anchor: laptop,
            reason: MatchReason::Forge,
        }]
    );
}

#[test]
fn a_declined_or_detached_pair_is_not_proposed_again() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let observed = [(laptop.clone(), "a"), (fw16.clone(), "a")];
    let identities = BTreeMap::from([
        (laptop.clone(), forge("owner", "a")),
        (fw16.clone(), forge("owner", "a")),
    ]);
    let proposals = catalog.propose_merges(device(LAPTOP), &observed, &identities);
    catalog.decline(&proposals[0]);
    assert!(
        catalog
            .propose_merges(device(LAPTOP), &observed, &identities)
            .is_empty()
    );

    // Adding it by hand anyway clears the decline, and detaching records one.
    let id = catalog.add_location(&laptop, "a", fw16.clone()).unwrap();
    catalog.detach(id, device(FW16)).unwrap();
    assert!(
        catalog
            .propose_merges(device(LAPTOP), &observed, &identities)
            .is_empty()
    );
    // Declines stay bounded however many accumulate.
    for n in 0..(MAX_DECLINED as u128 + 10) {
        catalog.decline(&MergeProposal {
            location: at(100 + n, "/x"),
            into: id,
            anchor: laptop.clone(),
            reason: MatchReason::Forge,
        });
    }
    assert_eq!(catalog.declined.len(), MAX_DECLINED);
}

#[test]
fn names_are_trimmed_and_bounded() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    for invalid in ["", "   ", &"x".repeat(MAX_NAME_CHARACTERS + 1)] {
        assert_eq!(
            catalog.rename(&laptop, invalid.into()),
            Err(CatalogError::InvalidName)
        );
    }
    assert!(catalog.projects().is_empty(), "a refusal saves nothing");
    let id = catalog.rename(&laptop, "  Cagents  ".into()).unwrap();
    assert_eq!(catalog.project(id).unwrap().name, "Cagents");
}

#[test]
fn a_full_catalog_refuses_new_projects_but_edits_existing_ones() {
    let mut catalog = Catalog::default();
    for n in 0..MAX_PROJECTS {
        catalog
            .rename(&at(LAPTOP, &format!("/p{n}")), format!("p{n}"))
            .unwrap();
    }
    assert_eq!(
        catalog.rename(&at(LAPTOP, "/new"), "new".into()),
        Err(CatalogError::Full)
    );
    assert_eq!(
        catalog.add_location(&at(LAPTOP, "/new"), "new", at(FW16, "/new")),
        Err(CatalogError::Full)
    );
    let id = catalog
        .add_location(&at(LAPTOP, "/p0"), "p0", at(FW16, "/p0"))
        .unwrap();
    // Detaching the original checkout would need a new entry.
    assert_eq!(catalog.detach(id, device(LAPTOP)), Err(CatalogError::Full));
    assert!(catalog.project(id).unwrap().spans_devices(), "unchanged");
    validate(&catalog).unwrap();
}

#[test]
fn updates_persist_atomically_and_keep_unknown_fields() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    assert_eq!(load(&path).unwrap(), Catalog::default());

    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let id = update(&path, |catalog| {
        catalog.add_location(&laptop, "a", fw16.clone())
    })
    .unwrap()
    .unwrap();

    // A newer build's fields survive this build's writes.
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["future"] = serde_json::json!(true);
    value["projects"][0]["color"] = serde_json::json!("teal");
    value["projects"][0]["locations"][1]["worktrees"] = serde_json::json!(["/a-1"]);
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    update(&path, |catalog| catalog.rename(&fw16, "renamed".into()))
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(value["future"], serde_json::json!(true));
    assert_eq!(value["projects"][0]["color"], serde_json::json!("teal"));
    assert_eq!(
        value["projects"][0]["locations"][1]["worktrees"],
        serde_json::json!(["/a-1"])
    );
    let catalog = load(&path).unwrap();
    assert_eq!(catalog.project(id).unwrap().name, "renamed");

    // A refused change writes nothing.
    let before = fs::read(&path).unwrap();
    let refused = update(&path, |catalog| {
        catalog.add_location(&laptop, "a", at(FW16, "/b"))
    })
    .unwrap();
    assert_eq!(refused, Err(CatalogError::DeviceTaken));
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn updates_write_through_a_symlinked_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("elsewhere");
    fs::create_dir(&target).unwrap();
    let target = target.join(FILE_NAME);
    fs::write(&target, b"{}").unwrap();
    let path = directory.path().join(FILE_NAME);
    std::os::unix::fs::symlink(&target, &path).unwrap();
    update(&path, |catalog| {
        catalog.rename(&at(LAPTOP, "/a"), "a".into())
    })
    .unwrap()
    .unwrap();
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(load(&target).unwrap().projects().len(), 1);
}

#[test]
fn a_change_that_would_overflow_the_file_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let long = format!("/{}", "x".repeat(4096));
    let result = update(&path, |catalog| {
        for n in 0..100 {
            catalog.rename(&at(LAPTOP, &format!("{long}{n}")), "p".into())?;
        }
        Ok(())
    });
    assert!(result.is_err());
    assert!(!path.exists(), "nothing was written");
}

#[test]
fn a_catalog_that_reuses_a_checkout_or_device_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let refused = [
        vec![CatalogProject::new(
            "one",
            vec![at(LAPTOP, "/a"), at(LAPTOP, "/b")],
        )],
        vec![
            CatalogProject::new("one", vec![at(LAPTOP, "/a")]),
            CatalogProject::new("two", vec![at(LAPTOP, "/a")]),
        ],
        vec![CatalogProject::new("one", vec![at(LAPTOP, "relative")])],
    ];
    for projects in refused {
        let catalog = Catalog {
            projects,
            ..Catalog::default()
        };
        fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();
        assert!(load(&path).is_err());
    }

    fs::write(&path, vec![b' '; MAX_FILE_BYTES + 1]).unwrap();
    assert!(load(&path).is_err());
}

#[test]
fn projects_a_person_named_on_each_device_can_still_be_merged() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/srv/a");
    let id = catalog.rename(&laptop, "Agents".into()).unwrap();
    let renamed_on_fw16 = catalog.rename(&fw16, "Agents (fw16)".into()).unwrap();
    let observed = [(fw16.clone(), "a"), (laptop.clone(), "a")];
    let identities = BTreeMap::from([
        (laptop.clone(), forge("owner", "a")),
        (fw16.clone(), forge("owner", "a")),
    ]);
    let proposals = catalog.propose_merges(device(LAPTOP), &observed, &identities);
    assert_eq!(
        proposals,
        [MergeProposal {
            location: fw16.clone(),
            into: id,
            anchor: laptop.clone(),
            reason: MatchReason::Forge,
        }]
    );
    // The caller can name the project that will be folded in.
    assert_eq!(catalog.claimed(&fw16).unwrap().name, "Agents (fw16)");

    assert_eq!(catalog.add_location(&laptop, "a", fw16.clone()), Ok(id));
    assert_eq!(catalog.projects().len(), 1);
    assert!(catalog.project(renamed_on_fw16).is_none());
    assert_eq!(catalog.resolve(&fw16, "a").id, id);
    validate(&catalog).unwrap();

    // Detaching the original checkout and adding it back restores one
    // project, without a second entry left behind.
    let original = catalog.detach(id, device(LAPTOP)).unwrap();
    assert_eq!(catalog.projects().len(), 2);
    assert_eq!(catalog.add_location(&fw16, "a", original), Ok(id));
    assert_eq!(catalog.projects().len(), 1);
    validate(&catalog).unwrap();
}

#[test]
fn a_project_is_not_offered_two_checkouts_on_one_device() {
    let catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let clone = at(FW16, "/a");
    let other_clone = at(FW16, "/b");
    let identities = BTreeMap::from([
        (laptop.clone(), forge("owner", "a")),
        (clone.clone(), forge("owner", "a")),
        (other_clone.clone(), forge("owner", "a")),
    ]);
    let observed = [
        (laptop.clone(), "a"),
        (clone.clone(), "a"),
        (other_clone.clone(), "a"),
    ];
    let proposals = catalog.propose_merges(device(LAPTOP), &observed, &identities);
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    assert_eq!(proposals[0].into, CatalogProjectId::implicit(&laptop));
}

#[test]
fn loading_keeps_only_the_newest_declines() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let declined: Vec<_> = (0..MAX_DECLINED as u128 + 5)
        .map(|n| Declined {
            location: at(100 + n, "/x"),
            project: CatalogProjectId::fresh(),
        })
        .collect();
    let catalog = Catalog {
        declined: declined.clone(),
        ..Catalog::default()
    };
    fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert_eq!(load(&path).unwrap().declined, declined[5..]);
}

#[test]
fn a_checkout_detached_after_moving_projects_keeps_ids_unique() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let third = at(3, "/x");
    let grew_from_laptop = catalog.add_location(&laptop, "a", fw16.clone()).unwrap();
    catalog.detach(grew_from_laptop, device(LAPTOP)).unwrap();
    // The laptop's checkout moves to another project, then leaves it.
    let other = catalog.add_location(&third, "x", laptop.clone()).unwrap();
    assert_eq!(catalog.detach(other, device(LAPTOP)), Ok(laptop.clone()));

    let arranged = catalog.arrange([(&laptop, "a"), (&fw16, "a"), (&third, "x")]);
    assert_eq!(arranged.len(), 3, "{arranged:?}");
    assert_eq!(catalog.resolve(&fw16, "a").id, grew_from_laptop);
    assert_ne!(catalog.resolve(&laptop, "a").id, grew_from_laptop);
    validate(&catalog).unwrap();
}
