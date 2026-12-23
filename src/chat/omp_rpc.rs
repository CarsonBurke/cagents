//! What a conversation and a read of the models it could choose from both
//! need of Omp's RPC.

use super::Model;
use serde_json::Value;

pub mod chunks;

/// The protocol whose chunked frames can carry a list of every model.
pub const PROTOCOL_VERSION: u64 = 2;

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
