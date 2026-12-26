//! What a session was allowed when it started.
//!
//! Part of that comes from settings files, which the session's own agent can
//! edit. They are read once, before the agent runs, and the process that
//! outlives its daemon keeps what they said: each daemon after it goes by that
//! instead of the files.

use serde::{Deserialize, Serialize};

use super::{Ceiling, KeepsSandbox, Mode, Provider, Restriction};

/// The [`Ceiling`] a terminal started with. It is kept by name, so that a
/// version that doesn't know one of the names can still read the rest, and
/// counts it as asking.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchedCeiling {
    /// Its [`Provider::executable`].
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reported: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sandbox: Option<String>,
    provider_sandbox: bool,
    unproven_origin: bool,
    /// Absent where it can't be told.
    #[serde(skip_serializing_if = "Option::is_none")]
    keeps_sandbox: Option<bool>,
}

impl From<&Ceiling> for LaunchedCeiling {
    fn from(ceiling: &Ceiling) -> Self {
        let Ceiling {
            provider,
            mode,
            reported,
            capped,
            sandbox,
            provider_sandbox,
            unproven_origin,
            keeps_sandbox,
        } = ceiling;
        Self {
            provider: provider.map(|provider| provider.executable().to_owned()),
            mode: mode.map(Mode::name),
            capped: capped.map(Mode::name),
            reported: reported.clone(),
            sandbox: sandbox.as_deref().map(str::to_owned),
            provider_sandbox: *provider_sandbox,
            unproven_origin: *unproven_origin,
            keeps_sandbox: match keeps_sandbox {
                KeepsSandbox::No => Some(false),
                KeepsSandbox::Unknown => None,
                KeepsSandbox::Yes => Some(true),
            },
        }
    }
}

impl From<LaunchedCeiling> for Ceiling {
    fn from(held: LaunchedCeiling) -> Self {
        let provider = held.provider.as_deref().and_then(Provider::from_program);
        let named = |name: Option<&str>| Mode::named(provider?, name?);
        let mode = named(held.mode.as_deref());
        let capped = named(held.capped.as_deref());
        let known = provider.is_some() == held.provider.is_some()
            && mode.is_some() == held.mode.is_some()
            && capped.is_some() == held.capped.is_some();
        let ceiling = Self {
            provider,
            mode,
            capped,
            reported: held.reported.or_else(|| {
                held.mode
                    .filter(|_| mode.is_none())
                    .map(|mode| format!("{mode} mode, which cagents can't rank"))
            }),
            sandbox: held.sandbox.map(Into::into),
            provider_sandbox: held.provider_sandbox,
            unproven_origin: held.unproven_origin,
            keeps_sandbox: match held.keeps_sandbox {
                Some(false) => KeepsSandbox::No,
                None => KeepsSandbox::Unknown,
                Some(true) => KeepsSandbox::Yes,
            },
        };
        if known {
            ceiling
        } else {
            ceiling.restricted(Restriction::UnreadableSettings)
        }
    }
}

#[cfg(feature = "host")]
impl Ceiling {
    /// The ceiling a terminal starts with, read before its program runs, so
    /// that no settings edited later can raise it (#7875). `None` for a program
    /// cagents doesn't recognise.
    pub fn terminal_launch_snapshot(recipe: &crate::model::LaunchRecipe) -> Option<Self> {
        Provider::launched(recipe)?;
        Some(Self::launched_reading(
            recipe,
            super::Settings::Starting,
            super::ClaudeSettings::Configured,
        ))
    }

    /// The ceiling of a terminal that another daemon started, as its holder
    /// `held` it. One that an earlier version started has no record, and what
    /// its settings say now can be its agent's doing: a mode that only they
    /// name counts as asking.
    pub fn terminal_taken_up(
        recipe: &crate::model::LaunchRecipe,
        held: Option<LaunchedCeiling>,
    ) -> Option<Self> {
        if let Some(held) = held {
            return Some(held.into());
        }
        Provider::launched(recipe)?;
        Some(Self::launched_reading(
            recipe,
            super::Settings::Unread,
            super::ClaudeSettings::CappedAtAsk,
        ))
    }

    /// How Claude Code's sandbox restricts a native conversation whose process
    /// `launch` starts (#7865, #8594), read right before that so that no
    /// settings edited later lift it.
    pub fn conversation_launch_sandbox(
        provider: Provider,
        launch: &crate::model::LaunchRecipe,
    ) -> Option<Restriction> {
        super::claude_sandbox(provider, launch, &launch.arguments, false)
    }

    /// [`Self::conversation_launch_sandbox`] of a process that runs already,
    /// where nobody noted it. The settings in the conversation's own directory
    /// can be its agent's doing by now, so they count only where they confine
    /// it.
    pub fn conversation_running_sandbox(
        provider: Provider,
        launch: &crate::model::LaunchRecipe,
    ) -> Option<Restriction> {
        super::claude_sandbox(provider, launch, &launch.arguments, true)
    }
}

#[cfg(test)]
mod tests;
