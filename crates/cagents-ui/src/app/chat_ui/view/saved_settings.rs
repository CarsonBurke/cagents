//! The model and the permissions of a chat whose footer has no control for
//! them: one opened from History, which reads a saved page rather than its
//! agent, and one whose agent never told the conversation's ID, so that no
//! record of it can be read. The background service tells what the saved one
//! goes on with. What nothing tells says when it will show.

use super::composer_view::{UNHEARD, UNHEARD_YET};
use super::*;
use crate::account::cache::Catalog;

/// Said of a setting that the chat goes on with from the next message. Only
/// its agent can change it.
const CHANGES_LATER: &str = "Can be changed after your next message";

/// The name of the model `id` that a saved conversation goes on with, as
/// `catalog` lists it, and the effort where that isn't the model's default.
fn model_name(id: &str, effort: Option<&str>, catalog: Option<&Catalog>) -> String {
    let models = catalog.map_or(&[][..], |catalog| catalog.models.as_slice());
    let listed = models.iter().find(|model| model.id == id);
    let name = match listed.or_else(|| chat::draft_model::listed(models, id)) {
        Some(model) => model_choice_label(model),
        None if id == "default" => {
            let default = advertised_default(models, catalog);
            default_choice_label(default.map(|model| model.label.as_str()), "Default model")
        }
        None => id.into(),
    };
    let default = catalog.and_then(|catalog| {
        catalog.default_effort(Some(id)).or_else(|| {
            (id == "default")
                .then(|| catalog.default_effort(None))
                .flatten()
        })
    });
    match effort.filter(|effort| !effort.is_empty() && Some(*effort) != default) {
        Some(effort) => format!("{name} · {}", effort_label(effort)),
        None => name.into_owned(),
    }
}

impl Runtime {
    /// Names in `controls` the settings this chat goes on with, where it has
    /// no control for them.
    pub(super) fn name_saved_settings(
        &self,
        controls: &mut SessionControls<'_>,
        transitioning: bool,
        catalog: Option<&Catalog>,
        fit: FooterFit,
        status_bar: crate::settings::ComposerStatusBar,
    ) {
        let snapshot = &self.snapshot;
        let reads_saved = self.has_connected_saved_history(snapshot);
        let unnamed =
            self.never_attached() && !self.is_draft() && self.session.launch.session_id.is_none();
        if !reads_saved && !unnamed {
            return;
        }
        // One that can't go on gets no next message.
        let returns = reads_saved && self.returns_on_send();
        let unheard = if unnamed || (returns && transitioning) {
            Some(UNHEARD_YET)
        } else {
            returns.then_some(UNHEARD)
        };
        let cell =
            |kind: &'static str, told: Option<String>| -> Option<Element<'static, Message>> {
                let (shown, tip) = match told {
                    Some(told) => {
                        let tip = crate::interaction::RichTip::new(format!("{kind}: {told}"));
                        let tip = if returns && !transitioning {
                            tip.note(CHANGES_LATER)
                        } else {
                            tip
                        };
                        let shown = if fit == FooterFit::Tight {
                            without_default(Cow::Owned(told)).into_owned()
                        } else {
                            told
                        };
                        (shown, tip)
                    }
                    None => (kind.to_owned(), crate::interaction::RichTip::new(unheard?)),
                };
                let name = crate::ui_controls::FadeText::caption(shown).limit(fit.label_limit());
                let name = if fit == FooterFit::Wide {
                    name
                } else {
                    name.least(FOOTER_NAME_LEAST)
                };
                Some(crate::interaction::tooltip_above(footer_cell(name), tip))
            };
        // What the background service tells goes before anything else the
        // footer knows of them, which can be older.
        let listed = snapshot.capabilities.model_selection && !snapshot.models.is_empty();
        let told = (snapshot.selected_model.as_deref())
            .filter(|_| reads_saved && !listed)
            .map(|id| model_name(id, snapshot.reasoning.as_deref(), catalog));
        if status_bar.model && (told.is_some() || controls.model.is_none()) {
            controls.model = cell("Model", told);
        }
        let provider = self.session.launch.provider;
        let told = (snapshot.permission_mode.as_deref())
            .filter(|_| reads_saved && snapshot.capabilities.permission_modes.is_empty())
            .map(|mode| chat::permission_mode::label(provider, mode).to_owned());
        if status_bar.permissions
            && (told.is_some()
                || (controls.permissions.is_none() && !draft_permission_modes(provider).is_empty()))
        {
            controls.permissions = cell("Permissions", told);
        }
    }
}
