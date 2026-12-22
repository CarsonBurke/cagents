//! Requests and replies added since the numbered protocol recorded the
//! automation messages. They travel only as
//! [`crate::terminal_ipc::named::AutomationJson`], by name, so they leave that
//! recording alone; a daemon without them refuses the request.

use serde::{Deserialize, Serialize};

use super::{Request, Response, prompts::PromptDevice};

/// The variants of [`Request`] its own encoding skips.
#[derive(Serialize, Deserialize)]
enum AddedRequest {
    PromptDevices,
    SetPromptDevice { device: String, allowed: bool },
}

/// The variants of [`Response`] its own encoding skips.
#[derive(Serialize, Deserialize)]
enum AddedResponse {
    PromptDevices(Vec<PromptDevice>),
}

/// A message in its JSON form, whichever way it is encoded.
pub(crate) trait Json: Sized {
    fn to_json(&self) -> serde_json::Result<String>;
    fn from_json(json: &str) -> serde_json::Result<Self>;
}

impl Json for Request {
    fn to_json(&self) -> serde_json::Result<String> {
        match self {
            Self::PromptDevices => serde_json::to_string(&AddedRequest::PromptDevices),
            Self::SetPromptDevice { device, allowed } => {
                serde_json::to_string(&AddedRequest::SetPromptDevice {
                    device: device.clone(),
                    allowed: *allowed,
                })
            }
            recorded => serde_json::to_string(recorded),
        }
    }

    fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json).or_else(|error| match serde_json::from_str(json) {
            Ok(AddedRequest::PromptDevices) => Ok(Self::PromptDevices),
            Ok(AddedRequest::SetPromptDevice { device, allowed }) => {
                Ok(Self::SetPromptDevice { device, allowed })
            }
            Err(_) => Err(error),
        })
    }
}

impl Json for Response {
    fn to_json(&self) -> serde_json::Result<String> {
        match self {
            Self::PromptDevices(devices) => {
                serde_json::to_string(&AddedResponse::PromptDevices(devices.clone()))
            }
            recorded => serde_json::to_string(recorded),
        }
    }

    fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json).or_else(|error| match serde_json::from_str(json) {
            Ok(AddedResponse::PromptDevices(devices)) => Ok(Self::PromptDevices(devices)),
            Err(_) => Err(error),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_added_travels_by_name_in_json_alone() {
        let set = Request::SetPromptDevice {
            device: "laptop".into(),
            allowed: true,
        };
        for (request, json) in [
            (Request::PromptDevices, r#""PromptDevices""#),
            (
                set,
                r#"{"SetPromptDevice":{"device":"laptop","allowed":true}}"#,
            ),
            // One recorded keeps its own form.
            (Request::PromptAnswering, r#""PromptAnswering""#),
        ] {
            assert_eq!(request.to_json().unwrap(), json);
            assert_eq!(Request::from_json(json).unwrap(), request);
        }
        assert!(postcard::to_stdvec(&Request::PromptDevices).is_err());
        assert!(Request::from_json(r#""LaterRequest""#).is_err());

        let devices = Response::PromptDevices(vec![PromptDevice {
            device: "laptop".into(),
            allowed: true,
            state: None,
        }]);
        let json = devices.to_json().unwrap();
        assert_eq!(
            json,
            r#"{"PromptDevices":[{"device":"laptop","allowed":true,"state":null}]}"#
        );
        assert_eq!(Response::from_json(&json).unwrap(), devices);
        assert!(postcard::to_stdvec(&devices).is_err());
    }
}
