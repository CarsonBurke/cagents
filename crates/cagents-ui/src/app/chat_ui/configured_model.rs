//! The model a draft's provider settings start it on while nobody has chosen
//! one, as the machine that will run it reads them.

use super::*;

/// What was last asked, and the model it was answered with.
#[derive(Default)]
pub(super) struct ConfiguredModel {
    asked: Option<chat::Launch>,
    answered: bool,
    /// As the settings spell it. It stands while the same provider is asked
    /// again for a launch that changed, such as in its permissions.
    model: Option<(Provider, String)>,
}

/// Whether `left` and `right` read the same settings. A chosen model is part
/// of a draft's launch and of no settings.
fn same_settings(left: &chat::Launch, right: &chat::Launch) -> bool {
    left.provider == right.provider && left.recipe == right.recipe
}

impl ConfiguredModel {
    /// Notes that `launch` is asked about, or says it already was.
    pub(super) fn ask(&mut self, launch: &chat::Launch) -> bool {
        if self
            .asked
            .as_ref()
            .is_some_and(|asked| same_settings(asked, launch))
        {
            return false;
        }
        self.asked = Some(launch.clone());
        self.answered = false;
        true
    }

    /// Takes the answer for `launch`, unless another was asked about since. A
    /// failed read leaves the model unknown, whatever the settings before
    /// these named.
    pub(super) fn answer(&mut self, launch: &chat::Launch, model: Result<Option<String>, String>) {
        if !self
            .asked
            .as_ref()
            .is_some_and(|asked| same_settings(asked, launch))
        {
            return;
        }
        self.answered = model.is_ok();
        self.model = model
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "the model a draft's settings name could not be read");
                None
            })
            .map(|model| (launch.provider, model));
    }

    /// Forgets a question whose answer goes to a target that is gone.
    pub(super) fn retarget(&mut self) {
        if !self.answered {
            self.asked = None;
        }
    }

    /// Whether what `provider`'s settings name was asked and isn't known yet.
    pub(super) fn awaited(&self, provider: Provider) -> bool {
        !self.answered
            && self
                .asked
                .as_ref()
                .is_some_and(|asked| asked.provider == provider)
    }

    pub(super) fn of(&self, provider: Provider) -> Option<&str> {
        self.model
            .as_ref()
            .filter(|(named_by, _)| *named_by == provider)
            .map(|(_, model)| model.as_str())
    }
}
