//! Replace a bypassing Antigravity process only after its exact idle actor
//! records the asking policy and its exit is confirmed.
use super::{
    ClientId, CloseTarget, DirectResume, Handle, ProtocolError, Provider, ResumeExecution,
    ServerResponse, Session, SharedHost, attached, direct_resume_account, error, paired_close,
    require_same_resume_account, resume_direct_request, retryable_unavailable, validate_proof,
};
use crate::{account::scope::LaunchAccountScope, chat::ANTIGRAVITY_BYPASS, model::LaunchRecipe};

pub(super) fn terminal_handoff_blocked() -> ProtocolError {
    retryable_unavailable(
        "Antigravity is restarting to ask for permission. Finish that restart before returning to terminal.",
    )
}

pub(super) fn restart(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    idle_generation: u64,
) -> Result<ServerResponse, ProtocolError> {
    if source.launch.provider != Provider::Antigravity || source.launch.session_id.is_none() {
        return Err(error(
            "An asking restart requires an exact Antigravity conversation",
        ));
    }
    let original = {
        let state = host.lock().unwrap_or_else(|poison| poison.into_inner());
        validate_proof(source.proof.as_ref(), state.proof())?;
        if state
            .direct_chat_resumes
            .get(&source.id)
            .is_some_and(|resume| resume.asking_restart && resume.source == source)
        {
            // A response may have been lost after either the old actor's
            // exit or the new one's confirmation. Reuse the exact receipt.
            None
        } else {
            let record = attached(&state, client, source.id)?;
            if record.current_session() != source
                || record.handle.confirmed_session_id() != source.launch.session_id
                || record.handle.actor_identity().is_some()
                || record.handle.is_read_only_history()
                || record.handle.permission_mode().as_deref() != Some(ANTIGRAVITY_BYPASS)
                || record.returning_terminal
                || state.chat_spawning.contains_key(&source.id)
                || state.native_closing.contains_key(&source.id)
            {
                return Err(retryable_unavailable(
                    "The original Antigravity conversation changed before the permission restart",
                ));
            }
            paired_close::Owners::capture(&state, record)?
                .require_stopped_pair(record.paired_terminal.as_ref())?;
            Some(CloseTarget::capture(&state, record)?)
        }
    };
    if let Some(original) = original {
        super::check_launch_account(&source.launch)?;
        let environment = original.handle.recovery_environment();
        let recipe = &source.launch.recipe;
        let current_home = LaunchAccountScope::resolve(
            Provider::Antigravity,
            &recipe.working_directory,
            &recipe.arguments,
            |name| environment.get(name).map(std::ffi::OsString::from),
        )
        .map_err(retryable_unavailable)?;
        require_same_resume_account(direct_resume_account(&original.handle)?, &current_home)?;
        original.require_current(host)?;
        let detached = crate::host::agent_execution::detached_work_on_close(host, source.id);
        original
            .handle
            .close_if_idle_for_asking_restart(idle_generation, detached)
            .map_err(retryable_unavailable)?;

        {
            let mut state = host.lock().unwrap_or_else(|poison| poison.into_inner());
            if !state
                .chats
                .get(&source.id)
                .is_some_and(|record| original.matches(record) && record.handle.is_completed())
            {
                return Err(retryable_unavailable(
                    "Cannot verify the original Antigravity process exited",
                ));
            }
            state.direct_chat_resumes.insert(
                source.id,
                DirectResume {
                    source: source.clone(),
                    execution: ResumeExecution::Stopped(original.instance),
                    permission_mode: Some("default".into()),
                    asking_restart: true,
                    login_refusal: false,
                },
            );
        }
    }
    // Resume under the stopped writer's exact recovery environment, not the
    // window's launcher or most recently selected account.
    resume_direct_request(host, client, source, Default::default(), None, true)
}

/// Carry the provider's last model selection into its private replacement
/// recipe. The pane keeps its immutable issued launch and unsent draft.
pub(super) fn retain_model(recipe: &mut LaunchRecipe, original: &Handle) {
    let Some(snapshot) = original.snapshot(None) else {
        return;
    };
    if let Some(model) = snapshot.selected_model {
        apply_model(recipe, model, snapshot.reasoning);
    }
}

fn apply_model(recipe: &mut LaunchRecipe, model: String, reasoning: Option<String>) {
    let mut original = std::mem::take(&mut recipe.arguments).into_iter();
    while let Some(argument) = original.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), false), |(flag, _)| (flag, true));
        let is_selection = matches!(flag, "--model" | "--effort");
        let value = (!inline && Provider::Antigravity.is_value_option(flag))
            .then(|| original.next())
            .flatten();
        if !is_selection {
            recipe.arguments.push(argument);
            recipe.arguments.extend(value);
        }
    }
    recipe.arguments.extend(["--model".into(), model]);
    if let Some(reasoning) = reasoning {
        recipe.arguments.extend(["--effort".into(), reasoning]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_replaces_the_selected_model_and_keeps_unrelated_argv() {
        let mut recipe = LaunchRecipe {
            arguments: [
                "--log-file",
                "--model",
                "--model=old",
                "--effort",
                "old",
                "--gemini_dir",
                "/selected-home",
                "--conversation",
                "recorded",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            program: "agy".into(),
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_model(&mut recipe, "selected".into(), Some("high".into()));
        assert_eq!(
            recipe.arguments,
            [
                "--log-file",
                "--model",
                "--gemini_dir",
                "/selected-home",
                "--conversation",
                "recorded",
                "--model",
                "selected",
                "--effort",
                "high",
            ]
        );
    }
}
