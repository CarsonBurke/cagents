//! A provider can list a conversation long after its pane is gone. Keep a
//! terminal's account settings comparable without retaining their values.

use std::collections::BTreeMap;

use rusqlite::OptionalExtension;

use super::Registry;

pub(in crate::host) type TerminalAccount = BTreeMap<String, [u8; 32]>;

impl Registry {
    pub(in crate::host) fn terminal_account(
        &self,
        conversation: &[u8; 32],
    ) -> Result<Option<TerminalAccount>, String> {
        let row: Option<String> = self
            .db
            .prepare_cached("SELECT settings FROM terminal_conversations WHERE conversation = ?1")
            .and_then(|mut statement| statement.query_row([conversation], |row| row.get(0)))
            .optional()
            .map_err(|error| error.to_string())?;
        row.map(|settings| {
            serde_json::from_str(&settings)
                .map_err(|_| "Invalid terminal account record".to_owned())
        })
        .transpose()
    }

    pub(in crate::host) fn record_terminal_account(
        &self,
        conversation: &[u8; 32],
        account: &TerminalAccount,
        replace: bool,
    ) -> Result<bool, String> {
        let settings = serde_json::to_string(account).map_err(|error| error.to_string())?;
        self.db
            .prepare_cached(
                "INSERT INTO terminal_conversations (conversation, settings) VALUES (?1, ?2)
                 ON CONFLICT (conversation) DO UPDATE SET settings = excluded.settings
                 WHERE ?3 OR settings = excluded.settings",
            )
            .and_then(|mut statement| {
                statement.execute(rusqlite::params![conversation, settings, replace])
            })
            .map(|changed| changed == 1)
            .map_err(|error| error.to_string())
    }

    pub(in crate::host) fn forget_terminal_account(
        &self,
        conversation: &[u8; 32],
    ) -> Result<(), String> {
        self.db
            .prepare_cached("DELETE FROM terminal_conversations WHERE conversation = ?1")
            .and_then(|mut statement| statement.execute([conversation]))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}
