use std::{fs, path::PathBuf};

use super::*;
use crate::project_catalog::{
    CatalogError, FILE_NAME, load,
    origin::{FetchUrl, RepositoryPath, SshHost},
    update,
};

const LAPTOP: u128 = 1;
const FW16: u128 = 2;
const THIRD: u128 = 3;
const FOURTH: u128 = 4;
const APP: &str = "https://github.com/acme/app";

fn at(device: u128, path: &str) -> Location {
    Location {
        device: uuid::Uuid::from_u128(device).to_string().parse().unwrap(),
        path: PathBuf::from(path),
    }
}

fn roots(ids: &[&str]) -> History {
    History::Complete(ids.iter().map(|id| id.repeat(40)).collect())
}

fn clone_of(url: &str, location: Location) -> Checkout {
    Checkout {
        location,
        closed: false,
        origin: FetchUrl::parse(url).and_then(|url| url.identity(None)),
        history: roots(&["a"]),
    }
}

/// A clone of the same repository, which [`APP`] names.
fn app(location: Location) -> Checkout {
    clone_of(APP, location)
}

fn unproven(location: Location, reason: Unproven) -> Checkout {
    Checkout {
        origin: Err(reason),
        ..app(location)
    }
}

fn with_history(checkout: Checkout, history: History) -> Checkout {
    Checkout {
        history,
        ..checkout
    }
}

fn group<const N: usize>(locations: [&Location; N]) -> BTreeSet<Location> {
    locations.into_iter().cloned().collect()
}

#[test]
fn one_clone_on_each_computer_is_one_project() {
    let (laptop, fw16) = (at(LAPTOP, "/home/a/app"), at(FW16, "/srv/app"));
    let catalog = Catalog::default();
    let over_ssh = Checkout {
        origin: FetchUrl::parse("work:Acme/App.git").and_then(|url| {
            url.identity(Some(&SshHost {
                hostname: "github.com".into(),
                port: 22,
                user: "git".into(),
            }))
        }),
        ..app(fw16.clone())
    };
    let here = app(laptop.clone());
    let expected = [group([&laptop, &fw16])];
    assert_eq!(catalog.groups(&[here.clone(), over_ssh.clone()]), expected);
    // Whichever computer answered first.
    assert_eq!(catalog.groups(&[over_ssh, here.clone()]), expected);
    // With the other away and never heard from, there is nothing to join.
    assert!(catalog.groups(&[here]).is_empty());
    assert!(catalog.groups(&[]).is_empty());
}

#[test]
fn the_same_path_and_history_never_match_by_themselves() {
    let (laptop, fw16) = (at(LAPTOP, "/home/a/app"), at(FW16, "/home/a/app"));
    for reason in [
        Unproven::Folder,
        Unproven::Submodule,
        Unproven::NoOrigin,
        Unproven::Host,
        Unproven::Unresolved {
            path: RepositoryPath::parse("acme/app").unwrap(),
        },
    ] {
        let both = [
            unproven(laptop.clone(), reason.clone()),
            unproven(fw16.clone(), reason.clone()),
        ];
        assert!(Catalog::default().groups(&both).is_empty(), "{reason:?}");
        // A submodule doesn't match a clone of its repository either.
        let one = [app(laptop.clone()), unproven(fw16.clone(), reason.clone())];
        assert!(Catalog::default().groups(&one).is_empty(), "{reason:?}");
    }
}

#[test]
fn forks_mirrors_and_renamed_repositories_stay_apart() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    for other in [
        "https://github.com/person/app",
        "https://gitlab.com/acme/app",
        "https://github.com/acme/application",
    ] {
        // They share the whole history, which proves nothing.
        let observed = [app(laptop.clone()), clone_of(other, fw16.clone())];
        assert!(Catalog::default().groups(&observed).is_empty(), "{other}");
    }
}

#[test]
fn two_clones_on_one_computer_leave_it_out() {
    let (laptop, fw16, second) = (at(LAPTOP, "/app"), at(FW16, "/app"), at(FW16, "/app-2"));
    let third = at(THIRD, "/app");
    let catalog = Catalog::default();
    let mut observed = vec![app(laptop.clone()), app(fw16.clone()), app(second.clone())];
    assert!(catalog.groups(&observed).is_empty());
    // It takes nothing from the computers that have one each.
    observed.push(app(third.clone()));
    assert_eq!(catalog.groups(&observed), [group([&laptop, &third])]);
    // The person says which one they mean.
    let mut catalog = catalog;
    catalog
        .add_location(&laptop, "app", second.clone())
        .unwrap();
    assert_eq!(
        catalog.groups(&observed),
        [group([&laptop, &second, &third])]
    );
}

#[test]
fn a_project_that_could_not_be_read_may_be_a_second_clone() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let observed = [
        app(laptop),
        app(fw16),
        unproven(at(FW16, "/other"), Unproven::Unread),
    ];
    assert!(Catalog::default().groups(&observed).is_empty());
}

#[test]
fn an_address_ssh_did_not_resolve_may_be_a_second_clone() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let groups = |url: &str| {
        Catalog::default().groups(&[
            app(laptop.clone()),
            app(fw16.clone()),
            clone_of(url, at(FW16, "/app-2")),
        ])
    };
    assert!(groups("git@work:Acme/App.git").is_empty());
    // Wherever it leads, this one is another repository, as its history says.
    // A company's server behind a proxy doesn't keep the rest of the computer
    // apart.
    let tool = clone_of("git@git.example.com:team/tool.git", at(FW16, "/tool"));
    assert_eq!(
        Catalog::default().groups(&[
            app(laptop.clone()),
            app(fw16.clone()),
            with_history(tool, roots(&["b"])),
        ]),
        [group([&laptop, &fw16])]
    );
}

/// A second clone can have an address that nobody can place, such as one with
/// `http://` or another port, or none. Its history gives it away.
#[test]
fn a_project_no_address_names_is_a_second_clone_unless_its_history_says_otherwise() {
    let (laptop, fw16, third) = (at(LAPTOP, "/app"), at(FW16, "/app"), at(THIRD, "/app"));
    let catalog = Catalog::default();
    for origin in [
        FetchUrl::parse("http://github.com/acme/app").unwrap_err(),
        FetchUrl::parse("https://github.com:8443/acme/app")
            .unwrap()
            .identity(None)
            .unwrap_err(),
        Unproven::NoOrigin,
        Unproven::SshUser,
        Unproven::Unresolved {
            path: RepositoryPath::parse("old/name").unwrap(),
        },
    ] {
        let with = |history| {
            let second = unproven(at(FW16, "/second"), origin.clone());
            [
                app(laptop.clone()),
                app(fw16.clone()),
                app(third.clone()),
                with_history(second, history),
            ]
        };
        // It leaves out only the computer it is on.
        let others = [group([&laptop, &third])];
        for doubtful in [roots(&["a", "b"]), History::Unread, History::Shallow] {
            assert_eq!(catalog.groups(&with(doubtful)), others, "{origin:?}");
        }
        let all = [group([&laptop, &fw16, &third])];
        for other in [roots(&["b"]), roots(&[])] {
            assert_eq!(catalog.groups(&with(other)), all, "{origin:?}");
        }
    }
}

/// A forge leads from a repository's old name to its new one, so a clone with
/// the old one is a second clone.
#[test]
fn a_clone_with_the_name_from_before_a_rename_is_a_second_one() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let groups = |url: &str, history: History| {
        let other = with_history(clone_of(url, at(FW16, "/other")), history);
        Catalog::default()
            .groups(&[app(laptop.clone()), app(fw16.clone()), other])
            .len()
    };
    let old = "https://github.com/acme/application";
    assert_eq!(groups(old, roots(&["a"])), 0);
    assert_eq!(groups(old, History::Unread), 0);
    // Another repository of the same owner's.
    assert_eq!(groups(old, roots(&["b"])), 1);
    assert_eq!(groups(old, History::Shallow), 1);
    // A fork beside the original is no clone of it.
    assert_eq!(groups("https://github.com/person/app", roots(&["a"])), 1);
}

#[test]
fn a_repository_made_again_under_the_same_name_is_another() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let groups = |one: History, other: History| {
        Catalog::default()
            .groups(&[
                with_history(app(laptop.clone()), one),
                with_history(app(fw16.clone()), other),
            ])
            .len()
    };
    assert_eq!(groups(roots(&["a"]), roots(&["b"])), 0);
    // Histories that were joined share one of their first commits.
    assert_eq!(groups(roots(&["a", "c"]), roots(&["b", "c"])), 1);
    // Nothing says what a repository without commits will hold.
    assert_eq!(groups(roots(&["a"]), roots(&[])), 0);
    assert_eq!(groups(roots(&[]), roots(&[])), 0);
}

#[test]
fn a_shallow_clone_is_linked_by_hand() {
    // It may be of a new repository that took the name of a renamed one,
    // which the other is an old clone of.
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let shallow = with_history(app(fw16.clone()), History::Shallow);
    for other in [
        app(laptop.clone()),
        with_history(app(laptop.clone()), History::Shallow),
    ] {
        let observed = [other, shallow.clone()];
        assert!(Catalog::default().groups(&observed).is_empty());
        let mut catalog = Catalog::default();
        catalog.add_location(&laptop, "app", fw16.clone()).unwrap();
        assert_eq!(catalog.groups(&observed), [group([&laptop, &fw16])]);
    }
}

#[test]
fn nothing_matches_until_both_histories_are_read() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let unread = with_history(app(fw16), History::Unread);
    assert!(Catalog::default().groups(&[app(laptop), unread]).is_empty());
}

#[test]
fn a_contradiction_among_several_computers_joins_none_of_them() {
    let (laptop, fw16, third) = (at(LAPTOP, "/app"), at(FW16, "/app"), at(THIRD, "/app"));
    // The third fits both of the others, which contradict each other.
    let observed = [
        with_history(app(laptop.clone()), roots(&["a"])),
        with_history(app(fw16), roots(&["b"])),
        with_history(app(third.clone()), roots(&["a", "b"])),
    ];
    assert!(Catalog::default().groups(&observed).is_empty());
    // One that only contradicts leaves the rest together.
    let observed = [
        observed[0].clone(),
        observed[1].clone(),
        with_history(app(third.clone()), roots(&["a"])),
    ];
    assert_eq!(
        Catalog::default().groups(&observed),
        [group([&laptop, &third])]
    );
}

#[test]
fn a_link_by_hand_needs_no_evidence_and_beats_any() {
    let (laptop, fw16) = (at(LAPTOP, "/notes"), at(FW16, "/srv/notes"));
    let mut catalog = Catalog::default();
    catalog
        .add_location(&laptop, "notes", fw16.clone())
        .unwrap();
    let together = [group([&laptop, &fw16])];
    for observed in [
        vec![],
        vec![unproven(laptop.clone(), Unproven::Folder)],
        vec![
            app(laptop.clone()),
            clone_of("https://github.com/person/app", fw16.clone()),
        ],
        vec![
            with_history(app(laptop.clone()), roots(&["a"])),
            with_history(app(fw16.clone()), roots(&["b"])),
        ],
        vec![
            app(laptop.clone()),
            app(fw16.clone()),
            app(at(FW16, "/second")),
        ],
    ] {
        assert_eq!(catalog.groups(&observed), together, "{observed:?}");
    }
}

#[test]
fn a_match_joins_a_linked_project_unless_it_would_be_its_second_clone() {
    let (laptop, fw16, third) = (at(LAPTOP, "/app"), at(FW16, "/fork"), at(THIRD, "/app"));
    let mut catalog = Catalog::default();
    catalog.add_location(&laptop, "app", fw16.clone()).unwrap();
    let mut observed = vec![
        app(laptop.clone()),
        clone_of("https://github.com/person/app", fw16.clone()),
        app(third.clone()),
    ];
    assert_eq!(catalog.groups(&observed), [group([&laptop, &fw16, &third])]);
    // The third computer has the fork too, so either could be meant.
    observed.push(clone_of(
        "https://github.com/person/app",
        at(THIRD, "/fork"),
    ));
    assert_eq!(catalog.groups(&observed), [group([&laptop, &fw16])]);
}

#[test]
fn a_separated_pair_stays_apart_whatever_changes() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let both = [app(laptop.clone()), app(fw16.clone())];
    assert_eq!(load(&path).unwrap().groups(&both).len(), 1);
    update(&path, |catalog| catalog.separate(&fw16, &laptop))
        .unwrap()
        .unwrap();

    // As another window, or this one after a restart, reads it.
    let catalog = load(&path).unwrap();
    assert!(catalog.groups(&both).is_empty());
    // While one of them is away, and once it is back.
    assert!(catalog.groups(&both[..1]).is_empty());
    assert!(catalog.groups(&both[1..]).is_empty());
    assert!(catalog.groups(&both).is_empty());
    // With other remotes, which match again.
    let moved = "https://codeberg.org/acme/app";
    assert!(
        catalog
            .groups(&[
                clone_of(moved, laptop.clone()),
                clone_of(moved, fw16.clone())
            ])
            .is_empty()
    );
    // It is written the way the catalog has always written it.
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["declined"][0]["location"]["path"], "/app");
    assert_eq!(saved["projects"], serde_json::json!([]));
}

#[test]
fn a_separated_checkout_joins_no_third_computer_and_breaks_up_no_other_pair() {
    let (laptop, fw16, third) = (at(LAPTOP, "/app"), at(FW16, "/app"), at(THIRD, "/app"));
    let fourth = at(FOURTH, "/app");
    let mut catalog = Catalog::default();
    let mut observed = vec![app(laptop.clone()), app(fw16.clone()), app(third.clone())];
    assert_eq!(catalog.groups(&observed), [group([&laptop, &fw16, &third])]);
    catalog.separate(&fw16, &laptop).unwrap();
    assert_eq!(catalog.groups(&observed), [group([&laptop, &third])]);
    // Nor does one that comes later bring it back.
    observed.push(app(fourth.clone()));
    assert_eq!(
        catalog.groups(&observed),
        [group([&laptop, &third, &fourth])]
    );
    // Linked to one of them, it brings neither along: it was taken away from
    // the laptop's.
    let mut linked = catalog.clone();
    linked.add_location(&fourth, "app", fw16.clone()).unwrap();
    assert_eq!(
        linked.groups(&observed),
        [group([&laptop, &third]), group([&fw16, &fourth])]
    );
}

#[test]
fn linking_and_separating_the_last_one_counts() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let both = [app(laptop.clone()), app(fw16.clone())];
    let together = [group([&laptop, &fw16])];
    // Whichever of the two each was asked of.
    for (one, other) in [(&laptop, &fw16), (&fw16, &laptop)] {
        for (anchor, added) in [(&laptop, &fw16), (&fw16, &laptop)] {
            let mut catalog = Catalog::default();
            catalog.separate(one, other).unwrap();
            assert!(catalog.groups(&both).is_empty());
            catalog.add_location(anchor, "app", added.clone()).unwrap();
            assert_eq!(catalog.groups(&both), together);
            assert!(catalog.declined.is_empty(), "nothing contradicts it");
            catalog.separate(one, other).unwrap();
            assert!(catalog.groups(&both).is_empty());
        }
    }
}

#[test]
fn a_file_that_says_both_shows_the_link() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let mut catalog = Catalog::default();
    catalog.separate(&fw16, &laptop).unwrap();
    let declined = catalog.declined.clone();
    catalog.add_location(&laptop, "app", fw16.clone()).unwrap();
    // Only an edit by hand leaves both.
    catalog.declined = declined;
    let observed = [
        app(laptop.clone()),
        app(fw16.clone()),
        app(at(THIRD, "/app")),
    ];
    // Nothing else joins what is in doubt.
    assert_eq!(catalog.groups(&observed), [group([&laptop, &fw16])]);
}

#[test]
fn separating_from_a_project_it_left_meanwhile_leaves_its_new_one_alone() {
    let (laptop, fw16, third) = (at(LAPTOP, "/app"), at(FW16, "/app"), at(THIRD, "/notes"));
    let mut catalog = Catalog::default();
    // Another window linked it elsewhere after this one drew the row.
    catalog.add_location(&third, "notes", fw16.clone()).unwrap();
    catalog.separate(&fw16, &laptop).unwrap();
    assert_eq!(
        catalog.groups(&[app(laptop.clone()), app(fw16.clone())]),
        [group([&fw16, &third])]
    );
    assert_eq!(
        catalog.add_location(&laptop, "app", fw16),
        Err(CatalogError::LocationTaken)
    );
}

/// A clone the person closed is still a second one, but no row stands for it,
/// so nothing is listed with it.
#[test]
fn a_closed_clone_leaves_the_choice_open_and_joins_nothing() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let closed = |location| Checkout {
        closed: true,
        ..app(location)
    };
    let both = [app(laptop.clone()), app(fw16.clone())];
    assert_eq!(Catalog::default().groups(&both).len(), 1);
    let second = [both[0].clone(), both[1].clone(), closed(at(FW16, "/app-2"))];
    assert!(Catalog::default().groups(&second).is_empty());
    let alone = [both[0].clone(), closed(fw16.clone())];
    assert!(Catalog::default().groups(&alone).is_empty());
    assert!(Catalog::default().needs_history(&alone).is_empty());
    // What the person linked stays linked while one of them is closed.
    let mut catalog = Catalog::default();
    catalog.add_location(&laptop, "app", fw16.clone()).unwrap();
    assert_eq!(catalog.groups(&alone), [group([&laptop, &fw16])]);
}

/// Reading a history can walk every commit, so only those that decide
/// something are asked for.
#[test]
fn only_histories_that_decide_a_match_are_needed() {
    let (laptop, fw16, third) = (at(LAPTOP, "/app"), at(FW16, "/app"), at(THIRD, "/app"));
    let other = "https://github.com/person/other";
    let observed = [
        app(laptop.clone()),
        app(fw16.clone()),
        clone_of(other, at(LAPTOP, "/other")),
        unproven(at(FW16, "/notes"), Unproven::Folder),
    ];
    let mut catalog = Catalog::default();
    let both = group([&laptop, &fw16]);
    assert_eq!(catalog.needs_history(&observed), both);
    // One that may be a second clone decides too, also once it is closed, but
    // only beside one that would be joined.
    let doubtful = Checkout {
        closed: true,
        ..unproven(at(FW16, "/copy"), Unproven::Protocol)
    };
    let mut doubted = observed.to_vec();
    doubted.push(doubtful.clone());
    doubted.push(unproven(at(THIRD, "/copy"), Unproven::Protocol));
    let needed = group([&laptop, &fw16, &doubtful.location]);
    assert_eq!(catalog.needs_history(&doubted), needed);
    // What it says changes nothing, or it would be asked for in turns.
    for history in [History::Unread, roots(&["a"]), roots(&["b"])] {
        doubted[4].history = history;
        assert_eq!(catalog.needs_history(&doubted), needed);
    }
    assert!(catalog.needs_history(&observed[..1]).is_empty());
    // Two clones on one computer leave nothing to decide.
    let mut doubled = observed.to_vec();
    doubled.push(app(at(FW16, "/app-2")));
    assert!(catalog.needs_history(&doubled).is_empty());

    // The person already said, either way.
    catalog.add_location(&laptop, "app", fw16.clone()).unwrap();
    assert!(catalog.needs_history(&observed).is_empty());
    let mut joining = observed.to_vec();
    joining.push(app(third.clone()));
    assert_eq!(
        catalog.needs_history(&joining),
        group([&laptop, &fw16, &third])
    );
    catalog.separate(&fw16, &laptop).unwrap();
    assert!(catalog.needs_history(&observed).is_empty());
}

/// Undoing the separation of a pair that only matched leaves no link behind,
/// so the two part again once they stop matching.
#[test]
fn undoing_a_separation_leaves_no_link() {
    let (laptop, fw16) = (at(LAPTOP, "/app"), at(FW16, "/app"));
    let both = [app(laptop.clone()), app(fw16.clone())];
    let mut catalog = Catalog::default();
    catalog.separate(&fw16, &laptop).unwrap();
    assert!(catalog.groups(&both).is_empty());
    catalog.forget_separation(&fw16, &laptop);
    assert_eq!(catalog, Catalog::default());
    assert_eq!(catalog.groups(&both), [group([&laptop, &fw16])]);
    let moved = [
        both[0].clone(),
        clone_of("https://github.com/person/app", fw16.clone()),
    ];
    assert!(catalog.groups(&moved).is_empty());

    // Another separation of the same checkout still stands.
    let third = at(THIRD, "/app");
    catalog.separate(&fw16, &laptop).unwrap();
    catalog.separate(&fw16, &third).unwrap();
    catalog.forget_separation(&fw16, &laptop);
    assert!(catalog.groups(&both).is_empty());
}
