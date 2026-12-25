//! What a conversation, a read of the models it could choose from and the
//! window need to know alike of Omp and its RPC.

use super::Model;
use serde_json::Value;
use std::time::Duration;

pub mod chunks;

/// The protocol whose chunked frames can carry a list of every model.
pub const PROTOCOL_VERSION: u64 = 2;

/// How long a stopped prompt that Omp prepares first, and that never started,
/// keeps its conversation. 18.2.9 describes images for a model that can't see
/// them, and runs a slash command, without noticing an abort; it then starts
/// the loop as though nobody had stopped it.
pub const STOPPED_PREPARATION_GRACE: Duration = Duration::from_secs(30);

/// The slash command `prompt` runs, if it runs one.
pub fn slash_name(prompt: &str) -> Option<&str> {
    // Omp splits command arguments at the first literal space.
    let command = prompt.strip_prefix('/')?;
    let name = command.split_once(' ').map_or(command, |(name, _)| name);
    // Omp matches that whole word against command names, so a prompt that
    // starts with a path such as `/tmp/log.txt` reaches the model as written.
    // MCP prompt commands are named `server:prompt` and may contain a slash.
    (!name.contains('/') || name.contains(':')).then_some(name)
}

/// How cagents names a model Omp reports: Omp serves the same model from
/// several providers, and `--model` takes the two together.
pub fn model_id(model: &Value) -> Option<String> {
    Some(format!(
        "{}/{}",
        model["provider"].as_str()?,
        model["id"].as_str()?
    ))
}

/// The models Omp's `get_available_models` response lists in `data`.
pub fn models(data: &Value) -> Vec<Model> {
    data["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            Some(Model {
                id: model_id(model)?,
                label: model["name"]
                    .as_str()
                    .or_else(|| model["id"].as_str())?
                    .into(),
                reasoning: if model["reasoning"].as_bool() == Some(true) {
                    ["off", "auto"]
                        .into_iter()
                        .chain(
                            model["thinking"]["efforts"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str),
                        )
                        .map(str::to_owned)
                        .collect()
                } else {
                    Vec::new()
                },
            })
        })
        .collect()
}
