use cagents::mobile::{
    pairing::PublicKey,
    push::{Enrolments, register_proof},
};
use ed25519_dalek::Signer as _;

use super::*;

const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/token";
const P256DH: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
const CHALLENGE: [u8; CHALLENGE_BYTES] = [5; CHALLENGE_BYTES];

fn sign(signer: &ed25519_dalek::SigningKey, proof: &[u8]) -> String {
    let mut blob = Vec::new();
    for part in [&b"ssh-ed25519"[..], &signer.sign(proof).to_bytes()] {
        blob.extend_from_slice(&(part.len() as u32).to_be_bytes());
        blob.extend_from_slice(part);
    }
    BASE64.encode(blob)
}

#[test]
fn each_refusal_says_why_in_the_apis_terms() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let signer = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let phone = PublicKey::ed25519(signer.verifying_key().as_bytes());
    keys.add_phone(&phone, "Phone", "/x/cagents daemon bridge --mobile")
        .unwrap();
    let fingerprint = phone.fingerprint();
    let path = home.path().join("config/mobile-push.json");
    let attempt = |phone: &str, endpoint: &str, signature: &str| {
        register_in(
            &keys, &path, &CHALLENGE, phone, endpoint, P256DH, AUTH, signature,
        )
        .map_err(|error| error.code)
    };
    let signed = |phone: &str, endpoint: &str| {
        sign(
            &signer,
            &register_proof(&CHALLENGE, phone, endpoint, P256DH, AUTH),
        )
    };

    let stranger = PublicKey::ed25519(&[8; 32]).fingerprint();
    assert_eq!(
        attempt(&stranger, ENDPOINT, &signed(&stranger, ENDPOINT)),
        Err(api::ErrorCode::NotFound)
    );
    let insecure = "http://fcm.googleapis.com/x";
    assert_eq!(
        attempt(&fingerprint, insecure, &signed(&fingerprint, insecure)),
        Err(api::ErrorCode::BadRequest)
    );
    assert_eq!(
        attempt(&fingerprint, ENDPOINT, "AAAA"),
        Err(api::ErrorCode::BadRequest)
    );
    let other = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    assert_eq!(
        attempt(
            &fingerprint,
            ENDPOINT,
            &sign(
                &other,
                &register_proof(&CHALLENGE, &fingerprint, ENDPOINT, P256DH, AUTH)
            )
        ),
        Err(api::ErrorCode::NotAllowed)
    );
    assert!(!path.exists());

    attempt(&fingerprint, ENDPOINT, &signed(&fingerprint, ENDPOINT)).unwrap();
    let saved = Enrolments::load(&path).unwrap();
    assert_eq!(saved.phones.len(), 1);
    assert_eq!(saved.phones[0].phone, fingerprint);
}

#[test]
fn a_connection_not_offered_push_wake_refuses_it() {
    let refused = register(None, "SHA256:x", ENDPOINT, P256DH, AUTH, "AAAA").unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::Unavailable);
    let refused = unregister(None, "SHA256:x", "AAAA").unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::Unavailable);
}

#[test]
fn the_ops_parse_as_the_api_names_them() {
    let request: api::Request = serde_json::from_str(&format!(
        r#"{{"id":1,"op":"notifications.register","params":{{"phone":"SHA256:x","endpoint":"{ENDPOINT}","p256dh":"{P256DH}","auth":"{AUTH}","signature":"AAAA"}}}}"#
    ))
    .unwrap();
    assert!(matches!(request.call, api::Call::RegisterPush { .. }));
    assert!(api::Call::OPS.contains(&"notifications.register"));
    assert!(api::Call::OPS.contains(&"notifications.unregister"));
}
