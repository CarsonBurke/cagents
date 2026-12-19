use std::path::PathBuf;

use super::*;
use crate::workspace_model::{ModelChannel, ModelProject};

const REPOSITORY: &str = "/studio/repo";

fn channel(id: ChannelId, title: &str) -> ModelChannel {
    ModelChannel {
        id,
        repository: PathBuf::from(REPOSITORY),
        title: title.into(),
        title_source: Default::default(),
        ordinal: 1,
        checkout: None,
        internal: false,
        agent_title: None,
    }
}

fn view(id: ChannelId, revision: u64) -> View {
    let mut view = View::empty(Scope::Channel(id));
    view.revision = revision;
    view
}

fn registry(sequence: u64, channels: Vec<ModelChannel>, views: Vec<View>) -> WorkspaceModel {
    WorkspaceModel {
        identity: Uuid::from_u128(7),
        sequence,
        projects: vec![ModelProject {
            repository: PathBuf::from(REPOSITORY),
            name: "repo".into(),
            kind: Default::default(),
            ordinal: 1,
        }],
        channels,
        views,
        ..WorkspaceModel::default()
    }
}

fn edge_views(sequence: u64, views: Vec<View>) -> ViewChanges {
    ViewChanges {
        sequence,
        views,
        ..ViewChanges::default()
    }
}

/// Nothing is held until the registry has been read, and an edge before
/// then changes nothing.
#[test]
fn an_edge_before_the_first_read_changes_nothing() {
    let mut copy = RegistryCopy::default();
    let id = ChannelId::new();
    let effects = EditEffects {
        channels: vec![channel(id, "early")],
        ..EditEffects::default()
    };
    assert!(!copy.install_edge(3, None, edge_views(3, vec![view(id, 3)]), effects));
    assert!(copy.model().is_none());
    assert_eq!(copy.identity(), None);
}

/// Edges after a read change rows and views; one from another registry
/// changes nothing.
#[test]
fn edges_follow_the_read_of_the_same_registry() {
    let mut copy = RegistryCopy::default();
    let kept = ChannelId::new();
    assert!(copy.install_read(registry(
        10,
        vec![channel(kept, "kept")],
        vec![view(kept, 10)]
    )));
    let added = ChannelId::new();
    let effects = EditEffects {
        channels: vec![channel(added, "added")],
        ..EditEffects::default()
    };
    assert!(!copy.install_edge(
        11,
        Some(Uuid::from_u128(8)),
        edge_views(11, vec![view(added, 11)]),
        effects.clone()
    ));
    assert!(copy.install_edge(
        11,
        Some(Uuid::from_u128(7)),
        edge_views(11, vec![view(added, 11)]),
        effects
    ));
    let model = copy.model().unwrap();
    assert!(model.channel(added).is_some());
    assert!(
        model
            .views
            .iter()
            .any(|view| view.scope == Scope::Channel(added))
    );
    assert_eq!(model.sequence, 11);

    let removed = EditEffects {
        removed_channels: vec![kept],
        ..EditEffects::default()
    };
    let changes = ViewChanges {
        sequence: 12,
        removed: vec![(Scope::Channel(kept), 10)],
        ..ViewChanges::default()
    };
    assert!(copy.install_edge(12, None, changes, removed));
    let model = copy.model().unwrap();
    assert!(model.channel(kept).is_none());
    assert!(
        model
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(kept))
    );
}

/// A reconnect's read can be older than an edge already installed: the
/// newer channel, title and view stay, while what the read alone recovered
/// is installed.
#[test]
fn an_older_read_keeps_what_newer_edges_installed() {
    let mut copy = RegistryCopy::default();
    let renamed = ChannelId::new();
    copy.install_read(registry(
        10,
        vec![channel(renamed, "old")],
        vec![view(renamed, 10)],
    ));
    let created = ChannelId::new();
    copy.install_edge(
        20,
        None,
        edge_views(20, vec![view(created, 20), view(renamed, 20)]),
        EditEffects {
            channels: vec![channel(created, "new"), channel(renamed, "renamed")],
            ..EditEffects::default()
        },
    );

    // Read at 15: before the edge, after something the copy missed.
    let missed = ChannelId::new();
    let read = registry(
        15,
        vec![channel(renamed, "old"), channel(missed, "missed")],
        vec![view(renamed, 10), view(missed, 15)],
    );
    copy.install_read(read);
    let model = copy.model().unwrap();
    assert_eq!(model.channel(renamed).unwrap().title, "renamed");
    assert!(
        model.channel(created).is_some(),
        "a newer edge's channel stays"
    );
    assert!(
        model.channel(missed).is_some(),
        "what only the read holds arrives"
    );
    let revision = |id| {
        model
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(id))
            .map(|view| view.revision)
    };
    assert_eq!(revision(renamed), Some(20));
    assert_eq!(revision(created), Some(20));
    assert_eq!(model.sequence, 20);
}

/// A read older than the latest read changes nothing, and a removal an
/// edge observed after a read is not undone by an older read.
#[test]
fn an_older_read_never_regresses_a_removal() {
    let mut copy = RegistryCopy::default();
    let gone = ChannelId::new();
    copy.install_read(registry(
        10,
        vec![channel(gone, "gone")],
        vec![view(gone, 10)],
    ));
    copy.install_edge(
        20,
        None,
        ViewChanges {
            sequence: 20,
            removed: vec![(Scope::Channel(gone), 10)],
            ..ViewChanges::default()
        },
        EditEffects {
            removed_channels: vec![gone],
            ..EditEffects::default()
        },
    );
    copy.install_read(registry(
        15,
        vec![channel(gone, "gone")],
        vec![view(gone, 10)],
    ));
    let model = copy.model().unwrap();
    assert!(model.channel(gone).is_none());
    assert!(
        model
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(gone))
    );

    let latest = registry(30, Vec::new(), Vec::new());
    assert!(copy.install_read(latest.clone()));
    assert!(!copy.install_read(registry(25, vec![channel(gone, "gone")], Vec::new())));
    assert_eq!(copy.model(), Some(&latest));
}

/// Another registry's read replaces the copy outright, fences and all, and
/// a daemon without a registry leaves nothing held.
#[test]
fn another_registry_replaces_the_copy() {
    let mut copy = RegistryCopy::default();
    let old = ChannelId::new();
    copy.install_read(registry(50, vec![channel(old, "old")], vec![view(old, 50)]));
    let mut replaced = registry(2, Vec::new(), Vec::new());
    replaced.identity = Uuid::from_u128(9);
    assert!(copy.install_read(replaced.clone()));
    assert_eq!(copy.model(), Some(&replaced));
    assert_eq!(copy.identity(), Some(Uuid::from_u128(9)));

    assert!(copy.forget());
    assert!(copy.model().is_none());
    assert!(!copy.forget());
}

/// A receipt's views install like an edge's, and only for its registry.
#[test]
fn a_receipts_views_install_for_its_registry_only() {
    let mut copy = RegistryCopy::default();
    let id = ChannelId::new();
    copy.install_read(registry(10, vec![channel(id, "c")], vec![view(id, 10)]));
    assert!(!copy.install_views(Some(Uuid::from_u128(8)), edge_views(12, vec![view(id, 12)])));
    assert!(copy.install_views(Some(Uuid::from_u128(7)), edge_views(12, vec![view(id, 12)])));
    assert!(
        !copy.install_views(None, edge_views(11, vec![view(id, 11)])),
        "older"
    );
    assert_eq!(copy.model().unwrap().views[0].revision, 12);
}

/// An edge that removes a channel whose view its observer read again past
/// the edge, as for a channel revived meanwhile, keeps the channel's row
/// beside that view, as the window's own model does.
#[test]
fn a_removal_keeps_a_channel_read_past_it() {
    let mut copy = RegistryCopy::default();
    let revived = ChannelId::new();
    copy.install_read(registry(
        10,
        vec![channel(revived, "revived")],
        vec![view(revived, 10)],
    ));
    let changes = ViewChanges {
        sequence: 12,
        observed: [(Scope::Channel(revived), 14)].into_iter().collect(),
        views: vec![view(revived, 14)],
        ..ViewChanges::default()
    };
    copy.install_edge(
        12,
        None,
        changes,
        EditEffects {
            removed_channels: vec![revived],
            ..EditEffects::default()
        },
    );
    let model = copy.model().unwrap();
    assert!(model.channel(revived).is_some());
    assert!(
        model
            .views
            .iter()
            .any(|view| view.scope == Scope::Channel(revived) && view.revision == 14)
    );
}
