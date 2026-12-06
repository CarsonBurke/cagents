use cagents::mobile::{pairing::PublicKey, push::Enrolments};

use super::*;

const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/token";
const P256DH: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

#[test]
fn a_paired_phone_registers_and_anything_else_is_refused_with_a_reason() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let phone = PublicKey::ed25519(&[7; 32]);
    keys.add_phone(&phone, "Phone", "/x/cagents daemon bridge --mobile")
        .unwrap();
    let path = home.path().join("config/mobile-push.json");

    let stranger = PublicKey::ed25519(&[8; 32]).fingerprint();
    let refused = register_in(&keys, &path, &stranger, ENDPOINT, P256DH, AUTH).unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::NotFound);

    let refused = register_in(
        &keys,
        &path,
        &phone.fingerprint(),
        "http://fcm.googleapis.com/x",
        P256DH,
        AUTH,
    )
    .unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::BadRequest);
    let refused =
        register_in(&keys, &path, &phone.fingerprint(), ENDPOINT, AUTH, AUTH).unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::BadRequest);
    assert!(!path.exists());

    register_in(&keys, &path, &phone.fingerprint(), ENDPOINT, P256DH, AUTH).unwrap();
    let saved = Enrolments::load(&path).unwrap();
    assert_eq!(saved.phones.len(), 1);
    assert_eq!(saved.phones[0].phone, phone.fingerprint());
}

#[test]
fn the_ops_parse_as_the_api_names_them() {
    let request: api::Request = serde_json::from_str(&format!(
        r#"{{"id":1,"op":"notifications.register","params":{{"phone":"SHA256:x","endpoint":"{ENDPOINT}","p256dh":"{P256DH}","auth":"{AUTH}"}}}}"#
    ))
    .unwrap();
    assert!(matches!(request.call, api::Call::RegisterPush { .. }));
    assert!(api::Call::OPS.contains(&"notifications.register"));
    assert!(api::Call::OPS.contains(&"notifications.unregister"));
}
