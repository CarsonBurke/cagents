use crate::{Error, Keyring, Keys, cancelled};
use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use zeroize::Zeroizing;

type Key = Zeroizing<[u8; 16]>;

/// Chromium's fixed CBC initialization vector: sixteen spaces.
const IV: [u8; 16] = [b' '; 16];

/// Decrypts one profile's Linux `v10`/`v11` cookie values (AES-128-CBC with
/// a PBKDF2-SHA1 key). Keyring sources are visited on demand and their keys
/// are reused for later cookies in the profile.
pub(super) struct Decryptor<'a> {
    keyring: Keyring,
    cancel: &'a AtomicBool,
    /// `None` until the first `v11` value, then the candidates in order of
    /// most recent success.
    stored: Option<Vec<Key>>,
    next_source: Option<usize>,
    lookup_error: Option<Error>,
}

impl<'a> Decryptor<'a> {
    pub(super) fn new(keyring: Keyring, cancel: &'a AtomicBool) -> Self {
        Self {
            keyring,
            cancel,
            stored: None,
            next_source: Some(0),
            lookup_error: None,
        }
    }

    /// `version` is the cookie database's `meta` version: from 24 on, each
    /// plaintext begins with the SHA-256 of its host, which verifies the key.
    pub(super) fn decrypt(
        &mut self,
        bytes: &[u8],
        host: &str,
        version: i64,
        keys: &mut impl Keys,
    ) -> Result<Zeroizing<String>, Error> {
        let (prefix, ciphertext) = bytes.split_at_checked(3).ok_or(Error::Decryption)?;
        let attempt = |key: &Key| open(key, ciphertext, host, version);
        match prefix {
            // `v10` uses a fixed password when no keyring was available.
            // Chromium also falls back to an empty password for either
            // prefix after a keyring failure, so try that last.
            b"v10" => [derive(b"peanuts"), derive(b"")]
                .iter()
                .find_map(attempt)
                .ok_or(Error::Decryption),
            // CBC needs whole blocks and padding, plus two host-hash blocks
            // since v24. These values cannot decrypt with any key.
            b"v11"
                if !ciphertext.len().is_multiple_of(16)
                    || ciphertext.len() < if version >= 24 { 48 } else { 16 } =>
            {
                Err(Error::Decryption)
            }
            b"v11" => self.decrypt_stored(keys, attempt),
            _ => Err(Error::UnsupportedEncryption),
        }
    }

    fn decrypt_stored(
        &mut self,
        keys: &mut impl Keys,
        attempt: impl Fn(&Key) -> Option<Zeroizing<String>>,
    ) -> Result<Zeroizing<String>, Error> {
        cancelled(self.cancel)?;
        let stored = self
            .stored
            .get_or_insert_with(|| match keys.passwords(self.keyring) {
                Ok(passwords) => passwords.iter().map(|p| derive(p)).collect(),
                Err(error) => {
                    self.lookup_error = Some(error);
                    Vec::new()
                }
            });
        cancelled(self.cancel)?;
        if let Some(value) = try_keys(stored, 0, &attempt).or_else(|| attempt(&derive(b""))) {
            return Ok(value);
        }
        while let Some(source) = self.next_source {
            cancelled(self.cancel)?;
            let Some(answer) = keys.deferred_passwords(self.keyring, source) else {
                self.next_source = None;
                break;
            };
            self.next_source = Some(source + 1);
            cancelled(self.cancel)?;
            match answer {
                Ok(passwords) => {
                    let first = stored.len();
                    stored.extend(passwords.iter().map(|p| derive(p)));
                    if let Some(value) = try_keys(stored, first, &attempt) {
                        return Ok(value);
                    }
                }
                Err(error) => {
                    self.lookup_error.get_or_insert(error);
                }
            }
        }
        Err(self.lookup_error.unwrap_or(if stored.is_empty() {
            Error::KeyMissing
        } else {
            Error::Decryption
        }))
    }
}

fn try_keys(
    keys: &mut [Key],
    first: usize,
    attempt: impl Fn(&Key) -> Option<Zeroizing<String>>,
) -> Option<Zeroizing<String>> {
    let (index, value) = keys[first..]
        .iter()
        .enumerate()
        .find_map(|(index, key)| attempt(key).map(|value| (first + index, value)))?;
    keys[..=index].rotate_right(1);
    Some(value)
}

fn open(key: &Key, ciphertext: &[u8], host: &str, version: i64) -> Option<Zeroizing<String>> {
    let cipher = cbc::Decryptor::<aes::Aes128>::new((&**key).into(), &IV.into());
    let mut plain = Zeroizing::new(ciphertext.to_vec());
    let decrypted = cipher.decrypt_padded::<Pkcs7>(&mut plain).ok()?;
    let payload = if version >= 24 {
        let (hash, payload) = decrypted.split_at_checked(32)?;
        if hash != Sha256::digest(host.as_bytes()).as_slice() {
            return None;
        }
        payload
    } else {
        decrypted
    };
    let value = std::str::from_utf8(payload).ok()?;
    Some(Zeroizing::new(value.to_owned()))
}

fn derive(password: &[u8]) -> Key {
    let mut key = Zeroizing::new([0; 16]);
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password, b"saltysalt", 1, &mut key[..]);
    key
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use aes::cipher::BlockModeEncrypt;

    /// Answers with fixed passwords and counts how often it was asked.
    struct Fixture(Vec<&'static [u8]>, usize);
    impl Keys for Fixture {
        fn passwords(&mut self, _: Keyring) -> Result<Vec<Zeroizing<Vec<u8>>>, Error> {
            self.1 += 1;
            Ok(self.0.iter().map(|p| Zeroizing::new(p.to_vec())).collect())
        }
    }

    pub(crate) fn encrypt(prefix: &[u8], password: &[u8], host: &str, version: i64) -> Vec<u8> {
        let mut payload = Vec::new();
        if version >= 24 {
            payload.extend_from_slice(&Sha256::digest(host.as_bytes()));
        }
        payload.extend_from_slice(b"fixture-cookie-value");
        let mut result = prefix.to_vec();
        result.extend(
            cbc::Encryptor::<aes::Aes128>::new(&(*derive(password)).into(), &IV.into())
                .encrypt_padded_vec::<Pkcs7>(&payload),
        );
        result
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    /// Values OpenSSL encrypted independently of this crate: the key from
    /// Python's PBKDF2-HMAC-SHA1 (`saltysalt`, one round, 16 bytes) and
    /// `openssl enc -aes-128-cbc` with Chromium's IV of sixteen spaces. They
    /// pin the cipher, padding and key derivation, which the round trips
    /// through `encrypt` below cannot, since they share them.
    #[test]
    fn decrypts_values_encrypted_outside_the_crate() {
        // The `v10` key Chromium derives from "peanuts" is well known.
        assert_eq!(
            &derive(b"peanuts")[..],
            hex("fd621fe5a2b402539dfa147ca9272778")
        );
        let v10_with_host_hash = [
            b"v10".to_vec(),
            hex(concat!(
                "59f2bdd15dd07447497282fada0e1feb",
                "f791a1cfea589774156a60a2dc399ec0",
                "b02919f3c7bd7badec8c5e4d85545feb",
                "badda999e07b782c1d7eb6cbc2e38249",
            )),
        ]
        .concat();
        let v11_legacy = [
            b"v11".to_vec(),
            hex("7cdcb4189028645cd4152871d348ac6d1bcd2cfe73aaa32882499974e671cec2"),
        ]
        .concat();
        assert_eq!(
            encrypt(b"v10", b"peanuts", ".example.test", 24),
            v10_with_host_hash
        );
        assert_eq!(
            encrypt(b"v11", b"fixture-keyring-password", "", 23),
            v11_legacy
        );
        let mut keys = Fixture(vec![b"fixture-keyring-password"], 0);
        let cancel = AtomicBool::new(false);
        let mut decryptor = Decryptor::new(Keyring::Chromium, &cancel);
        for (bytes, host, version) in [
            (&v10_with_host_hash, ".example.test", 24),
            (&v11_legacy, "anything", 23),
        ] {
            assert_eq!(
                decryptor
                    .decrypt(bytes, host, version, &mut keys)
                    .unwrap()
                    .as_str(),
                "fixture-cookie-value"
            );
        }
    }

    #[test]
    fn verifies_domain_binding_and_asks_the_keyring_once() {
        let mut keys = Fixture(vec![b"fixture-keyring-password"], 0);
        let cancel = AtomicBool::new(false);
        let mut decryptor = Decryptor::new(Keyring::Chromium, &cancel);
        for (prefix, password) in [
            (b"v10", &b"peanuts"[..]),
            (b"v11", b"fixture-keyring-password"),
            (b"v11", b"fixture-keyring-password"),
        ] {
            let bytes = encrypt(prefix, password, ".example.test", 24);
            let value = decryptor
                .decrypt(&bytes, ".example.test", 24, &mut keys)
                .unwrap();
            assert_eq!(value.as_str(), "fixture-cookie-value");
            assert_eq!(
                decryptor
                    .decrypt(&bytes, ".other.test", 24, &mut keys)
                    .err(),
                Some(Error::Decryption)
            );
        }
        assert_eq!(keys.1, 1);
        for unsupported in [&b"v12nonce-and-ciphertext"[..], b"v20x", b"v1"] {
            assert_eq!(
                decryptor
                    .decrypt(unsupported, "example.test", 24, &mut keys)
                    .err(),
                Some(if unsupported.len() < 3 {
                    Error::Decryption
                } else {
                    Error::UnsupportedEncryption
                })
            );
        }
    }

    /// Several keyring items can answer one name, such as a stale copy left
    /// by an earlier install. The one that verifies wins, wherever it is.
    #[test]
    fn tries_each_stored_key_and_the_empty_password() {
        let mut keys = Fixture(vec![b"stale", b"current"], 0);
        let cancel = AtomicBool::new(false);
        let mut decryptor = Decryptor::new(Keyring::Chrome, &cancel);
        for password in [&b"current"[..], b"current", b"", b"stale"] {
            let bytes = encrypt(b"v11", password, "example.test", 24);
            assert_eq!(
                decryptor
                    .decrypt(&bytes, "example.test", 24, &mut keys)
                    .unwrap()
                    .as_str(),
                "fixture-cookie-value"
            );
        }
        let empty_v10 = encrypt(b"v10", b"", "example.test", 24);
        assert!(
            decryptor
                .decrypt(&empty_v10, "example.test", 24, &mut keys)
                .is_ok()
        );
        let unknown = encrypt(b"v11", b"another", "example.test", 24);
        assert_eq!(
            decryptor
                .decrypt(&unknown, "example.test", 24, &mut keys)
                .err(),
            Some(Error::Decryption)
        );
        // A database from before version 24 has no host hash to check.
        let legacy = encrypt(b"v11", b"current", "example.test", 23);
        assert_eq!(
            decryptor
                .decrypt(&legacy, "anything", 23, &mut keys)
                .unwrap()
                .as_str(),
            "fixture-cookie-value"
        );
        assert_eq!(keys.1, 1);
    }

    #[test]
    fn a_missing_or_denied_key_is_a_keyring_error() {
        struct Denied;
        impl Keys for Denied {
            fn passwords(&mut self, _: Keyring) -> Result<Vec<Zeroizing<Vec<u8>>>, Error> {
                Err(Error::KeyringDenied)
            }
        }
        let cancel = AtomicBool::new(false);
        let bytes = encrypt(b"v11", b"secret", "example.test", 24);
        assert_eq!(
            Decryptor::new(Keyring::Brave, &cancel)
                .decrypt(&bytes, "example.test", 24, &mut Denied)
                .err(),
            Some(Error::KeyringDenied)
        );
        assert_eq!(
            Decryptor::new(Keyring::Brave, &cancel)
                .decrypt(&bytes, "example.test", 24, &mut Fixture(Vec::new(), 0))
                .err(),
            Some(Error::KeyMissing)
        );
    }

    #[test]
    fn malformed_v11_values_do_not_request_keys() {
        let mut keys = Fixture(Vec::new(), 0);
        let cancel = AtomicBool::new(false);
        let mut decryptor = Decryptor::new(Keyring::Chromium, &cancel);
        for length in [0, 15, 16, 32, 49] {
            let mut bytes = b"v11".to_vec();
            bytes.resize(3 + length, 0);
            assert_eq!(
                decryptor
                    .decrypt(&bytes, "example.test", 24, &mut keys)
                    .err(),
                Some(Error::Decryption)
            );
        }
        assert_eq!(keys.1, 0);
    }

    #[test]
    fn immediately_available_keys_and_empty_fallback_avoid_deferred_lookup() {
        struct Available;
        impl Keys for Available {
            fn passwords(&mut self, _: Keyring) -> Result<Vec<Zeroizing<Vec<u8>>>, Error> {
                Ok(vec![Zeroizing::new(b"available".to_vec())])
            }

            fn deferred_passwords(
                &mut self,
                _: Keyring,
                _: usize,
            ) -> Option<Result<Vec<Zeroizing<Vec<u8>>>, Error>> {
                panic!("deferred lookup after a password verified")
            }
        }
        let cancel = AtomicBool::new(false);
        let mut decryptor = Decryptor::new(Keyring::Chromium, &cancel);
        for password in [&b""[..], b"available"] {
            let bytes = encrypt(b"v11", password, "example.test", 24);
            assert!(
                decryptor
                    .decrypt(&bytes, "example.test", 24, &mut Available)
                    .is_ok()
            );
        }
    }
}
