//! Keeping what a person writes in a command's form until it is saved or
//! discarded, however the window went.

use super::*;
use crate::commands::{UnsentAgent, UnsentCommand};

impl Draft {
    fn unsent(&self) -> UnsentCommand {
        UnsentCommand {
            base: self.base,
            name: self.name.clone(),
            description: self.description.clone(),
            accepts: self.accepts(),
            asks: self.asks,
            input_label: self.input_label.clone(),
            prompt: self.prompt.text(),
            agents: self
                .variants
                .iter()
                .map(|variant| UnsentAgent {
                    provider: variant.provider(),
                    model: variant.launch.model.clone(),
                    custom_model: variant.launch.custom,
                    effort: variant.launch.effort.clone(),
                    permission: variant.permission.clone(),
                })
                .collect(),
            automatic: self.automatic,
            pinned: self.pinned.clone(),
            background: self.background,
            request: self.request,
            attempted: self.attempted.clone(),
        }
    }

    /// Whether `unsent` was written in this form.
    fn takes_back(&self, unsent: &UnsentCommand) -> bool {
        self.base.map(|(id, _)| id) == unsent.base.map(|(id, _)| id)
    }

    /// The revision comes back too: a command changed elsewhere since is not
    /// replaced unasked.
    fn put_back(&mut self, unsent: UnsentCommand) {
        self.base = unsent.base;
        self.name = unsent.name;
        self.description = unsent.description;
        self.accepts = match unsent.accepts {
            Accepts::Nothing => 0,
            Accepts::PullRequest => 1,
            Accepts::Issue => 2,
        };
        self.asks = unsent.asks;
        self.input_label = unsent.input_label;
        self.prompt = text_editor::Content::with_text(&unsent.prompt);
        let variants: Vec<_> = unsent
            .agents
            .into_iter()
            .filter_map(|agent| {
                let provider = PROVIDERS.iter().position(|p| *p == agent.provider)?;
                // The one saved for this agent, which it changes.
                let saved = self.variants.iter().find(|of| of.provider == provider);
                Some(VariantDraft {
                    provider,
                    launch: saved
                        .map(|of| of.launch.clone())
                        .unwrap_or_default()
                        .resumed(agent.model, agent.custom_model, agent.effort),
                    permission: agent.permission,
                })
            })
            .collect();
        if !variants.is_empty() {
            self.variants = variants;
        }
        self.automatic = unsent.automatic;
        self.pinned = unsent.pinned;
        self.background = unsent.background;
        self.request = unsent.request;
        self.attempted = unsent.attempted;
    }
}

impl State {
    /// What is written and not saved: in the open form, unless it was given up
    /// with the window, and in any the person has not opened again since the
    /// window came back.
    pub fn unsent(&self) -> Vec<UnsentCommand> {
        let open = self.draft.as_ref().filter(|draft| draft.dirty());
        self.unsent
            .iter()
            .cloned()
            .chain(
                open.map(Draft::unsent)
                    .filter(|open| self.given_up.as_ref() != Some(open)),
            )
            .collect()
    }

    /// Why the window can't close yet. A form that was given up holds it again
    /// once it is written on.
    pub fn close_blocker(&self) -> Option<&'static str> {
        self.save_blocker().or_else(|| {
            self.draft_close_blocker().filter(|_| {
                self.given_up.is_none() || self.draft.as_ref().map(Draft::unsent) != self.given_up
            })
        })
    }

    /// The person closes the window without what the open form holds, which is
    /// still there if the window stays. False where it is being saved.
    pub fn give_up_draft(&mut self) -> bool {
        if !self.can_discard_draft() {
            return false;
        }
        self.given_up = self.draft.as_ref().map(Draft::unsent);
        true
    }

    /// The window stays after all, so the next close asks about it again.
    pub fn keep_draft(&mut self) {
        self.given_up = None;
    }

    pub fn restore_unsent(&mut self, unsent: Vec<UnsentCommand>) {
        self.unsent = unsent;
    }

    /// Opens a form, with what was left in it.
    pub(super) fn open_draft(&mut self, mut draft: Draft) {
        if let Some(index) = self.unsent.iter().position(|left| draft.takes_back(left)) {
            draft.put_back(self.unsent.remove(index));
        }
        self.draft = Some(draft);
    }
}
