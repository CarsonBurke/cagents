use super::FIELDS_HELP;
use crate::{account::reference::AccountRef, agent::Provider};

/// Fields `cagents models --fields` selects from.
pub const MODEL_FIELDS: &[&str] = &[
    "provider",
    "id",
    "qualified",
    "label",
    "default",
    "reasoning",
    "accounts",
    "available_accounts",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct ModelsArgs {
    /// Filter by model ID, name, or provider (such as neon, astra, or claude).
    /// Also accepts `list` or `ls` as in `cagents model list`.
    #[arg(value_name = "QUERY")]
    pub query: Vec<String>,
    /// Only show models for this provider (claude, codex, agy, muse, opencode, vibe or omp).
    #[arg(long, value_parser = super::agents::parse_provider)]
    pub provider: Option<Provider>,
    /// Only show models offered by this account; see `cagents account list`.
    #[arg(long)]
    pub account: Option<AccountRef>,
    /// Show every model from every provider without summarizing large catalogs.
    #[arg(long)]
    pub all: bool,
    /// Ask installed provider CLIs for their current model lists without
    /// spending usage requests; a list read in the last 5 minutes is kept.
    #[arg(long)]
    pub refresh: bool,
    #[arg(
        long,
        value_name = "FIELDS",
        value_delimiter = ',',
        help = FIELDS_HELP,
        value_parser = clap::builder::PossibleValuesParser::new(MODEL_FIELDS)
    )]
    pub fields: Vec<String>,
}

impl ModelsArgs {
    pub fn selects_fields(&self) -> bool {
        !self.fields.is_empty()
    }

    /// Returns the effective filter query, stripping an optional leading
    /// `list` or `ls` verb so `cagents model list [QUERY]` works naturally.
    pub fn effective_query(&self) -> Option<String> {
        let mut parts = self.query.as_slice();
        if parts.first().is_some_and(|word| {
            word.eq_ignore_ascii_case("list") || word.eq_ignore_ascii_case("ls")
        }) {
            parts = &parts[1..];
        }
        let joined = parts.join(" ");
        let trimmed = joined.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
}
