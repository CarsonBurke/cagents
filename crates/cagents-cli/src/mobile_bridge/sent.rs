//! What became of a message whose answer the phone never got, asked of the
//! daemon by the key the message went under ([`cagents::chat::sent`]).

use cagents::{
    chat::{
        DeliveryKey,
        sent::{Became, Question},
    },
    control::ControlClient,
    model::HostSessionProof,
};
use cagents_mobile_api as api;

use super::{bad_request, work};

/// Names the daemon behind the bridge for [`api::Welcome::service`]: only the
/// one a message was sent to can say that it never came. It means something
/// to a bridge alone.
pub fn service(proof: &HostSessionProof) -> Option<String> {
    serde_json::to_string(proof).ok()
}

/// The key a message goes under, if the phone gave one.
pub fn key(key: Option<&str>) -> Result<Option<DeliveryKey>, api::Error> {
    key.map(|key| {
        key.parse()
            .map_err(|_| bad_request("The message has no usable key."))
    })
    .transpose()
}

pub fn question(key: &str, service: &str) -> Result<Question, api::Error> {
    Ok(Question {
        key: key
            .parse()
            .map_err(|_| bad_request("That names no message."))?,
        service: serde_json::from_str(service)
            .map_err(|_| bad_request("That names no computer the message was sent to."))?,
    })
}

pub fn ask(control: &mut ControlClient, question: Question) -> Result<api::Reply, api::Error> {
    let became = control.chat_sent(question).map_err(work::not_done)?;
    Ok(api::Reply {
        message: Some(outcome(became)),
        ..api::Reply::default()
    })
}

fn outcome(became: Became) -> api::MessageOutcome {
    match became {
        Became::Taken => api::MessageOutcome::Sent,
        Became::NotSent => api::MessageOutcome::NotSent,
        Became::Pending => api::MessageOutcome::Pending,
        Became::Unknown => api::MessageOutcome::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_connection_names_the_daemon_a_message_was_sent_to() {
        let proof: HostSessionProof = serde_json::from_value(serde_json::json!({
            "host_session_id": "host",
            "boot_id": "boot",
            "host_incarnation": "first",
        }))
        .unwrap();
        let sent = DeliveryKey::new_v4();
        let question = question(&sent.to_string(), &service(&proof).unwrap()).unwrap();
        assert_eq!(question.key, sent);
        assert_eq!(question.service, proof);
    }

    #[test]
    fn a_key_or_service_that_is_none_is_refused() {
        assert_eq!(key(None), Ok(None));
        for refused in [
            key(Some("again")).unwrap_err(),
            question("again", "{}").unwrap_err(),
            question(&DeliveryKey::new_v4().to_string(), "this one").unwrap_err(),
        ] {
            assert_eq!(refused.code, api::ErrorCode::BadRequest);
        }
    }
}
