use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Launch {
    pub provider: Provider,
    /// The original agent executable, launch options, working directory and environment.
    pub recipe: LaunchRecipe,
    /// An exact provider conversation identifier, never a latest-session selector.
    pub session_id: Option<String>,
    /// The model and effort chosen for an unstarted draft's first message, so
    /// that every window showing the draft shows and starts it on them. It
    /// applies only to the draft it was chosen in (see
    /// [`ChatDraftModel::applies_to`]) and never reaches the provider's
    /// process. Absent from an older record or peer, which kept the choice
    /// with the window, and from a started chat's launch. Boxed because it is
    /// rarely present and every launch carries the slot.
    #[serde(default)]
    pub draft_model: Option<Box<crate::model::ChatDraftModel>>,
}

/// As derived, except that a peer from before [`Launch::draft_model`] is sent
/// the fields it decodes. A saved launch without a choice is written as it
/// was before the field, so a record an older release digested, such as an
/// update's census, digests alike.
impl Serialize for Launch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let before =
            crate::terminal_ipc::encoding_before(crate::terminal_ipc::DRAFT_MODEL_IN_LAUNCH)
                || (serializer.is_human_readable() && self.draft_model.is_none());
        if !before {
            return Self::serialize(self, serializer);
        }
        #[derive(Serialize)]
        #[serde(rename = "Launch")]
        struct Before<'a> {
            provider: &'a Provider,
            recipe: &'a LaunchRecipe,
            session_id: &'a Option<String>,
        }
        Before {
            provider: &self.provider,
            recipe: &self.recipe,
            session_id: &self.session_id,
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a peer before [`Launch::draft_model`]
/// carries no draft choice.
impl<'de> Deserialize<'de> for Launch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::DRAFT_MODEL_IN_LAUNCH) {
            return Self::deserialize(deserializer);
        }
        #[derive(Deserialize)]
        #[serde(rename = "Launch")]
        struct Before {
            provider: Provider,
            recipe: LaunchRecipe,
            session_id: Option<String>,
        }
        let Before {
            provider,
            recipe,
            session_id,
        } = Before::deserialize(deserializer)?;
        Ok(Self {
            provider,
            recipe,
            session_id,
            draft_model: None,
        })
    }
}

impl Launch {
    /// Whether the Muse launch names an approval policy in its arguments.
    #[cfg(feature = "ui")]
    pub fn has_explicit_muse_approval_mode(&self) -> bool {
        self.provider == Provider::Muse
            && self.provider.acp().is_some_and(|acp| {
                named_acp_permission_modes(&self.recipe, acp)
                    .next()
                    .is_some()
            })
    }

    /// Claude's exact saved transcript remains readable after its working
    /// directory is removed, without starting a provider in another directory.
    pub fn needs_read_only_history(&self) -> bool {
        self.reads_history_once_gone()
            && matches!(std::fs::metadata(&self.recipe.working_directory), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    }

    /// Whether its saved transcript stays readable once its working directory
    /// is gone, wherever that directory was: on this computer, or on a
    /// device that reported it gone.
    pub fn reads_history_once_gone(&self) -> bool {
        self.provider == Provider::Claude && self.names_saved_conversation()
    }

    /// Whether the daemon can open this conversation's saved history to read,
    /// without starting its agent.
    pub fn opens_saved_history(&self) -> bool {
        self.provider.saves_readable_history() && self.names_saved_conversation()
    }

    fn names_saved_conversation(&self) -> bool {
        self.session_id
            .as_ref()
            .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
            && self.recipe.working_directory.is_absolute()
            && !self.recipe.working_directory.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
    }

    /// Resume with the last provider-confirmed policy, when the terminal
    /// can express it. The original launch only supplies an unreported mode.
    pub fn terminal_recipe_with_permission_mode(
        &self,
        mode: Option<&str>,
    ) -> Result<LaunchRecipe, &'static str> {
        let mut recipe = self.terminal_recipe().ok_or(
            "Cannot form a safe terminal resume command for this conversation's exact ID.",
        )?;
        apply_terminal_permission_mode(&mut recipe, self.provider, mode)?;
        Ok(recipe)
    }

    /// Whether `recipe` is a terminal this conversation may hand off to: its
    /// exact resume, either as launched or under one valid permission mode. The
    /// mode comes from the live session, which storage does not hold, so this
    /// cannot prove which mode was confirmed; it proves the recipe differs from
    /// the resume by nothing else.
    pub fn resumes_in_terminal(&self, recipe: &LaunchRecipe) -> bool {
        if self.provider == Provider::Codex {
            // Older daemons kept the permission options of the launch.
            return self.terminal_recipe_with_permission_mode(None).as_ref() == Ok(recipe)
                || self.terminal_recipe().as_ref() == Some(recipe);
        }
        let mode = if self.provider.speaks_acp() {
            // An exact resume can leave its original mode unnamed.
            if self.terminal_recipe_with_permission_mode(None).as_ref() == Ok(recipe) {
                return true;
            }
            acp_permission_mode(recipe, self.provider)
        } else {
            match recipe.arguments.as_slice() {
                [.., flag, mode] if flag == "--permission-mode" => Some(mode.clone()),
                _ => None,
            }
        };
        let confirmed = self.terminal_recipe_with_permission_mode(mode.as_deref());
        if confirmed.as_ref() == Ok(recipe) {
            return true;
        }
        if self.provider == Provider::Antigravity {
            if mode.as_deref() == Some(ANTIGRAVITY_BYPASS) {
                // Older daemons issued the switch without the session mode.
                return confirmed.is_ok_and(|mut legacy| {
                    if let Some(acp) = self.provider.acp() {
                        write_acp_permission_mode(&mut legacy, self.provider, acp, None);
                    }
                    legacy == *recipe
                });
            }
            if let Some(range) =
                crate::agent::antigravity::terminal_permission_override(&recipe.arguments)
            {
                // The terminal worker keeps a strict home strict. Recognize the
                // observed process without reading mutable account settings here.
                let mut observed = recipe.clone();
                observed.arguments.splice(
                    range,
                    [
                        "--settings".into(),
                        crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS.into(),
                    ],
                );
                return confirmed.as_ref() == Ok(&observed);
            }
            // Older daemons issued exact receipts with only the non-default
            // mode option. Recognize those relationships in saved workspaces
            // while preparing the protected recipe for new handoffs.
            return mode.as_deref().is_some_and(|mode| {
                mode != "default"
                    && self.provider.permission_modes().contains(&mode)
                    && self.terminal_recipe().is_some_and(|mut legacy| {
                        if legacy != *recipe {
                            apply_acp_permission_mode(&mut legacy, self.provider, mode);
                        }
                        legacy == *recipe
                    })
            });
        }
        if self.provider != Provider::Muse {
            return false;
        }
        // Older daemons left on-request unnamed and placed a non-default
        // mode before a bare resume subcommand. Recognize exact receipts
        // already issued that way while emitting the corrected argv.
        if mode.as_deref() == Some("auto") {
            return self.terminal_recipe().is_some_and(|mut legacy| {
                let acp = self.provider.acp().expect("Muse has an ACP adapter");
                write_acp_permission_mode(&mut legacy, self.provider, acp, None);
                legacy == *recipe
            });
        }
        confirmed.is_ok_and(|mut legacy| {
            if legacy.arguments.len() != 4 {
                return false;
            }
            legacy.arguments.rotate_right(2);
            legacy == *recipe
        })
    }

    /// Return to the CLI using the current provider-confirmed identity, not a
    /// stale ID from the original argv before a native /clear or session switch.
    /// Native resumes also use this shape. To start a terminal from a chat,
    /// validate its approval mode with `terminal_recipe_with_permission_mode`.
    pub fn terminal_recipe(&self) -> Option<LaunchRecipe> {
        let id = self.session_id.as_deref()?;
        if id.len() != 36
            || uuid::Uuid::parse_str(id).is_err()
            || Provider::from_program(&self.recipe.program) != Some(self.provider)
        {
            return None;
        }
        let mut recipe = self.recipe.clone();
        let mut arguments = Vec::with_capacity(recipe.arguments.len() + 2);
        let mut original = recipe.arguments.iter();
        while let Some(argument) = original.next() {
            let (flag, inline) = argument
                .split_once('=')
                .map_or((argument.as_str(), None), |(flag, value)| {
                    (flag, Some(value))
                });
            if self.provider.is_identity_option(flag) {
                if inline.is_none() {
                    original.next()?;
                }
            } else {
                arguments.push(argument.clone());
                if inline.is_none()
                    && (self.provider.is_cwd_option(flag) || self.provider.is_value_option(flag))
                {
                    arguments.push(original.next()?.clone());
                }
            }
        }
        self.provider.append_resume(&mut arguments, id.into());
        recipe.arguments = arguments;
        crate::model::agent_recovery::resume_recipe(&recipe)
    }
}

/// Has `recipe`, which resumes a conversation, go on with the model and effort
/// chosen for it since it was launched, stripping any stale model/effort flags
/// first while preserving all other arguments (such as permission mode,
/// sandbox flags, value-taking options, and anything after `--`).
pub fn apply_model_settings(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    model: Option<&str>,
    effort: Option<&str>,
) {
    if provider == Provider::Codex {
        return;
    }
    let acp = provider.acp();
    let canonical_effort = match provider {
        Provider::Claude => "--effort",
        Provider::Omp => "--thinking",
        provider if provider.is_acp() => acp.map_or("--reasoning-effort", |acp| acp.effort_option),
        _ => return,
    };
    let is_stripped_flag = |flag: &str| match provider {
        Provider::Claude => matches!(flag, "--model" | "--effort"),
        Provider::Omp => matches!(flag, "--model" | "--thinking"),
        provider if provider.is_acp() => {
            flag == "--model"
                || (provider == Provider::OpenCode && flag == "-m")
                || flag == canonical_effort
                || matches!(flag, "--reasoning-effort" | "--effort" | "--thinking")
        }
        _ => false,
    };
    let takes_separate_value = |flag: &str| {
        provider.is_value_option(flag)
            || provider.is_identity_option(flag)
            || acp.is_some_and(|acp| flag == acp.mode_option)
            || (provider == Provider::Claude
                && super::fresh::claude_arity(flag) == Some(super::fresh::ArgumentArity::Value))
            || (provider == Provider::Omp && flag == "--mode")
    };

    let mut stripped = Vec::with_capacity(recipe.arguments.len() + 4);
    let mut tail = Vec::new();
    let mut iter = std::mem::take(&mut recipe.arguments).into_iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            tail.push(arg);
            tail.extend(iter);
            break;
        }
        if is_stripped_flag(&arg) {
            if iter.peek().is_some_and(|next| !next.starts_with('-')) {
                let _ = iter.next();
            }
            continue;
        }
        if let Some((flag, _)) = arg.split_once('=')
            && is_stripped_flag(flag)
        {
            continue;
        }
        let preserve_value = takes_separate_value(&arg);
        stripped.push(arg);
        if preserve_value && let Some(value) = iter.next() {
            stripped.push(value);
        }
    }
    if let Some(model) = model {
        stripped.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = effort {
        stripped.extend([canonical_effort.to_owned(), effort.to_owned()]);
    }
    stripped.extend(tail);
    recipe.arguments = stripped;
}

pub fn apply_claude_permission_mode(recipe: &mut LaunchRecipe, mode: &str) -> bool {
    if !matches!(
        mode,
        "default" | "manual" | "auto" | "acceptEdits" | "plan" | "dontAsk" | "bypassPermissions"
    ) {
        return false;
    }
    clear_claude_permission_mode(recipe);
    recipe
        .arguments
        .extend(["--permission-mode".into(), mode.into()]);
    true
}

pub fn clear_claude_permission_mode(recipe: &mut LaunchRecipe) {
    recipe.environment.remove("CLAUDE_CODE_PERMISSION_MODE");
    clear_claude_mode_options(&mut recipe.arguments);
}

/// Takes the options that name a permission mode out of Claude Code's
/// `arguments`.
pub fn clear_claude_mode_options(arguments: &mut Vec<String>) {
    let mut original = std::mem::take(arguments).into_iter();
    while let Some(argument) = original.next() {
        match argument.as_str() {
            "--permission-mode" => {
                original.next();
            }
            "--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions" => {}
            value if value.starts_with("--permission-mode=") => {}
            _ => arguments.push(argument),
        }
    }
}

/// Has Claude Code start on `model` at `effort` in place of what `recipe`
/// names. Its own default model, and no effort, are named by leaving them out.
pub fn apply_claude_model(recipe: &mut LaunchRecipe, model: &str, effort: Option<&str>) {
    use super::fresh::{ArgumentArity, claude_arity};
    let mut arguments = Vec::with_capacity(recipe.arguments.len() + 4);
    let mut original = std::mem::take(&mut recipe.arguments).into_iter();
    while let Some(argument) = original.next() {
        let flag = argument
            .split_once('=')
            .map_or(argument.as_str(), |(flag, _)| flag);
        let chosen = matches!(flag, "--model" | "--effort");
        // An option's value is never read as one of these itself.
        let value = (claude_arity(&argument) == Some(ArgumentArity::Value))
            .then(|| original.next())
            .flatten();
        if !chosen {
            arguments.push(argument);
            arguments.extend(value);
        }
    }
    if model != "default" {
        arguments.extend(["--model".into(), model.into()]);
    }
    if let Some(effort) = effort {
        arguments.extend(["--effort".into(), effort.into()]);
    }
    recipe.arguments = arguments;
}

/// Apply a native chat's mode to a terminal launch, or check the recorded
/// mode when the chat has yet to report one.
pub fn apply_terminal_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    mode: Option<&str>,
) -> Result<(), &'static str> {
    if provider == Provider::Muse {
        let acp = provider.acp().expect("Muse has an ACP adapter");
        let confirmed = mode.is_some();
        let Some(mode) = mode.or_else(|| named_acp_permission_modes(recipe, acp).last()) else {
            return Ok(());
        };
        if mode == crate::agent::muse::READ_ONLY {
            return Err(
                "Muse's terminal has no equivalent for Read only, never ask. Change the permission mode in chat before switching to terminal.",
            );
        }
        let Some(meaning) = crate::agent::muse::approval_meaning(mode) else {
            return Err(
                "Muse's approval mode is unknown. Choose a supported mode in chat before switching to terminal.",
            );
        };
        let terminal = acp.own_mode(meaning);
        if terminal == "dontAsk" {
            return Err(
                "Muse's terminal has no equivalent for Deny unmatched actions. Change the permission mode in chat before switching to terminal.",
            );
        }
        // A confirmed mode must be explicit even when it is the default.
        // Muse can otherwise take its policy from configuration or switches.
        if confirmed || !named_acp_permission_modes(recipe, acp).eq([terminal]) {
            write_acp_permission_mode(recipe, provider, acp, Some(terminal));
        }
    } else if provider == Provider::Claude {
        if let Some(mode) = mode {
            apply_claude_permission_mode(recipe, mode);
        }
    } else if provider == Provider::Codex {
        crate::agent::codex::apply_permission_mode(&mut recipe.arguments, mode)?;
    } else if provider == Provider::Antigravity {
        apply_antigravity_terminal_permission_mode(recipe, mode)?;
    } else if let Some(acp) = provider.acp() {
        let confirmed = mode.is_some();
        let Some(mode) = mode.or_else(|| named_acp_permission_mode(recipe, provider, acp)) else {
            return Ok(());
        };
        let Some(meaning) = acp.known_meaning(mode) else {
            return Err(
                "This chat's permission mode is unknown. Choose a supported mode in chat before switching to terminal.",
            );
        };
        let terminal = acp.own_mode(meaning);
        if confirmed || !named_acp_permission_modes(recipe, acp).eq([terminal]) {
            write_acp_permission_mode(recipe, provider, acp, Some(terminal));
        }
    }
    Ok(())
}

pub(super) fn apply_antigravity_terminal_permission_mode(
    recipe: &mut LaunchRecipe,
    mode: Option<&str>,
) -> Result<(), &'static str> {
    use crate::agent::antigravity::{
        TERMINAL_REVIEW_SETTINGS, is_terminal_permission_override, permission_insertion_index,
        remove_bypass_options, terminal_permission_override, terminal_settings_options,
    };

    let provider = Provider::Antigravity;
    let acp = provider.acp().expect("Antigravity has an ACP adapter");
    let chosen = mode
        .filter(|mode| *mode == ANTIGRAVITY_BYPASS || provider.permission_modes().contains(mode))
        .map(|mode| acp.own_mode(mode));
    let recorded = || {
        if antigravity_bypasses(recipe) {
            Some(ANTIGRAVITY_BYPASS)
        } else {
            let named = antigravity_mode(recipe)?;
            acp.modes
                .iter()
                .find_map(|(own, _)| (*own == named).then_some(*own))
        }
    };
    let Some(mode) = chosen.or_else(recorded) else {
        return Ok(());
    };
    if mode == ANTIGRAVITY_BYPASS {
        apply_native_permission_mode(recipe, provider, ANTIGRAVITY_BYPASS);
        write_acp_permission_mode(
            recipe,
            provider,
            acp,
            Some(crate::agent::antigravity::BYPASS_SESSION_MODE),
        );
        return Ok(());
    }

    // Arbitrary session settings can override permissions and may refer to
    // an external file. Unlike the exact cagents setting, they cannot be
    // converted or silently replaced.
    if terminal_settings_options(&recipe.arguments)
        .any(|(_, value)| !value.is_some_and(is_terminal_permission_override))
    {
        return Err(
            "Antigravity's custom session settings cannot keep the chat's permission mode in a terminal. Remove the custom settings before switching.",
        );
    }
    let terminal_mode = (Some(mode) != acp.default_mode).then_some(mode);
    write_acp_permission_mode(recipe, provider, acp, terminal_mode);
    remove_bypass_options(&mut recipe.arguments);
    if terminal_permission_override(&recipe.arguments).is_none() {
        let position = permission_insertion_index(&recipe.arguments);
        recipe.arguments.splice(
            position..position,
            ["--settings".into(), TERMINAL_REVIEW_SETTINGS.into()],
        );
    }
    Ok(())
}

/// Names the cagents permission mode `meaning` on an ACP agent's terminal
/// command line, in the agent's own words, in place of any mode it named.
/// Returns whether `provider` serves ACP and has such a mode.
pub fn apply_acp_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    meaning: &str,
) -> bool {
    let Some(acp) = provider.acp() else {
        return false;
    };
    // Antigravity approves everything with a switch beside its modes, which
    // then name nothing the conversation does differently.
    if provider == Provider::Antigravity && meaning == ANTIGRAVITY_BYPASS {
        write_acp_permission_mode(recipe, provider, acp, None);
        if !antigravity_bypasses(recipe) {
            let at = crate::agent::antigravity::permission_insertion_index(&recipe.arguments);
            recipe
                .arguments
                .insert(at, crate::agent::antigravity::BYPASS_SWITCH.into());
        }
        return true;
    }
    if provider == Provider::Muse && meaning == crate::agent::muse::READ_ONLY {
        write_acp_permission_mode(recipe, provider, acp, Some("dontAsk"));
        for switch in ["--disable-write", "--disable-shell"] {
            if !recipe.arguments.iter().any(|arg| arg == switch) {
                recipe.arguments.push(switch.into());
            }
        }
        return true;
    }
    let meaning = if provider == Provider::Muse {
        crate::agent::muse::approval_meaning(meaning)
    } else {
        acp.known_meaning(meaning)
    };
    let Some(own) = meaning.map(|meaning| acp.own_mode(meaning)) else {
        return false;
    };
    // An explicit default holds over the person's settings, where the
    // command line takes one.
    let mode = (acp.names_default_mode || acp.default_mode != Some(own)).then_some(own);
    write_acp_permission_mode(recipe, provider, acp, mode);
    true
}

/// The cagents mode of Antigravity's `--dangerously-skip-permissions`.
pub const ANTIGRAVITY_BYPASS: &str = "bypassPermissions";

/// Apply the mode a person chose for a native conversation, or one it last
/// confirmed, so that nothing else decides it. This is
/// [`apply_acp_permission_mode`], except that Antigravity's default is named
/// (`--mode default`, which only its ACP server takes) rather than left out:
/// a launch that names nothing follows the person's Antigravity settings, as
/// its terminal does, which could say to ask nothing. A mode other than
/// bypass also drops the switch, which a mode does not override.
pub fn apply_native_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    meaning: &str,
) -> bool {
    if !apply_acp_permission_mode(recipe, provider, meaning) {
        return false;
    }
    if provider == Provider::Antigravity {
        crate::agent::antigravity::remove_terminal_permission_overrides(&mut recipe.arguments);
    }
    if provider == Provider::Antigravity && meaning != ANTIGRAVITY_BYPASS {
        crate::agent::antigravity::remove_bypass_options(&mut recipe.arguments);
        if let Some(acp) = provider.acp()
            && antigravity_mode(recipe).is_none()
        {
            write_acp_permission_mode(recipe, provider, acp, acp.default_mode);
        }
    }
    true
}

pub(super) fn write_acp_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    acp: crate::agent::Acp,
    mode: Option<&str>,
) {
    if provider == Provider::Antigravity {
        use crate::agent::antigravity::{mode_options, permission_insertion_index};
        let ranges = mode_options(&recipe.arguments)
            .map(|(range, _)| range)
            .collect::<Vec<_>>();
        for range in ranges.into_iter().rev() {
            recipe.arguments.drain(range);
        }
        if let Some(mode) = mode {
            let at = permission_insertion_index(&recipe.arguments);
            recipe
                .arguments
                .splice(at..at, [acp.mode_option.into(), mode.into()]);
        }
        return;
    }
    let mut arguments = Vec::with_capacity(recipe.arguments.len() + 2);
    let mut original = std::mem::take(&mut recipe.arguments).into_iter();
    let inline = format!("{}=", acp.mode_option);
    while let Some(argument) = original.next() {
        if argument == acp.mode_option {
            original.next();
        } else if !argument.starts_with(&inline)
            && !acp
                .mode_switches
                .iter()
                .any(|(switch, _)| *switch == argument)
        {
            arguments.push(argument);
        }
    }
    // Keep the provider's selector at the end when its CLI expects it there.
    // Muse places the resume subcommand and ID before its options.
    if let Some(mode) = mode {
        let at = match arguments.as_slice() {
            [.., flag, _]
                if !provider.resume_precedes_options() && flag == provider.resume_flag() =>
            {
                arguments.len() - 2
            }
            _ => arguments.len(),
        };
        arguments.splice(at..at, [acp.mode_option.into(), mode.into()]);
    }
    recipe.arguments = arguments;
}

/// The cagents permission mode an ACP agent's terminal command line starts
/// it in, for a provider that serves ACP. `None` where the command line names
/// none and the person's own settings choose it.
pub fn acp_permission_mode(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    let acp = provider.acp()?;
    let mode = if provider == Provider::Antigravity {
        if antigravity_bypasses(recipe) {
            return Some(ANTIGRAVITY_BYPASS.to_owned());
        }
        antigravity_mode(recipe)
    } else {
        named_acp_permission_mode(recipe, provider, acp)
    }
    .or(acp.default_mode)?;
    Some(acp.mode_meaning(mode).to_owned())
}

/// The agent's own mode `recipe`'s command line starts it in, as far as it
/// names one.
fn named_acp_permission_mode(
    recipe: &LaunchRecipe,
    provider: Provider,
    acp: crate::agent::Acp,
) -> Option<&str> {
    let mut options = Vec::new();
    let mut arguments = recipe.arguments.iter().map(String::as_str);
    while let Some(argument) = arguments.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(flag, value)| (flag, Some(value)));
        let takes_value = flag == acp.mode_option
            || provider.is_value_option(flag)
            || provider.is_cwd_option(flag);
        let value = inline.or_else(|| takes_value.then(|| arguments.next()).flatten());
        options.push((flag, value));
    }
    acp.named_mode(&options)
}

pub(super) fn antigravity_mode(recipe: &LaunchRecipe) -> Option<&str> {
    crate::agent::antigravity::mode_options(&recipe.arguments)
        .filter_map(|(_, value)| value)
        .last()
}

pub(super) fn named_acp_permission_modes(
    recipe: &LaunchRecipe,
    acp: crate::agent::Acp,
) -> impl Iterator<Item = &str> {
    let inline = format!("{}=", acp.mode_option);
    let mut arguments = recipe.arguments.iter();
    std::iter::from_fn(move || {
        while let Some(argument) = arguments.next() {
            if argument == acp.mode_option {
                return arguments.next().map(String::as_str);
            }
            if let Some(mode) = argument.strip_prefix(&inline) {
                return Some(mode);
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resumed_launch_takes_the_model_and_effort_chosen_since() {
        let mut recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: vec![
                "--permission-mode".into(),
                "default".into(),
                "--system-prompt".into(),
                "--model".into(),
                "--model".into(),
                "opus".into(),
                "--effort=xhigh".into(),
                "--".into(),
                "--model".into(),
                "keep-after-double-dash".into(),
            ],
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_model_settings(&mut recipe, Provider::Claude, Some("haiku"), None);
        assert_eq!(
            recipe.arguments,
            vec![
                "--permission-mode",
                "default",
                "--system-prompt",
                "--model",
                "--model",
                "haiku",
                "--",
                "--model",
                "keep-after-double-dash",
            ]
        );
        // Resetting Claude to default (`None`) strips `--model` cleanly.
        apply_model_settings(&mut recipe, Provider::Claude, None, None);
        assert_eq!(
            recipe.arguments,
            vec![
                "--permission-mode",
                "default",
                "--system-prompt",
                "--model",
                "--",
                "--model",
                "keep-after-double-dash",
            ]
        );

        // Antigravity's `--sandbox` is a boolean switch (no value) and must
        // never swallow a following `--model` or `--effort` flag.
        let mut agy_sandbox = LaunchRecipe {
            program: "agy".into(),
            arguments: vec![
                "--sandbox".into(),
                "--model".into(),
                "gemini-4-neon".into(),
                "--effort".into(),
                "xhigh".into(),
            ],
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_model_settings(
            &mut agy_sandbox,
            Provider::Antigravity,
            Some("gemini-3.8-flash"),
            None,
        );
        assert_eq!(
            agy_sandbox.arguments,
            vec!["--sandbox", "--model", "gemini-3.8-flash"]
        );

        let mut agy = LaunchRecipe {
            program: "agy".into(),
            arguments: vec![
                "--model=gemini-3.8-flash".into(),
                "--effort".into(),
                "high".into(),
                "--model".into(),
                "--sandbox".into(),
            ],
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_model_settings(
            &mut agy,
            Provider::Antigravity,
            Some("gemini-4-neon"),
            Some("low"),
        );
        assert_eq!(
            agy.arguments,
            vec![
                "--sandbox",
                "--model",
                "gemini-4-neon",
                Provider::Antigravity
                    .acp()
                    .map_or("--reasoning-effort", |acp| acp.effort_option),
                "low",
            ]
        );
    }

    #[test]
    fn a_claude_launch_takes_the_model_and_effort_chosen_since() {
        let launched = |arguments: &[&str]| LaunchRecipe {
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            program: "claude".into(),
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let mut recipe = launched(&[
            "--system-prompt",
            "--model",
            "--model=opus",
            "--effort",
            "low",
            "--chrome",
        ]);
        apply_claude_model(&mut recipe, "sonnet", Some("high"));
        assert_eq!(
            recipe.arguments,
            [
                "--system-prompt",
                "--model",
                "--chrome",
                "--model",
                "sonnet",
                "--effort",
                "high"
            ]
        );
        apply_claude_model(&mut recipe, "default", None);
        assert_eq!(recipe.arguments, ["--system-prompt", "--model", "--chrome"]);
    }
}
