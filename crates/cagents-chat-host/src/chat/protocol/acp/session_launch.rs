//! Reads a launch whose options are all settings of the ACP session or
//! options of its server, as OpenCode's and Mistral Vibe's are. What the
//! options are called is in the provider's [`crate::agent::Acp`].
use super::{Profile, Settings, Startup};
use crate::chat::Launch;

/// What a launch may say beyond the session's settings.
pub struct Options {
    /// Options of the ACP server itself, which it is started with.
    pub server_values: &'static [&'static str],
    pub server_switches: &'static [&'static str],
    /// Options for a terminal that say nothing a native chat needs.
    pub terminal_values: &'static [&'static str],
    pub terminal_switches: &'static [&'static str],
    /// Whether a mode that isn't one of the profile's may be one the person
    /// made, which the session is then asked for by name.
    pub custom_modes: bool,
}

pub fn read(profile: &Profile, options: &Options, launch: &Launch) -> Result<Startup, String> {
    let provider = profile.provider;
    let label = profile.label;
    let acp = provider
        .acp()
        .ok_or_else(|| format!("{label} has no ACP server."))?;
    let mut arguments: Vec<String> = profile.acp_args.iter().map(ToString::to_string).collect();
    let mut settings = Settings::default();
    let mut modes = Vec::new();
    let mut given = launch.recipe.arguments.iter().map(String::as_str);
    while let Some(argument) = given.next() {
        let (name, inline) = match argument.split_once('=') {
            Some((name, value)) if name.starts_with('-') => (name, Some(value)),
            _ => (argument, None),
        };
        let unsupported = || {
            format!(
                "A native {label} chat can't use the launch option {name}. Run {label} in a terminal to use it."
            )
        };
        let switch = inline.is_none();
        let mut value = || {
            inline
                .or_else(|| given.next())
                .ok_or_else(|| format!("{label}'s {name} option is missing its value."))
        };
        if switch && acp.mode_switches.iter().any(|(mode, _)| *mode == name) {
            modes.push((name, None));
        } else if name == acp.mode_option {
            let chosen = value()?;
            if !options.custom_modes && acp.known_meaning(chosen).is_none() {
                return Err(format!(
                    "{label} has no permission mode {chosen:?}; choose {}.",
                    provider.permission_mode_choices()
                ));
            }
            modes.push((name, Some(chosen)));
        } else if Some(name) == acp.mode_fallback_option {
            let chosen = value()?;
            if !acp.modes.iter().any(|(own, _)| *own == chosen) {
                return Err(unsupported());
            }
            modes.push((name, Some(chosen)));
        } else if name == "--model" || name == "-m" && provider.is_value_option(name) {
            settings.model = Some(value()?.to_owned());
        } else if name == acp.effort_option {
            settings.reasoning = Some(value()?.to_owned());
        } else if provider.is_identity_option(name) {
            // The conversation is loaded by the launch's session ID, which
            // the command must name so none can open a different one.
            let named = value()?;
            if launch.session_id.as_deref() != Some(named) {
                return Err(format!(
                    "{label}'s native chat cannot resume conversation {named}: it is not the conversation this chat holds."
                ));
            }
        } else if provider.is_latest_selector(name) {
            return Err(format!(
                "{label}'s native chat resumes a conversation by its ID, not as the most recent one."
            ));
        } else if options.server_values.contains(&name) {
            let value = value()?;
            arguments.extend([name.to_owned(), value.to_owned()]);
        } else if switch && options.server_switches.contains(&name) {
            arguments.push(name.to_owned());
        } else if options.terminal_values.contains(&name) {
            value()?;
        } else if switch && options.terminal_switches.contains(&name) {
            // Says nothing here.
        } else if name.starts_with('-') {
            return Err(unsupported());
        } else {
            return Err(format!(
                "A native {label} chat can't start from a prompt or command on {label}'s command line. Start the chat, then send the prompt."
            ));
        }
    }
    settings.mode = acp.named_mode(&modes).map(|mode| {
        acp.known_meaning(mode)
            .map_or(mode, |meaning| profile.own_mode(meaning))
            .to_owned()
    });
    Ok(Startup {
        bypass: false,
        program: profile.resolve_program(&launch.recipe),
        arguments,
        settings,
    })
}
