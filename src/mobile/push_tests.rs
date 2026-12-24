use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::mobile::pairing::PublicKey;

const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG";
// RFC 8291's example subscription.
const P256DH: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

/// The Ed25519 key of the worked example in docs/mobile-api.md.
const PHONE_SEED: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];
const CHALLENGE: [u8; CHALLENGE_BYTES] = [
    0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf,
    0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xbe, 0xbf,
];

fn ssh_blob(parts: &[&[u8]]) -> Vec<u8> {
    ssh_strings(parts)
}

/// An Ed25519 phone key and its signer.
fn ed25519(seed: [u8; 32]) -> (PublicKey, impl Fn(&[u8]) -> String) {
    use ed25519_dalek::Signer as _;
    let signer = ed25519_dalek::SigningKey::from_bytes(&seed);
    let key = PublicKey::ed25519(signer.verifying_key().as_bytes());
    (key, move |data: &[u8]| {
        BASE64.encode(ssh_blob(&[b"ssh-ed25519", &signer.sign(data).to_bytes()]))
    })
}

/// A P-256 phone key, as Android's keystore makes, and its signer.
fn p256_phone(secret: [u8; 32]) -> (PublicKey, impl Fn(&[u8]) -> String) {
    use p256::ecdsa::signature::Signer as _;
    let signer = p256::ecdsa::SigningKey::from_slice(&secret).unwrap();
    let point = signer.verifying_key().to_sec1_point(false);
    let blob = ssh_blob(&[b"ecdsa-sha2-nistp256", b"nistp256", point.as_bytes()]);
    let key = PublicKey::parse(&format!(
        "ecdsa-sha2-nistp256 {}",
        base64::engine::general_purpose::STANDARD.encode(blob)
    ))
    .unwrap();
    (key, move |data: &[u8]| {
        let signature: p256::ecdsa::Signature = signer.sign(data);
        let (r, s) = signature.split_bytes();
        BASE64.encode(ssh_blob(&[
            b"ecdsa-sha2-nistp256",
            &ssh_blob(&[&mpint(&r), &mpint(&s)]),
        ]))
    })
}

fn mpint(bytes: &[u8]) -> Vec<u8> {
    let trimmed: Vec<u8> = bytes
        .iter()
        .copied()
        .skip_while(|byte| *byte == 0)
        .collect();
    if trimmed.first().is_some_and(|byte| byte & 0x80 != 0) {
        [&[0], trimmed.as_slice()].concat()
    } else {
        trimmed
    }
}

/// A signature `openssl dgst -sha256 -sign` made with a throwaway P-256 key,
/// outside the crate that verifies it. Its S is in the upper half of the
/// group order, as about half of a phone keystore's signatures are: P-256
/// accepts both S and its low-S twin, and a verifier that demanded low S
/// would refuse half of a phone's proofs.
#[test]
fn a_p256_phone_signature_made_elsewhere_verifies_with_either_s() {
    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }
    let point = hex(concat!(
        "04",
        "4375bd4077357317134e71b22e929ee8c3978eeaf38edf600bbfc28696ccf6f2",
        "1bab6045b239cdfa1dfb5c787bcc955208cd3c727e1a4878ddf61cb242854f56",
    ));
    let key = PublicKey::parse(&format!(
        "ecdsa-sha2-nistp256 {}",
        base64::engine::general_purpose::STANDARD.encode(ssh_blob(&[
            b"ecdsa-sha2-nistp256",
            b"nistp256",
            &point
        ]))
    ))
    .unwrap();
    let r = hex("0ac7a03495f64f61a3ab97d7fa226597dcbcf3280b0a9ad00fb09d9945dc5d1a");
    let high_s = hex("9baf9928a985c33a18ef9b594dd6eb3be8494ff955d34a447d0784ba2846c7ef");
    let low_s = hex("645066d6567a3cc6e71064a6b22914c3d49daab45144544076b24608d41c5d62");
    let signature =
        |s: &[u8]| ssh_blob(&[b"ecdsa-sha2-nistp256", &ssh_blob(&[&mpint(&r), &mpint(s)])]);
    let data = b"cagents phone proof";
    assert_eq!(key.verify(data, &signature(&high_s)), Ok(()));
    assert_eq!(key.verify(data, &signature(&low_s)), Ok(()));
    assert_eq!(
        key.verify(b"another proof", &signature(&high_s)),
        Err(SignatureError::Wrong)
    );
}

#[test]
fn a_p256_signature_is_two_minimal_positive_numbers() {
    const ECDSA: &[u8] = b"ecdsa-sha2-nistp256";
    let (key, _) = p256_phone([3; 32]);
    let check = |algorithm: &[u8], raw: &[u8]| key.verify(b"proof", &ssh_blob(&[algorithm, raw]));
    let one: &[u8] = &[1];
    // Well-formed, but not this key's; zero, which no signature holds, is
    // written as no bytes.
    let zero: &[u8] = &[];
    for (r, s) in [(one, one), (zero, one), (one, zero)] {
        assert_eq!(
            check(ECDSA, &ssh_blob(&[r, s])),
            Err(SignatureError::Wrong),
            "{r:?} {s:?}"
        );
    }
    let malformed: [&[u8]; 5] = [
        // Zero, and one, with a leading zero they don't need.
        &[0],
        &[0, 1],
        // Negative.
        &[0x80, 1],
        // Longer than a P-256 number, without and with a leading zero.
        &[1; 33],
        &[&[0u8][..], &[0x80; 33]].concat(),
    ];
    for number in malformed {
        for raw in [ssh_blob(&[number, one]), ssh_blob(&[one, number])] {
            assert_eq!(
                check(ECDSA, &raw),
                Err(SignatureError::Malformed),
                "{number:?}"
            );
        }
    }
    let trailing = [ssh_blob(&[one, one]), vec![0]].concat();
    assert_eq!(check(ECDSA, &trailing), Err(SignatureError::Malformed));
    assert_eq!(
        check(ECDSA, &ssh_blob(&[one])),
        Err(SignatureError::Malformed)
    );
    // Another algorithm's signature is another key's, whatever it holds.
    assert_eq!(check(b"ssh-ed25519", &[0; 64]), Err(SignatureError::Wrong));
}

struct Home {
    root: tempfile::TempDir,
    keys: AuthorizedKeys,
    phone: PublicKey,
    sign: Box<dyn Fn(&[u8]) -> String>,
}

impl Home {
    fn new() -> Self {
        let (phone, sign) = ed25519(PHONE_SEED);
        Self::with(phone, Box::new(sign))
    }

    fn with(phone: PublicKey, sign: Box<dyn Fn(&[u8]) -> String>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let keys = AuthorizedKeys::in_home(root.path());
        keys.add_phone(&phone, "Phone", "/x/cagents daemon bridge --mobile")
            .unwrap();
        Self {
            root,
            keys,
            phone,
            sign,
        }
    }

    fn path(&self) -> PathBuf {
        self.root.path().join("config/mobile-push.json")
    }

    /// Registers as the paired phone, signing this connection's challenge.
    fn register(&self, endpoint: &str) -> Result<(), Refusal> {
        let phone = self.phone.fingerprint();
        let signature = (self.sign)(&register_proof(&CHALLENGE, &phone, endpoint, P256DH, AUTH));
        self.register_signed(&phone, endpoint, &signature)
    }

    fn register_signed(&self, phone: &str, endpoint: &str, signature: &str) -> Result<(), Refusal> {
        register(
            &self.keys,
            &self.path(),
            &CHALLENGE,
            phone,
            endpoint,
            P256DH,
            AUTH,
            signature,
            1,
        )
    }

    fn unregister(&self) -> Result<(), Refusal> {
        let phone = self.phone.fingerprint();
        let signature = (self.sign)(&unregister_proof(&CHALLENGE, &phone));
        unregister(&self.keys, &self.path(), &CHALLENGE, &phone, &signature)
    }
}

#[test]
fn a_paired_phone_registers_privately_and_registering_again_replaces_it() {
    let home = Home::new();
    home.register(ENDPOINT).unwrap();
    let mode = fs::metadata(home.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    home.register(&format!("{ENDPOINT}-renewed")).unwrap();
    let saved = Enrolments::load(&home.path()).unwrap();
    assert_eq!(saved.phones.len(), 1);
    assert_eq!(
        saved.phones[0].endpoint.as_str(),
        format!("{ENDPOINT}-renewed")
    );
    assert!(still_paired(&home.keys, &saved.phones[0]).unwrap());

    home.unregister().unwrap();
    assert!(Enrolments::load(&home.path()).unwrap().phones.is_empty());
    // Unregistering twice is fine.
    home.unregister().unwrap();
}

#[test]
fn registrations_a_newer_cagents_saved_are_read() {
    let home = Home::new();
    home.register(ENDPOINT).unwrap();
    let mut saved: serde_json::Value =
        serde_json::from_slice(&fs::read(home.path()).unwrap()).unwrap();
    saved["later"] = true.into();
    saved["phones"][0]["later"] = true.into();
    write_private(&home.path(), &serde_json::to_vec(&saved).unwrap()).unwrap();
    let phones = Enrolments::load(&home.path()).unwrap().phones;
    assert_eq!(phones.len(), 1);
    assert_eq!(phones[0].endpoint.as_str(), ENDPOINT);

    // What isn't a list of registrations still isn't taken for one.
    write_private(&home.path(), br#"{"phones":"none"}"#).unwrap();
    assert!(Enrolments::load(&home.path()).is_err());
}

#[test]
fn a_p256_phone_registers_with_its_keystore_signature() {
    let (phone, sign) = p256_phone([3; 32]);
    let home = Home::with(phone, Box::new(sign));
    home.register(ENDPOINT).unwrap();
    home.unregister().unwrap();
}

#[test]
fn only_a_paired_phone_registers() {
    let home = Home::new();
    let (stranger, sign) = ed25519([9; 32]);
    let phone = stranger.fingerprint();
    let signature = sign(&register_proof(&CHALLENGE, &phone, ENDPOINT, P256DH, AUTH));
    assert_eq!(
        home.register_signed(&phone, ENDPOINT, &signature),
        Err(Refusal::NotPaired)
    );
    assert!(!home.path().exists());
}

#[test]
fn a_paired_phone_cannot_register_or_unregister_as_another() {
    let home = Home::new();
    home.register(ENDPOINT).unwrap();
    let (other, sign) = ed25519([9; 32]);
    home.keys
        .add_phone(&other, "Tablet", "/x/cagents daemon bridge --mobile")
        .unwrap();
    // The tablet signs with its own key but names the phone.
    let phone = home.phone.fingerprint();
    let theirs = "https://push.example.org/tablet";
    let signature = sign(&register_proof(&CHALLENGE, &phone, theirs, P256DH, AUTH));
    assert_eq!(
        home.register_signed(&phone, theirs, &signature),
        Err(Refusal::NotSigned)
    );
    let signature = sign(&unregister_proof(&CHALLENGE, &phone));
    assert_eq!(
        unregister(&home.keys, &home.path(), &CHALLENGE, &phone, &signature),
        Err(Refusal::NotSigned)
    );
    let saved = Enrolments::load(&home.path()).unwrap();
    assert_eq!(saved.phones[0].endpoint.as_str(), ENDPOINT);
}

#[test]
fn a_signature_counts_only_for_its_connection_and_fields() {
    let home = Home::new();
    let phone = home.phone.fingerprint();
    let mut earlier = CHALLENGE;
    earlier[0] ^= 1;
    let replayed = (home.sign)(&register_proof(&earlier, &phone, ENDPOINT, P256DH, AUTH));
    assert_eq!(
        home.register_signed(&phone, ENDPOINT, &replayed),
        Err(Refusal::NotSigned)
    );
    // Signed for one endpoint, sent with another.
    let signed = (home.sign)(&register_proof(&CHALLENGE, &phone, ENDPOINT, P256DH, AUTH));
    assert_eq!(
        home.register_signed(&phone, "https://push.example.org/elsewhere", &signed),
        Err(Refusal::NotSigned)
    );
    // An unregistering signature doesn't register.
    let signed = (home.sign)(&unregister_proof(&CHALLENGE, &phone));
    assert_eq!(
        home.register_signed(&phone, ENDPOINT, &signed),
        Err(Refusal::NotSigned)
    );
    for malformed in [
        "not base64!",
        "AAAA",
        &BASE64.encode(ssh_blob(&[b"ssh-ed25519", b"short"])),
    ] {
        assert!(
            matches!(
                home.register_signed(&phone, ENDPOINT, malformed),
                Err(Refusal::Invalid(_))
            ),
            "{malformed}"
        );
    }
    assert!(!home.path().exists());
}

/// The worked example in docs/mobile-api.md, its signature made with
/// OpenSSL rather than this code.
#[test]
fn the_documented_example_is_what_a_phone_signs() {
    let home = Home::new();
    assert_eq!(
        home.phone.fingerprint(),
        "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg"
    );
    assert_eq!(
        BASE64.encode(CHALLENGE),
        "oKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr8"
    );
    let proof = register_proof(
        &CHALLENGE,
        &home.phone.fingerprint(),
        ENDPOINT,
        P256DH,
        AUTH,
    );
    let expected = "00000018636167656e74732d707573682d72656769737465722d763100000020a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf000000325348413235363a6c626d736f41307949456345695644526e4d57757a6d2b6e562b335a4545705649555271466f65537370670000003768747470733a2f2f66636d2e676f6f676c65617069732e636f6d2f66636d2f73656e642f64534851395a445632776b3a4150413931624700000057424356787372374e5f654e6756527176487444307a545a734563362d56562d4a764c65786871557a4f526378614f7a69362d41595758765442486d34626a79506a7337566438705a4748365352706b4e746f4941697734000000164254425a4d714848367234547473374a5f6153496767";
    assert_eq!(crate::digest::hex(&proof), expected);
    let signature = "AAAAC3NzaC1lZDI1NTE5AAAAQMrOBiS3PRPJJ3sOSSCu0l0DKHXiu955AiGXOe35oHowDpgXTP0MUbrxldbJ7lY6sR_01S7YaITspxO3-g01fwU";
    assert_eq!((home.sign)(&proof), signature);
    home.register_signed(&home.phone.fingerprint(), ENDPOINT, signature)
        .unwrap();
}

#[test]
fn revoking_or_pairing_the_phone_again_ends_its_registration() {
    let home = Home::new();
    home.register(ENDPOINT).unwrap();
    let enrolment = Enrolments::load(&home.path()).unwrap().phones.remove(0);
    home.keys.remove_phone(&home.phone).unwrap();
    assert!(!still_paired(&home.keys, &enrolment).unwrap());
    home.keys
        .add_phone(&home.phone, "Phone", "/x/cagents daemon bridge --mobile")
        .unwrap();
    assert!(!still_paired(&home.keys, &enrolment).unwrap());

    forget(&home.path(), &home.phone.fingerprint()).unwrap();
    assert!(Enrolments::load(&home.path()).unwrap().phones.is_empty());
    // Forgetting with no registrations at all is fine.
    forget(&home.root.path().join("absent.json"), "SHA256:x").unwrap();
}

#[test]
fn a_phone_past_the_limit_replaces_one_no_longer_paired_before_the_oldest() {
    let home = Home::new();
    let register = |seed: u8| {
        let (phone, sign) = ed25519([seed; 32]);
        home.keys
            .add_phone(&phone, "Phone", "/x/cagents daemon bridge --mobile")
            .unwrap();
        let name = phone.fingerprint();
        let signature = sign(&register_proof(&CHALLENGE, &name, ENDPOINT, P256DH, AUTH));
        home.register_signed(&name, ENDPOINT, &signature).unwrap();
        phone
    };
    let registered = || -> Vec<String> {
        let saved = Enrolments::load(&home.path()).unwrap();
        saved.phones.into_iter().map(|phone| phone.phone).collect()
    };
    let phones: Vec<_> = (1..=MAX_PHONES as u8).map(register).collect();
    let mut expected: Vec<_> = phones.iter().map(PublicKey::fingerprint).collect();
    assert_eq!(registered(), expected);

    // Its registration couldn't be deleted when it was removed.
    home.keys.remove_phone(&phones[3]).unwrap();
    expected.remove(3);
    expected.push(register(100).fingerprint());
    assert_eq!(registered(), expected);

    // All of these are paired.
    expected.remove(0);
    expected.push(register(101).fingerprint());
    assert_eq!(registered(), expected);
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
    let phone = home.phone.fingerprint();
    let signature = (home.sign)(&register_proof(&CHALLENGE, &phone, ENDPOINT, P256DH, "x"));
    assert!(matches!(
        register(
            &home.keys,
            &home.path(),
            &CHALLENGE,
            &phone,
            ENDPOINT,
            P256DH,
            "x",
            &signature,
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
