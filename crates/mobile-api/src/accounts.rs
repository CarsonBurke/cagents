//! The computer's provider accounts and what each has left, as
//! [`Feature::Usage`](crate::Feature::Usage) serves them, and the
//! conversations a usage limit stopped, as
//! [`Feature::LimitWaits`](crate::Feature::LimitWaits) does.

use serde::{Deserialize, Serialize};

/// The computer's accounts, from the readings it already has: asking for them
/// never asks a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accounts {
    /// Unix milliseconds on the computer's clock when it answered, which the
    /// other moments here are on too.
    pub read_at: u64,
    /// Which version of the account list this is, for
    /// [`Call::SetDefaultAccount`](crate::Call::SetDefaultAccount) to say what
    /// the person chose from. Under
    /// [`Feature::AccountDefault`](crate::Feature::AccountDefault).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// The providers with an account, in the desktop's order.
    pub providers: Vec<AccountProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountProvider {
    /// As [`Session::provider`](crate::Session::provider) names it.
    pub id: String,
    pub label: String,
    /// Nobody chose a default account, so new work goes to whichever account
    /// has the most room.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic: bool,
    /// The provider doesn't say what its accounts have left.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreported: bool,
    /// New shell terminals run as the provider's default account too, not
    /// only new agents.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shells: bool,
    /// In the desktop's order.
    pub accounts: Vec<AccountUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUsage {
    /// Names it to [`Call::SetDefaultAccount`](crate::Call::SetDefaultAccount),
    /// as [`StartAccount::id`](crate::StartAccount::id) does. Absent when it
    /// can't be the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Stands for who it is signed in as, without saying so, for
    /// [`Call::SetDefaultAccount`](crate::Call::SetDefaultAccount): `id` stays
    /// as it is when someone else signs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// What the desktop calls it: the person's name for it, else the address
    /// it is signed in as.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The person chose it for new work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    pub state: AccountState,
    /// Why it couldn't be read, or has nothing to spend, in words for the
    /// person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix milliseconds at which a `limited` account can take work again,
    /// where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_at: Option<u64>,
    /// Unix milliseconds of its last reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<u64>,
    /// The reading is too old to be taken as how things are now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// Every limit it works against, as the provider orders them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<UsageWindow>,
    /// Paid use beyond the plan's limits, in words, as `$4.20 of $50 used`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Ok,
    /// Out of usage.
    Limited,
    /// Its login has to be renewed on the computer.
    SignedOut,
    /// The computer couldn't read it.
    Unavailable,
    /// The computer hasn't read it yet.
    Unread,
    /// A state from a newer server.
    #[serde(other)]
    Unknown,
}

/// One of an account's limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// The limit's name, such as `Weekly`.
    pub label: String,
    /// What is left of it, from 0 to 100, rounded down.
    pub left_percent: u8,
    /// Unix milliseconds at which it resets, where the provider said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// It has reset since `left_percent` was read, so that no longer holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refilled: bool,
}

/// The usage limit that stopped a session's agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLimit {
    /// Unix milliseconds at which it resets, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// When the provider said it resets, in its own words, where the computer
    /// can't tell the moment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<String>,
    /// Whether the conversation goes on by itself once there is usage again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub goes_on: bool,
}

/// How a conversation that ran out of usage goes on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWait {
    pub state: LimitWaitState,
    /// Unix milliseconds at which it can go on, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// That has passed, by the computer's clock.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub back: bool,
    /// It waits for its own account alone; otherwise for whichever of the
    /// provider's accounts has usage first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    /// The person's name for the account it waits for, if they gave it one.
    /// Only for a phone allowed to start work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Every account of its provider was read as out of usage. Without it,
    /// none is known to have any left, which isn't the same while one hasn't
    /// been read. Only for a phone allowed to start work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitWaitState {
    /// It goes on by itself.
    Waiting,
    /// The person said it doesn't.
    Ended,
    /// Usage has been back for so long that the person starts it.
    Overdue,
    /// It may have been asked to go on already, so the person looks first.
    Unsure,
    /// A state from a newer server.
    #[serde(other)]
    Unknown,
}

/// What the person decides about a [`LimitWait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitWaitChange {
    /// It stays stopped until the person says otherwise.
    Stop,
    /// It goes on by itself again.
    Again,
    /// It goes on now, on an account the computer finds with usage left, or on
    /// its own where none has any.
    Start,
    /// A change from a newer client; the server refuses it rather than guess.
    #[serde(other)]
    Unknown,
}
