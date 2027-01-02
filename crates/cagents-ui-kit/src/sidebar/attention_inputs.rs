//! What the attention fold reads of the durable workspace.
//!
//! Copy-on-write gives the workspace a new address after any edit at all: a
//! focus change, a title, a saved draft, a channel reorder. Keying the fold on
//! that address refolded attention across every card for edits that cannot
//! change it. The fold reads only the open cards, in order, with their
//! conversations and recorded scopes, and channel membership; it keeps a copy
//! of those, and an edit that leaves them as they were keeps the fold.
//!
//! The fold reads the workspace only through [`Inputs`], so the comparison
//! cannot leave out anything it depends on.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::agent::Provider;
use crate::model::{CardId, CardKind, ChannelId, ProjectId, WorkspaceState};

/// The logical resource behind a card. Shared native and console recipes can
/// open one session in more than one card, and those count once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Conversation {
    Session(uuid::Uuid),
    Card(uuid::Uuid),
}

/// Whether a card is a pane the list may give a row of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pane {
    Chat(Provider),
    Terminal(Option<Provider>),
    /// A terminal that signs in to an account or installs a provider's CLI.
    Errand(Option<Provider>),
    Other,
}

impl Pane {
    pub(super) fn is_pane(self) -> bool {
        self != Self::Other
    }

    pub(super) fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal(_) | Self::Errand(_))
    }

    pub(super) fn is_errand(self) -> bool {
        matches!(self, Self::Errand(_))
    }

    pub(super) fn provider(self) -> Option<Provider> {
        match self {
            Self::Chat(provider) => Some(provider),
            Self::Terminal(provider) | Self::Errand(provider) => provider,
            Self::Other => None,
        }
    }
}

/// One open card as the fold reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub(super) id: CardId,
    pub(super) conversation: Conversation,
    pub(super) pane: Pane,
    /// The workspace's explicit filing for the card, if any.
    pub(super) scope: Option<PathBuf>,
    /// Where a pane without such a filing was started.
    pub(super) started_in: Option<PathBuf>,
}

/// [`Card`] borrowed from the workspace, so an unchanged workspace is
/// recognised without copying anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CardRef<'a> {
    id: CardId,
    conversation: Conversation,
    pane: Pane,
    scope: Option<&'a Path>,
    started_in: Option<&'a Path>,
}

impl Card {
    fn borrowed(&self) -> CardRef<'_> {
        CardRef {
            id: self.id,
            conversation: self.conversation,
            pane: self.pane,
            scope: self.scope.as_deref(),
            started_in: self.started_in.as_deref(),
        }
    }

    /// The folder that names a pane no listed project holds.
    pub(super) fn folder(&self) -> Option<&Path> {
        self.scope.as_deref().or(self.started_in.as_deref())
    }
}

impl CardRef<'_> {
    fn owned(self) -> Card {
        Card {
            id: self.id,
            conversation: self.conversation,
            pane: self.pane,
            scope: self.scope.map(Path::to_path_buf),
            started_in: self.started_in.map(Path::to_path_buf),
        }
    }
}

/// Where the listed bots' own panes are. Their rows speak for those, so no
/// project and no folder does.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct BotPlaces {
    pub(super) bots: BTreeSet<uuid::Uuid>,
    pub(super) channels: BTreeSet<ChannelId>,
}

impl BotPlaces {
    fn cards(&self, durable: &WorkspaceState) -> BTreeSet<CardId> {
        if self.channels.is_empty() {
            return BTreeSet::new();
        }
        durable
            .channels
            .iter()
            .filter(|channel| self.channels.contains(&channel.id))
            .flat_map(|channel| channel.cards.iter().copied())
            .collect()
    }

    /// Whether `folder` is a listed bot's own. Panes left by one that was
    /// removed are listed by their folder, as any other's are.
    fn has_folder(&self, folder: &Path) -> bool {
        crate::automations::folder_bot(folder).is_some_and(|bot| self.bots.contains(&bot))
    }
}

/// A card a channel holds: the channel's project and the channel.
pub(super) type Member = (CardId, ProjectId, ChannelId);

/// Everything the fold reads of the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Inputs {
    /// Open cards in workspace order.
    pub(super) cards: Vec<Card>,
    /// Every card each channel holds, in channel order.
    pub(super) members: Vec<Member>,
}

impl Inputs {
    pub(super) fn read(durable: &WorkspaceState, bots: &BotPlaces) -> Self {
        Self {
            cards: open_cards(durable, bots).map(CardRef::owned).collect(),
            members: members(durable, bots).collect(),
        }
    }

    /// Compare borrowed inputs on ordinary edits. Only a change in the order
    /// or membership of channels needs a scratch list.
    pub(super) fn describes(&mut self, durable: &WorkspaceState, bots: &BotPlaces) -> bool {
        if !self
            .cards
            .iter()
            .map(Card::borrowed)
            .eq(open_cards(durable, bots))
        {
            return false;
        }
        if self.members.iter().copied().eq(members(durable, bots)) {
            return true;
        }
        // Filing reads the set of owners, independent of the navigation
        // order of either the channels or the cards they hold.
        let current = members(durable, bots).collect::<Vec<_>>();
        let mut sorted = current.clone();
        sorted.sort_unstable();
        self.members.sort_unstable();
        if self.members != sorted {
            return false;
        }
        self.members = current;
        true
    }
}

fn open_cards<'a>(
    durable: &'a WorkspaceState,
    bots: &'a BotPlaces,
) -> impl Iterator<Item = CardRef<'a>> {
    let theirs = bots.cards(durable);
    durable
        .cards
        .iter()
        .filter(move |card| card.existence.is_open() && !theirs.contains(&card.id))
        .map(|card| {
            let (conversation, pane, started_in) = match &card.kind {
                CardKind::Chat(session) => (
                    Conversation::Session(session.id.as_uuid()),
                    Pane::Chat(session.launch.provider),
                    Some(session.launch.recipe.working_directory.as_path()),
                ),
                CardKind::Terminal(session) => {
                    let provider = Provider::recognize_launch(&session.launch);
                    (
                        Conversation::Session(session.id.as_uuid()),
                        if crate::account::login::is_sign_in(&session.launch)
                            || crate::github_sign_in::signs_in(&session.launch)
                            || crate::account::install::installs(&session.launch).is_some()
                        {
                            Pane::Errand(provider)
                        } else {
                            Pane::Terminal(provider)
                        },
                        Some(session.launch.working_directory.as_path()),
                    )
                }
                _ => (Conversation::Card(card.id.as_uuid()), Pane::Other, None),
            };
            let scope = durable.card_scopes.get(&card.id).map(PathBuf::as_path);
            CardRef {
                id: card.id,
                conversation,
                pane,
                scope,
                started_in: started_in.filter(|_| scope.is_none()),
            }
        })
        .filter(|card| {
            !card
                .scope
                .or(card.started_in)
                .is_some_and(|folder| bots.has_folder(folder))
        })
}

fn members<'a>(
    durable: &'a WorkspaceState,
    bots: &'a BotPlaces,
) -> impl Iterator<Item = Member> + 'a {
    let listed = |channel: &&crate::model::ProjectChannel| !bots.channels.contains(&channel.id);
    durable.channels.iter().filter(listed).flat_map(|channel| {
        channel
            .cards
            .iter()
            .map(|card| (*card, channel.project_id, channel.id))
    })
}
