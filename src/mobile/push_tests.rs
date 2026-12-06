use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::mobile::pairing::PublicKey;

const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG";
// RFC 8291's example subscription.
const P256DH: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

struct Home {
    root: tempfile::TempDir,
    keys: AuthorizedKeys,
    phone: PublicKey,
}

impl Home {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let keys = AuthorizedKeys::in_home(root.path());
        let phone = PublicKey::ed25519(&[7; 32]);
        keys.add_phone(&phone, "Phone", "/x/cagents daemon bridge --mobile")
            .unwrap();
        Self { root, keys, phone }
    }

    fn path(&self) -> PathBuf {
        self.root.path().join("config/mobile-push.json")
    }

    fn register(&self, phone: &str, endpoint: &str) -> Result<(), Refusal> {
        register(&self.keys, &self.path(), phone, endpoint, P256DH, AUTH, 1)
    }
}

#[test]
fn a_paired_phone_registers_privately_and_registering_again_replaces_it() {
    let home = Home::new();
    let phone = home.phone.fingerprint();
    home.register(&phone, ENDPOINT).unwrap();
    let mode = fs::metadata(home.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    home.register(&phone, &format!("{ENDPOINT}-renewed"))
        .unwrap();
    let saved = Enrolments::load(&home.path()).unwrap();
    assert_eq!(saved.phones.len(), 1);
    assert_eq!(
        saved.phones[0].endpoint.as_str(),
        format!("{ENDPOINT}-renewed")
    );
    assert!(still_paired(&home.keys, &saved.phones[0]).unwrap());

    unregister(&home.path(), &phone).unwrap();
    assert!(Enrolments::load(&home.path()).unwrap().phones.is_empty());
    // Unregistering twice is fine.
    unregister(&home.path(), &phone).unwrap();
}

#[test]
fn only_a_paired_phone_registers() {
    let home = Home::new();
    let stranger = PublicKey::ed25519(&[9; 32]).fingerprint();
    assert_eq!(home.register(&stranger, ENDPOINT), Err(Refusal::NotPaired));
    assert!(!home.path().exists());
}

#[test]
fn revoking_or_pairing_the_phone_again_ends_its_registration() {
    let home = Home::new();
    home.register(&home.phone.fingerprint(), ENDPOINT).unwrap();
    let enrolment = Enrolments::load(&home.path()).unwrap().phones.remove(0);
    home.keys.remove_phone(&home.phone).unwrap();
    assert!(!still_paired(&home.keys, &enrolment).unwrap());
    home.keys
        .add_phone(&home.phone, "Phone", "/x/cagents daemon bridge --mobile")
        .unwrap();
    assert!(!still_paired(&home.keys, &enrolment).unwrap());
}

#[test]
fn endpoints_and_keys_are_checked() {
    for invalid in [
        "http://fcm.googleapis.com/fcm/send/x",
        "https://user:pass@push.example.org/x",
        "https://localhost/x",
        "https://push.local/x",
        "https://10.0.0.2/x",
        "https://[::1]/x",
        "https://push.example.org/x#fragment",
        "https://push.example.org/a b",
    ] {
        assert!(push_endpoint(invalid).is_err(), "{invalid}");
    }
    let long = format!("https://push.example.org/{}", "a".repeat(MAX_ENDPOINT));
    assert!(push_endpoint(&long).is_err());
    assert!(push_endpoint(ENDPOINT).is_ok());
    assert!(push_endpoint("https://ntfy.sh/upAbCdEf?up=1").is_ok());

    assert!(subscription_keys(P256DH, AUTH).is_ok());
    // Padding as some distributors send it.
    assert!(subscription_keys(&format!("{P256DH}="), &format!("{AUTH}==")).is_ok());
    // Not on the curve: the right length and prefix, but a changed coordinate.
    let mut off_curve = BASE64.decode(P256DH).unwrap();
    off_curve[64] ^= 1;
    assert!(subscription_keys(&BASE64.encode(off_curve), AUTH).is_err());
    assert!(subscription_keys(&P256DH[..40], AUTH).is_err());
    assert!(subscription_keys(P256DH, "c2hvcnQ").is_err());

    let home = Home::new();
    assert!(matches!(
        register(
            &home.keys,
            &home.path(),
            &home.phone.fingerprint(),
            ENDPOINT,
            P256DH,
            "x",
            1
        ),
        Err(Refusal::Invalid(_))
    ));
}

#[test]
fn the_vapid_key_is_made_once_and_kept_private() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config/mobile-push-vapid.key");
    assert!(VapidKey::load(&path).unwrap().is_none());
    let made = VapidKey::load_or_create(&path).unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let again = VapidKey::load_or_create(&path).unwrap();
    assert_eq!(made.public(), again.public());
    let public = BASE64.decode(made.public()).unwrap();
    assert_eq!(public.len(), 65);
    assert_eq!(public[0], 4);
}
