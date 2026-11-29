use std::{borrow::Cow, sync::LazyLock};

/// A native evidence task supplies the same private key to each of its windows
/// and revisions, so an alias can be compared across captures.
#[derive(Clone, Copy, Default)]
pub(super) enum AddressDisplay {
    #[default]
    Original,
    Aliased([u8; blake3::KEY_LEN]),
    Hidden,
}

impl AddressDisplay {
    pub(super) fn installation() -> Self {
        match std::env::var("CAGENTS_EVIDENCE_ACCOUNT_KEY") {
            Ok(key) => match blake3::Hash::from_hex(key) {
                Ok(key) => Self::Aliased(*key.as_bytes()),
                Err(_) => Self::Hidden,
            },
            Err(std::env::VarError::NotPresent)
                if std::env::var_os("CAGENTS_EVIDENCE_FIXTURE").is_none() =>
            {
                Self::Original
            }
            Err(std::env::VarError::NotPresent) => Self::Hidden,
            Err(std::env::VarError::NotUnicode(_)) => Self::Hidden,
        }
    }

    pub(super) fn address(self, value: &str) -> Cow<'_, str> {
        let key = match self {
            Self::Original => return Cow::Borrowed(value),
            Self::Aliased(key) => Some(key),
            Self::Hidden => None,
        };
        let normalized = value.trim();
        let Some((local, domain)) = normalized.rsplit_once('@') else {
            return Cow::Borrowed(value);
        };
        if local.is_empty() || domain.is_empty() || domain.contains(char::is_whitespace) {
            return self.text(value);
        }
        let suffix = domain
            .trim_end_matches('.')
            .rsplit('.')
            .next()
            .unwrap_or_default();
        // Keep the reserved domains accepted by scripts/pr-screenshots.
        if ["test", "invalid", "example", "localhost"]
            .iter()
            .any(|reserved| suffix.eq_ignore_ascii_case(reserved))
        {
            return Cow::Borrowed(value);
        }
        let Some(key) = key else {
            return Cow::Borrowed("Account identity hidden");
        };
        let normalized = normalized.trim_end_matches('.').to_ascii_lowercase();
        let digest = blake3::keyed_hash(&key, normalized.as_bytes()).to_hex();
        Cow::Owned(format!("Account {}", &digest[..10]))
    }

    /// Account labels, organization names and paths may contain an address
    /// alongside other text. Preserve the surrounding text in evidence.
    pub(super) fn text(self, value: &str) -> Cow<'_, str> {
        if matches!(self, Self::Original) || !value.contains('@') {
            return Cow::Borrowed(value);
        }
        static EMAIL: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"[\p{L}\p{N}\p{M}._%+-][\p{L}\p{N}\p{M}._%+!#$&'*=?^`{|}~-]*@[\p{L}\p{N}-]+(?:\.[\p{L}\p{N}-]+)*")
                .expect("account address pattern")
        });
        let mut redacted = String::new();
        let mut start = 0;
        for found in EMAIL.find_iter(value) {
            let alias = self.address(found.as_str());
            if alias == found.as_str() {
                continue;
            }
            redacted.push_str(&value[start..found.start()]);
            redacted.push_str(&alias);
            start = found.end();
        }
        if start == 0 {
            return Cow::Borrowed(value);
        }
        redacted.push_str(&value[start..]);
        Cow::Owned(redacted)
    }
}
