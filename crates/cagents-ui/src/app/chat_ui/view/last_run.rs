//! What a chat's agent last ran with, for the footer of a chat whose agent
//! has yet to say: one that shows its saved history, as after an update, or
//! that is only coming back. The reader decides there whether to send, switch
//! the model, tighten the permissions or compact.
//!
//! It is shown as plain text that says when it is from. Nothing else reads it:
//! it offers no control, and no message goes by it.

use super::*;
use serde::{Deserialize, Serialize};

/// The choices and the context that one window last saw a chat run with. Its
/// fields are optional because a window of another version can read it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct LastRun {
    /// The agent's own name for the conversation.
    thread: String,
    /// The model and the permissions, as the footer named them.
    model: Option<String>,
    permissions: Option<String>,
    context_tokens: u64,
    context_limit: u64,
    compact_limit: Option<u64>,
    input_tokens: u64,
    output_tokens: u64,
}

/// Whether `snapshot`'s agent has said what it runs with. A history reader
/// never does, and an agent that starts doesn't yet.
fn tells(snapshot: &Snapshot) -> bool {
    let capabilities = &snapshot.capabilities;
    capabilities.model_selection && !snapshot.models.is_empty()
        || !capabilities.permission_modes.is_empty()
}

impl LastRun {
    /// `None` for a chat without a name yet, or whose agent hasn't said.
    fn of(provider: Provider, snapshot: &Snapshot) -> Option<Self> {
        if !tells(snapshot) {
            return None;
        }
        let thread = snapshot.session_id.clone()?;
        let capabilities = &snapshot.capabilities;
        let model = (capabilities.model_selection && !snapshot.models.is_empty()).then(|| {
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                false,
                provider,
                FooterFit::Wide,
                None,
                None,
            )
            .into_owned()
        });
        let permissions = match snapshot.permission_mode_ahead() {
            _ if capabilities.permission_modes.is_empty() => None,
            Some(mode) => Some(chat::permission_mode::label(provider, mode).to_owned()),
            // Codex names the ones it has only once it is up.
            None if provider == Provider::Codex && !snapshot.ready => None,
            None => Some(chat::permission_mode::own(provider)),
        };
        let usage = &snapshot.usage;
        Some(Self {
            thread,
            model,
            permissions,
            context_tokens: usage.context_tokens,
            context_limit: usage.context_limit,
            compact_limit: usage.compact_limit,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        })
    }

    pub(super) fn usage(&self) -> crate::chat::Usage {
        crate::chat::Usage {
            context_tokens: self.context_tokens,
            context_limit: self.context_limit,
            compact_limit: self.compact_limit,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            ..Default::default()
        }
    }
}

/// A name the footer keeps from the last run, no control and quieter than one.
fn name(kind: &str, value: &str, fit: FooterFit) -> Element<'static, Message> {
    let tip = format!("{kind} when this chat last ran here: {value}");
    let label = crate::ui_controls::FadeText::caption(value.to_owned())
        .limit(fit.label_limit())
        .class(cosmic::theme::Text::Custom(design::muted_text));
    let label = if fit == FooterFit::Wide {
        label
    } else {
        label.least(FOOTER_NAME_LEAST)
    };
    crate::interaction::tooltip_above(
        footer_cell(crate::ui_controls::spoken(label, tip.clone())),
        tip,
    )
}

impl Runtime {
    /// Keeps what the agent ran with where `next`, which takes the place of
    /// what the chat shows, says nothing of it.
    pub(in crate::app::chat_ui) fn keep_last_run(&mut self, next: &Snapshot) {
        let heard = self.handle().is_some() && !self.reads_saved_view();
        if !self.is_draft()
            && !(heard && tells(next))
            && let Some(run) = self.heard_run()
        {
            self.last_run = Some(run);
        }
        self.agent_heard = heard;
    }

    /// What the page has the agent itself say that it runs with.
    fn heard_run(&self) -> Option<LastRun> {
        if !self.agent_heard {
            return None;
        }
        LastRun::of(self.session.launch.provider, &self.snapshot)
    }

    /// What the agent last ran with, while it has yet to say what it runs with.
    pub(super) fn last_run(&self) -> Option<&LastRun> {
        let snapshot = &self.snapshot;
        let thread = (snapshot.session_id.as_ref()).or(self.session.launch.session_id.as_ref());
        let speaks = self.agent_heard && (snapshot.ready || tells(snapshot));
        self.last_run
            .as_ref()
            .filter(|run| !self.is_draft() && !speaks && Some(&run.thread) == thread)
    }

    /// The model it last ran on, unless the reader has chosen one since: the
    /// agent starts on that.
    pub(super) fn last_model(&self, fit: FooterFit) -> Option<Element<'static, Message>> {
        if self.chosen_model().id.is_some() {
            return None;
        }
        let model = self.last_run()?.model.as_deref()?;
        Some(name("Model", model, fit))
    }

    /// The same for its permissions.
    pub(super) fn last_permissions(&self, fit: FooterFit) -> Option<Element<'static, Message>> {
        if self.held_permission_mode().is_some() || self.commands.chosen_permission_mode().is_some()
        {
            return None;
        }
        let permissions = self.last_run()?.permissions.as_deref()?;
        Some(name("Permissions", permissions, fit))
    }

    /// Which publication the chat shows: [`Self::known_run`] can change only
    /// with it.
    pub(in crate::app) fn shown_publication(&self) -> (Target, u64) {
        (self.target, self.snapshot.generation)
    }

    /// What the window's next process should know of the chat, if its agent
    /// doesn't say by then.
    pub(in crate::app) fn known_run(&self) -> Option<LastRun> {
        if self.is_draft() {
            return None;
        }
        self.heard_run().or_else(|| self.last_run().cloned())
    }

    /// Takes over what the window's last process knew, unless this one has
    /// seen the agent run since.
    pub(in crate::app) fn take_up_last_run(&mut self, run: LastRun) {
        if self.last_run.is_none() {
            self.last_run = Some(run);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::{
        KNOWN_THREAD, chat_runtime, chat_runtime_mut, history_app_for, publish, visible_text,
    };
    use super::*;

    /// A chat on screen whose agent runs as its footer says.
    fn ran(provider: Provider) -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card, target, handle) = history_app_for(provider);
        // Wide enough for the footer to say the figure beside its ring.
        drop(app.workspace.resize_viewport(1600.0));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.capabilities.model_selection = true;
            snapshot.capabilities.permission_modes = vec!["default".into(), "plan".into()];
            snapshot.permission_mode = Some("plan".into());
            snapshot.models = vec![chat::Model {
                id: "fast".into(),
                label: "Fast One".into(),
                reasoning: Vec::new(),
            }];
            snapshot.selected_model = Some("fast".into());
            snapshot.usage.context_limit = 200_000;
            snapshot.usage.context_tokens = 84_000;
        });
        (app, card, target, handle)
    }

    /// The same conversation as its history reader has it.
    fn saved(snapshot: &mut Snapshot) {
        *snapshot = Snapshot {
            generation: snapshot.generation,
            session_id: Some(KNOWN_THREAD.into()),
            items: std::mem::take(&mut snapshot.items),
            exited: true,
            read_only_reason: Some(chat::ReadOnlyReason::NOT_STARTED.into()),
            ..Default::default()
        };
    }

    const SHOWN: [&str; 3] = ["Fast One", "Plan", "42% used"];

    fn shown(app: &Cagents, card: CardId) -> Vec<&'static str> {
        let text = visible_text(app, card);
        SHOWN
            .into_iter()
            .filter(|words| text.iter().any(|text| text == words))
            .collect()
    }

    /// An update leaves a chat's saved history in its place. The footer goes
    /// on saying what the chat ran with, as text that says when that was, and
    /// offers nothing that would act on it.
    #[test]
    fn saved_history_keeps_what_the_chat_ran_with() {
        for provider in [Provider::Claude, Provider::Codex] {
            let (mut app, card, target, handle) = ran(provider);
            assert_eq!(shown(&app, card), SHOWN, "{provider:?}");
            assert_eq!(chat_runtime(&app, card).last_run(), None, "it runs");

            publish(&mut app, target, &handle, saved);
            assert_eq!(shown(&app, card), SHOWN, "{provider:?}");
            let runtime = chat_runtime(&app, card);
            assert!(runtime.snapshot.capabilities.permission_modes.is_empty());
            assert_eq!(runtime.chosen_permission_mode(), None);
            assert_eq!(runtime.chosen_model().id, None);
        }
    }

    /// What the agent says itself takes its place at once, also where it has
    /// no model or permissions to choose from.
    #[test]
    fn a_running_agent_speaks_for_itself() {
        let (mut app, card, target, handle) = ran(Provider::Claude);
        publish(&mut app, target, &handle, saved);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.exited = false;
            snapshot.read_only_reason = None;
            snapshot.ready = true;
        });
        assert_eq!(chat_runtime(&app, card).last_run(), None);
        assert_eq!(shown(&app, card), [""; 0]);
    }

    /// Another conversation in the same pane never ran with it.
    #[test]
    fn another_conversation_shows_none_of_it() {
        let (mut app, card, target, handle) = ran(Provider::Claude);
        publish(&mut app, target, &handle, |snapshot| {
            saved(snapshot);
            snapshot.session_id = Some("22222222-2222-4222-8222-222222222222".into());
        });
        assert_eq!(chat_runtime(&app, card).last_run(), None);
        assert_eq!(shown(&app, card), [""; 0]);
    }

    /// A page that no agent is behind can offer what every chat of its provider
    /// can choose. That isn't what this one ran with: not while it is shown,
    /// for the window's next process, or once the agent starts.
    #[test]
    fn what_a_page_offers_by_itself_is_not_what_the_chat_ran_with() {
        let (mut app, card, _, handle) = ran(Provider::Claude);
        let run = chat_runtime(&app, card).known_run().unwrap();
        let runtime = chat_runtime_mut(&mut app, card);
        let page = Snapshot {
            session_id: Some(KNOWN_THREAD.into()),
            ..Default::default()
        };
        runtime.connection = Connection::Connecting;
        runtime.disconnected = true;
        runtime.install_snapshot(Arc::new(page.clone()), None);
        let offered = Arc::make_mut(&mut runtime.snapshot);
        offered.capabilities.model_selection = true;
        offered.capabilities.permission_modes = vec!["default".into()];
        offered.models = vec![chat::Model {
            id: "other".into(),
            label: "Other One".into(),
            reasoning: Vec::new(),
        }];
        assert_eq!(runtime.last_run(), Some(&run), "the context used shows");
        assert_eq!(runtime.known_run().as_ref(), Some(&run));

        runtime.connection = Connection::Live(handle);
        runtime.disconnected = false;
        runtime.install_snapshot(Arc::new(page), None);
        assert_eq!(runtime.last_run(), Some(&run));
    }

    /// A chat that the window's last process saw run shows it too, but not
    /// over what this one has seen.
    #[test]
    fn the_last_process_speaks_only_where_this_one_cannot() {
        let (mut app, card, target, handle) = ran(Provider::Claude);
        let run = chat_runtime(&app, card).known_run().unwrap();
        let json = serde_json::to_string(&run).unwrap();
        assert_eq!(serde_json::from_str::<LastRun>(&json).unwrap(), run);

        let older = LastRun {
            model: Some("Old One".into()),
            ..run.clone()
        };
        publish(&mut app, target, &handle, saved);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.take_up_last_run(older.clone());
        assert_eq!(runtime.last_run(), Some(&run));
        assert_eq!(runtime.known_run(), Some(run), "the next one learns it");

        runtime.last_run = None;
        assert_eq!(runtime.known_run(), None);
        runtime.take_up_last_run(older.clone());
        assert_eq!(runtime.last_run(), Some(&older));
    }
}
