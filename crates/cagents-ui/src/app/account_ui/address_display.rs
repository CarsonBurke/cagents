use std::{borrow::Cow, sync::LazyLock};

static MAILBOX: LazyLock<regex::Regex> = LazyLock::new(|| mailbox_pattern("/"));
static MAILBOX_IN_PATH: LazyLock<regex::Regex> = LazyLock::new(|| mailbox_pattern(""));

fn mailbox_pattern(slash: &str) -> regex::Regex {
    // Match quoted local parts before bare ones so spaces, escaped quotes,
    // and internal @ signs are included in the same alias. Bare local parts
    // include ASCII mailbox punctuation and SMTPUTF8 characters.
    regex::Regex::new(&format!(
        r#"(?x)
        (?:
            "(?:[^"\\\r\n]|\\[^\r\n])*"
            | [a-zA-Z0-9.!$%&'*+=?^_{{|}}~{slash}\x23\x60[^\x00-\x7f\s\p{{Cc}}]-]+
        )
        @
        (?:
            [\p{{L}}\p{{N}}\p{{M}}-]+(?:\.[\p{{L}}\p{{N}}\p{{M}}-]+)*
            | \[[\x21-\x5a\x5e-\x7e]+\]
        )"#,
    ))
    .expect("account mailbox pattern")
}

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

    /// Account labels and organization names may contain an address
    /// alongside other text. Preserve the surrounding text in evidence.
    pub(super) fn text(self, value: &str) -> Cow<'_, str> {
        self.redact(value, &MAILBOX)
    }

    /// A slash in a provider home separates path components.
    pub(super) fn path(self, value: &str) -> Cow<'_, str> {
        self.redact(value, &MAILBOX_IN_PATH)
    }

    fn redact<'a>(self, value: &'a str, mailbox: &LazyLock<regex::Regex>) -> Cow<'a, str> {
        if matches!(self, Self::Original) || !value.contains('@') {
            return Cow::Borrowed(value);
        }
        let mut redacted = String::new();
        let mut start = 0;
        for found in mailbox.find_iter(value) {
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
