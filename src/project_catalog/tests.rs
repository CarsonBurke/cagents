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

const LAPTOP: u128 = 1;
const FW16: u128 = 2;

#[test]
fn an_unorganized_location_is_its_own_stable_project() {
    let catalog = Catalog::default();
    let laptop = at(LAPTOP, "/home/user/cagents");
    let fw16 = at(FW16, "/home/user/cagents");
    let first = catalog.resolve(&laptop, "cagents");
    assert_eq!(first, catalog.resolve(&laptop, "cagents"));
    assert_eq!(first.locations, [laptop.clone()]);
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
fn a_merged_project_is_listed_once_and_resolves_per_device() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/home/user/cagents");
    let fw16 = at(FW16, "/srv/cagents");
    let project = catalog.resolve(&laptop, "cagents");
    catalog.add_location(&project, fw16.clone()).unwrap();

    let arranged = catalog.arrange([(&laptop, "cagents"), (&fw16, "other name")]);
    assert_eq!(arranged.len(), 1);
    let merged = &arranged[0];
    assert_eq!(merged.id, project.id);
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
    let project = catalog.resolve(&laptop, "a");
    catalog.add_location(&project, at(FW16, "/a")).unwrap();
    let project = catalog.project(project.id).unwrap().clone();
    assert_eq!(
        catalog.add_location(&project, at(FW16, "/b")),
        Err(CatalogError::DeviceTaken)
    );
    // A checkout in an organized project with other checkouts stays there
    // until a person detaches it.
    let other = catalog.resolve(&at(3, "/c"), "c");
    assert_eq!(
        catalog.add_location(&other, laptop.clone()),
        Err(CatalogError::LocationTaken)
    );
}

#[test]
fn detaching_returns_a_checkout_to_its_own_project() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let project = catalog.resolve(&laptop, "a");
    catalog.add_location(&project, fw16.clone()).unwrap();
    assert_eq!(catalog.detach(project.id, device(FW16)), Ok(fw16.clone()));
    assert_eq!(
        catalog.resolve(&fw16, "a").id,
        CatalogProjectId::implicit(&fw16)
    );
    assert_eq!(catalog.resolve(&laptop, "a").id, project.id);
    assert_eq!(
        catalog.detach(project.id, device(LAPTOP)),
        Err(CatalogError::LastLocation)
    );
    assert_eq!(
        catalog.detach(CatalogProjectId::fresh(), device(LAPTOP)),
        Err(CatalogError::UnknownProject)
    );
}

#[test]
fn merges_are_proposed_by_forge_then_root_commit_and_never_for_forks() {
    let catalog = Catalog::default();
    let laptop = at(LAPTOP, "/home/user/cagents");
    let fw16 = at(FW16, "/home/user/cagents");
    let fork = at(3, "/home/user/fork");
    let unpublished = at(LAPTOP, "/home/user/notes");
    let unpublished_copy = at(FW16, "/home/user/notes");
    let observed = [
        (laptop.clone(), "cagents"),
        (fw16.clone(), "cagents"),
        (fork.clone(), "fork"),
        (unpublished.clone(), "notes"),
        (unpublished_copy.clone(), "notes"),
    ];
    let mut identities = BTreeMap::new();
    identities.insert(laptop.clone(), forge("CarsonBurke", "cagents"));
    identities.insert(fw16.clone(), forge("carsonburke", "cagents.git"));
    // Same root commit, different forge repository: a fork.
    identities.insert(fork.clone(), forge("someone", "cagents"));
    let notes = RepositoryIdentity {
        forge: None,
        root_commit: Some("b".repeat(40)),
    };
    identities.insert(unpublished.clone(), notes.clone());
    identities.insert(unpublished_copy.clone(), notes);

    let proposals = catalog.propose_merges(&observed, &identities);
    let laptop_project = catalog.resolve(&laptop, "").id;
    let notes_project = catalog.resolve(&unpublished, "").id;
    assert!(proposals.contains(&MergeProposal {
        location: fw16.clone(),
        into: laptop_project,
        reason: MatchReason::Forge,
    }));
    assert!(proposals.contains(&MergeProposal {
        location: unpublished_copy.clone(),
        into: notes_project,
        reason: MatchReason::RootCommit,
    }));
    assert!(proposals.iter().all(|proposal| proposal.location != fork));
    // A project is never offered a second checkout on a device it covers.
    let arranged = catalog.arrange(observed.iter().map(|(location, name)| (location, *name)));
    for proposal in &proposals {
        let into = arranged.iter().find(|p| p.id == proposal.into).unwrap();
        assert!(into.location_on(proposal.location.device).is_none());
    }
    assert_eq!(proposals.len(), 2, "{proposals:?}");

    // Once merged, neither side is proposed again.
    let mut merged = catalog.clone();
    merged
        .add_location(&merged.resolve(&laptop, "cagents"), fw16.clone())
        .unwrap();
    assert!(
        merged
            .propose_merges(&observed, &identities)
            .iter()
            .all(|proposal| proposal.location != fw16 && proposal.location != laptop)
    );
}

#[test]
fn updates_persist_atomically_and_keep_unknown_fields() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    assert_eq!(load(&path).unwrap(), Catalog::default());

    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let id = update(&path, |catalog| {
        let project = catalog.resolve(&laptop, "a");
        catalog.add_location(&project, fw16.clone())?;
        Ok(project.id)
    })
    .unwrap()
    .unwrap();

    // A newer build's fields survive this build's writes.
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["future"] = serde_json::json!(true);
    value["projects"][0]["color"] = serde_json::json!("teal");
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    update(&path, |catalog| {
        let project = catalog.project(id).unwrap().clone();
        catalog.rename(&project, "renamed".into())
    })
    .unwrap()
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(value["future"], serde_json::json!(true));
    assert_eq!(value["projects"][0]["color"], serde_json::json!("teal"));
    let catalog = load(&path).unwrap();
    assert_eq!(catalog.project(id).unwrap().name, "renamed");

    // A refused change writes nothing.
    let before = fs::read(&path).unwrap();
    let refused = update(&path, |catalog| {
        let project = catalog.project(id).unwrap().clone();
        catalog.add_location(&project, at(FW16, "/b"))
    })
    .unwrap();
    assert_eq!(refused, Err(CatalogError::DeviceTaken));
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn a_catalog_that_reuses_a_checkout_or_device_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let one = CatalogProject::new("one", vec![at(LAPTOP, "/a"), at(LAPTOP, "/b")]);
    let catalog = Catalog {
        projects: vec![one],
        unknown: BTreeMap::new(),
    };
    fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert!(load(&path).is_err());

    let catalog = Catalog {
        projects: vec![
            CatalogProject::new("one", vec![at(LAPTOP, "/a")]),
            CatalogProject::new("two", vec![at(LAPTOP, "/a")]),
        ],
        unknown: BTreeMap::new(),
    };
    fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert!(load(&path).is_err());

    let catalog = Catalog {
        projects: vec![CatalogProject::new("one", vec![at(LAPTOP, "relative")])],
        unknown: BTreeMap::new(),
    };
    fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert!(load(&path).is_err());

    fs::write(&path, vec![b' '; MAX_FILE_BYTES + 1]).unwrap();
    assert!(load(&path).is_err());
}

#[test]
fn a_checkout_is_offered_to_a_project_that_already_spans_devices() {
    let mut catalog = Catalog::default();
    let laptop = at(LAPTOP, "/a");
    let fw16 = at(FW16, "/a");
    let third = at(3, "/srv/a");
    let project = catalog.resolve(&laptop, "a");
    catalog.add_location(&project, fw16.clone()).unwrap();
    let identities = BTreeMap::from([
        (laptop.clone(), forge("owner", "a")),
        (fw16.clone(), forge("owner", "a")),
        (third.clone(), forge("owner", "a")),
    ]);
    // Observed before the organized project, the third checkout still joins it.
    let observed = [(third.clone(), "a"), (laptop, "a"), (fw16, "a")];
    assert_eq!(
        catalog.propose_merges(&observed, &identities),
        [MergeProposal {
            location: third,
            into: project.id,
            reason: MatchReason::Forge,
        }]
    );
}
