//! The open form, as the window's next process shows it again.

use super::*;

/// It has no `Debug`, as the address on a private server can say more than a
/// log should.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptClone {
    address: String,
    parent: PathBuf,
}

impl Cagents {
    /// The open form, for the window's next process. An address that may hold
    /// a password isn't put on disk.
    pub(in crate::app) fn kept_clone(&self) -> Option<KeptClone> {
        let form = self.start_ui.clone.as_ref()?;
        // JSON names no other path.
        form.parent.to_str()?;
        let address = &form.address.0;
        Some(KeptClone {
            address: if clone_recipe::may_hold_secret(address) {
                String::new()
            } else {
                address.clone()
            },
            parent: form.parent.clone(),
        })
    }

    pub(in crate::app) fn reopen_clone(&mut self, kept: KeptClone) {
        // The folder it offers, and the picker, are this computer's.
        if crate::device::is_remote() || kept.parent.as_os_str().is_empty() {
            return;
        }
        self.start_ui.clone = Some(Form {
            address: Typed(kept.address),
            parent: kept.parent,
            error: None,
        });
    }
}
