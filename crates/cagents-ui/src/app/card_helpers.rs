//! Pure card lifecycle predicates, widget ID / accessibility label formatting,
//! caption caching sources, and restored-workspace card normalization helpers.

use std::borrow::Cow;
use std::path::Path;
use std::time::{Duration, Instant};

use cosmic::{app::Task, widget};
use url::Url;

use crate::lifecycle::LifecycleManager;
use crate::location::SanitizedLocation;
use crate::model::{
    CardId, CardKind, CardState, Exposure, Residency, TerminalSession, WorkspaceState,
};
use crate::ui_controls::{Icon, display_path};

use super::{CardLabels, Message, normalize_card_name, project_ui};

pub(super) fn deferred_terminal_session(
    state: Option<&CardState>,
    runtime_is_loading: bool,
) -> Option<TerminalSession> {
    if !runtime_is_loading {
        return None;
    }
    state
        .filter(|state| state.existence.is_open())
        .and_then(|state| match &state.kind {
            CardKind::Terminal(session) => Some(session.clone()),
            _ => None,
        })
}

#[cfg(target_os = "linux")]
pub(super) fn can_register_deferred_browser(state: &CardState, runtime_is_loading: bool) -> bool {
    runtime_is_loading && state.existence.is_open() && matches!(&state.kind, CardKind::Browser(_))
}

pub(super) fn can_accept_terminal_start(
    state: Option<&CardState>,
    lifecycle_registered: bool,
    runtime_is_loading: bool,
) -> bool {
    lifecycle_registered
        && runtime_is_loading
        && state.is_some_and(|state| {
            state.existence.is_open() && matches!(&state.kind, CardKind::Terminal(_))
        })
}

pub(super) fn offscreen_hot(lifecycle: &LifecycleManager, card: CardId) -> bool {
    matches!(
        lifecycle.state(card),
        Some((Exposure::Offscreen, Residency::Hot))
    )
}

pub(super) fn rollback_failed_hibernation(
    lifecycle: &mut LifecycleManager,
    card: CardId,
    epoch: u64,
    now: Instant,
) -> Option<Residency> {
    let (exposure, residency) = lifecycle
        .state(card)
        .map(|(exposure, residency)| (*exposure, residency.clone()))?;
    if residency != (Residency::Evicting { epoch }) {
        return None;
    }
    let residency = Residency::Hot;
    lifecycle.register(card, exposure, residency.clone(), now);
    Some(residency)
}

pub(super) fn lifecycle_sweep_timer(delay: Duration, generation: u64) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(delay).await;
        Message::LifecycleSweepElapsed(generation)
    })
}

/// Whether a wakeup at `requested` needs a timer of its own, given the wakeup
/// already pending.
///
/// A pending timer already fires no later than `requested` and re-arms itself
/// for whatever remains, so only an earlier deadline needs a new timer.
pub(super) fn sweep_needs_rearming(pending: Option<Instant>, requested: Instant) -> bool {
    pending.is_none_or(|deadline| requested < deadline)
}

pub(super) fn card_control_id(id: CardId, control: &str) -> widget::Id {
    widget::Id::new(format!("{}.{control}", card_name(id)))
}

/// What the names of a card's controls begin with.
pub(super) fn card_name(id: CardId) -> String {
    format!("card.{id}")
}

/// [`card_control_id`]'s ID for `control`, the same node in every
/// accessibility snapshot: for an option a field names as its active
/// descendant, or the list box it controls. See
/// [`crate::ui_controls::listbox::option_id`].
pub(super) fn card_option_id(id: CardId, control: &str) -> widget::Id {
    crate::ui_controls::listbox::option_id(format!("card.{id}.{control}"))
}

pub(super) fn card_accessible_name(
    type_label: &str,
    title: &str,
    caption: &str,
    focused: bool,
) -> String {
    format!(
        "{type_label} pane {title}, {caption}, {}",
        if focused { "focused" } else { "not focused" }
    )
}

/// Normalises every title restored from the state database.
///
/// A title stored by a build that predates [`normalize_card_name`] was never
/// bounded or stripped, and a restart must not reinstate one: the same title
/// reaches the card header, the five accessibility strings and the compositor
/// toplevel title as a freshly reported one does. A title left with nothing
/// legible falls back to its card kind rather than blanking the header. A
/// browser card may still hold a page's own title from an earlier build, and
/// is named by its site instead.
pub(super) fn normalize_restored_titles(state: &mut WorkspaceState) {
    for index in 0..state.cards.len() {
        let card = &state.cards[index];
        let title = match &card.kind {
            CardKind::Browser(session) => session.site().to_owned(),
            kind => normalize_card_name(&card.title)
                .unwrap_or_else(|| card_kind_labels(Some(kind)).type_label.to_owned()),
        };
        if title != card.title {
            state.cards[index].title = title;
        }
    }
}

/// Retires every restored utility pane after the first of its kind.
///
/// A window holds one Settings pane and one Accounts pane: opening one again
/// focuses the existing pane, and their views share fixed widget ids. Only a
/// damaged or hand-edited snapshot can hold two, and restoring both would
/// leave the second one unreachable by that path.
pub(super) fn retire_duplicate_utility_cards(state: &mut WorkspaceState) {
    let mut seen = Vec::<CardKind>::new();
    let mut retired = false;
    for index in 0..state.cards.len() {
        let card = &state.cards[index];
        if !card.existence.is_open() || !card.kind.is_utility() {
            continue;
        }
        if seen.contains(&card.kind) {
            state.cards[index].existence = project_ui::removed_existence("duplicate utility pane");
            retired = true;
        } else {
            seen.push(card.kind.clone());
        }
    }
    if retired {
        state.normalize_focus();
        state.normalize_channels();
    }
}

pub(super) fn card_close_name(type_label: &str, title: &str) -> String {
    format!("Close {type_label} pane {title}")
}

pub(super) fn card_kind_labels(kind: Option<&CardKind>) -> CardLabels {
    match kind {
        Some(CardKind::Terminal(_)) => CardLabels {
            type_label: "Terminal",
            icon: Icon::Terminal,
            starting: "Starting terminal…",
            unavailable: "Terminal unavailable",
        },
        Some(CardKind::Chat(_)) => CardLabels {
            type_label: "Chat",
            icon: Icon::Chat,
            starting: "Connecting to agent…",
            unavailable: "Agent connection unavailable",
        },
        Some(CardKind::Browser(_)) => CardLabels {
            type_label: "Browser",
            icon: Icon::Browser,
            starting: "Restoring browser…",
            unavailable: "Browser unavailable",
        },
        Some(CardKind::Repository(_)) => CardLabels {
            type_label: "Repository",
            icon: Icon::Folder,
            starting: "Loading repository…",
            unavailable: "Repository unavailable",
        },
        Some(CardKind::PullRequests(_)) => CardLabels {
            type_label: "Pull requests",
            icon: Icon::PullRequest,
            starting: "Loading pull requests…",
            unavailable: "Pull requests unavailable",
        },
        Some(CardKind::Settings) => CardLabels {
            type_label: "Settings",
            icon: Icon::Settings,
            starting: "Loading settings…",
            unavailable: "Settings unavailable",
        },
        Some(CardKind::Accounts) => CardLabels {
            type_label: "Accounts",
            icon: Icon::Avatar,
            starting: "Loading accounts…",
            unavailable: "Accounts unavailable",
        },
        Some(CardKind::Automations) => CardLabels {
            type_label: "Automations",
            icon: Icon::Alarm,
            starting: "Loading automations…",
            unavailable: "Automations unavailable",
        },
        Some(CardKind::Work) => CardLabels {
            type_label: "Candidates",
            icon: Icon::DraftPullRequest,
            starting: "Loading candidates…",
            unavailable: "Candidates unavailable",
        },
        None => CardLabels {
            type_label: "Pane",
            icon: Icon::Grid,
            starting: "Starting pane…",
            unavailable: "Pane unavailable",
        },
    }
}

pub(super) fn card_kind_caption(kind: &CardKind) -> Cow<'_, str> {
    CaptionSource::of_kind(kind).caption()
}

/// What a card's caption is formatted from.
///
/// The update projection rebuilds every card's chrome, so it compares this
/// with the source the cached caption was built from: an unchanged caption
/// costs no path formatting or allocation.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum CaptionSource<'a> {
    Directory(Cow<'a, Path>),
    /// A terminal brought back by an upgrade, in its launch directory.
    Relaunched(Cow<'a, Path>),
    /// The file an editor shows, relative to its worktree.
    File {
        worktree: Cow<'a, Path>,
        path: Cow<'a, Path>,
    },
    Location(Cow<'a, Url>),
    /// Neither pane belongs to a place: both apply to the whole application.
    ApplicationWide,
}

impl<'a> CaptionSource<'a> {
    pub(super) fn of_kind(kind: &'a CardKind) -> Self {
        match kind {
            CardKind::Terminal(session) => {
                Self::Directory(Cow::Borrowed(&session.launch.working_directory))
            }
            CardKind::Chat(session) => {
                Self::Directory(Cow::Borrowed(&session.launch.recipe.working_directory))
            }
            CardKind::Browser(session) => Self::Location(Cow::Borrowed(&session.current_url)),
            CardKind::PullRequests(view) => Self::Directory(Cow::Borrowed(&view.repository)),
            CardKind::Repository(view) => Self::Directory(Cow::Borrowed(&view.worktree)),
            CardKind::Settings | CardKind::Accounts | CardKind::Automations | CardKind::Work => {
                Self::ApplicationWide
            }
        }
    }

    pub(super) fn caption(&self) -> Cow<'a, str> {
        match self {
            Self::Directory(directory) => Cow::Owned(display_path(directory).into_owned()),
            Self::Relaunched(directory) => Cow::Owned(format!(
                "Relaunched after upgrade · {}",
                display_path(directory)
            )),
            Self::File { worktree, path } => {
                Cow::Owned(display_path(&worktree.join(path)).into_owned())
            }
            Self::Location(url) => Cow::Owned(SanitizedLocation::from(url.as_ref()).into_inner()),
            Self::ApplicationWide => Cow::Borrowed("Application-wide"),
        }
    }

    pub(super) fn into_owned(self) -> CaptionSource<'static> {
        match self {
            Self::Directory(directory) => {
                CaptionSource::Directory(Cow::Owned(directory.into_owned()))
            }
            Self::Relaunched(directory) => {
                CaptionSource::Relaunched(Cow::Owned(directory.into_owned()))
            }
            Self::File { worktree, path } => CaptionSource::File {
                worktree: Cow::Owned(worktree.into_owned()),
                path: Cow::Owned(path.into_owned()),
            },
            Self::Location(url) => CaptionSource::Location(Cow::Owned(url.into_owned())),
            Self::ApplicationWide => CaptionSource::ApplicationWide,
        }
    }
}
