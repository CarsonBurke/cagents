//! The replacement daemon's custody of a staged installation.
use super::*;

/// Owned by the exact standby before it accepts the source's terminal lease.
pub struct LocalPublication {
    switch: crate::install_guard::CurrentExchange,
    candidate: InstallLayout,
    stamp: installed::Stamp,
}

impl LocalPublication {
    pub(crate) fn prepare(expected: &Path) -> Result<Self, UpdateError> {
        let candidate = locate(&crate::process::current_executable()?)?;
        if candidate.version != crate::version() {
            return Err(invalid("The standby's staged source no longer matches"));
        }
        #[cfg(target_os = "linux")]
        let switch = {
            let selection = installed::Selection::capture(&candidate)?;
            if selection.previous_link() != Some(expected) {
                return Err(invalid("The standby's staged source no longer matches"));
            }
            selection
                .prepare(&candidate)?
                .ok_or_else(|| invalid("The standby's local build is already selected"))?
        };
        #[cfg(target_os = "macos")]
        let switch = {
            if served_version_root(&candidate)? == candidate.version_root {
                return Err(invalid("The standby's build is already selected"));
            }
            crate::install_guard::CurrentExchange::prepare(
                &candidate.prefix,
                candidate.link()?,
                expected,
            )?
        };
        let stamp = installed::stamp(&candidate.version_root)?;
        Ok(Self {
            switch,
            candidate,
            stamp,
        })
    }

    fn verify(&self) -> Result<(), UpdateError> {
        if installed::stamp(&self.candidate.version_root)? != self.stamp {
            return Err(invalid("The replacement build changed after it was parked"));
        }
        Ok(())
    }

    /// Publish the selection before reporting readiness. The desktop cache
    /// refresh belongs outside the host lock and the listener loop.
    #[cfg(target_os = "linux")]
    pub fn publish(self) -> Result<Option<impl FnOnce() + Send>, UpdateError> {
        self.verify()?;
        let selected = installed::publish_selection(Some(self.switch), &self.candidate)?;
        Ok(selected
            .then_some(move || installed::refresh_selected_editor_mime_database(&self.candidate)))
    }

    #[cfg(target_os = "macos")]
    pub fn publish(self) -> Result<(), UpdateError> {
        self.verify()?;
        installed::complete_selection(Some(self.switch), &self.candidate)
    }
}
