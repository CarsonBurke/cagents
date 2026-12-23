//! Fixed executable names within an already selected matched installation.
//! This module looks only inside that installation: it never searches
//! PATH/current directory or guesses a different installation when a
//! companion is missing.
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Product {
    Cli,
    Ui,
    Daemon,
    Editor,
    /// The dictation helper the UI starts while someone dictates.
    Dictate,
    /// The tunnel to other computers that SSH and the CLI start.
    Link,
    /// The CEF browser host the UI starts for its CEF browser panes. An
    /// installation keeps it in [`BROWSER_DIRECTORY`] with the Chromium
    /// runtime it loads; a development build leaves it beside the others.
    Browser,
}

/// The directory beside the matched executables that holds the CEF browser
/// host and its runtime: `bin/browser/` in the portable archive and
/// `/usr/libexec/cagents/browser/` in the Debian package. It keeps libcef,
/// its paks and its locales out of the directory of commands.
pub const BROWSER_DIRECTORY: &str = "browser";
impl Product {
    pub fn file_name(self) -> OsString {
        self.file_name_with_suffix(std::env::consts::EXE_SUFFIX)
    }
    fn file_name_with_suffix(self, suffix: &str) -> OsString {
        let mut name = OsString::from(match self {
            Self::Cli => "cagents",
            Self::Ui => "cagents-ui",
            Self::Daemon => "cagentsd",
            Self::Editor => "ceditor",
            Self::Dictate => "cagents-dictate",
            Self::Link => "cagents-link",
            Self::Browser => "cagents-browser",
        });
        name.push(suffix);
        name
    }
    /// Resolve only beside the supplied absolute executable, preserving its
    /// installation even when a staged update changes another directory.
    /// The browser host is looked for in that directory's
    /// [`BROWSER_DIRECTORY`] first, where an installation puts it, and then
    /// beside the executable, where a development build leaves it.
    pub fn beside(self, executable: &Path) -> io::Result<PathBuf> {
        if !executable.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the selected executable path must be absolute",
            ));
        }
        let directory = executable
            .parent()
            .filter(|_| executable.file_name().is_some())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "the selected executable has no parent directory",
                )
            })?;
        if self == Self::Browser {
            let installed = directory.join(BROWSER_DIRECTORY).join(self.file_name());
            if fs::symlink_metadata(&installed).is_ok() {
                return Ok(installed);
            }
        }
        Ok(directory.join(self.file_name()))
    }
    pub fn beside_current(self) -> io::Result<PathBuf> {
        self.beside(&crate::process::current_executable()?)
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    #[test]
    fn fixed_names_apply_the_suffix_once() {
        for (product, stem) in [
            (Product::Cli, "cagents"),
            (Product::Ui, "cagents-ui"),
            (Product::Daemon, "cagentsd"),
            (Product::Editor, "ceditor"),
            (Product::Dictate, "cagents-dictate"),
            (Product::Link, "cagents-link"),
            (Product::Browser, "cagents-browser"),
        ] {
            assert_eq!(product.file_name_with_suffix(""), OsString::from(stem));
            assert_eq!(
                product.file_name_with_suffix(".exe"),
                OsString::from(format!("{stem}.exe"))
            );
            assert_eq!(
                product.file_name(),
                OsString::from(format!("{stem}{}", std::env::consts::EXE_SUFFIX))
            );
        }
    }
    #[test]
    fn lookup_stays_with_the_selected_installation_and_does_not_search() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("versions/old/bin");
        let staged = root.path().join("versions/staged/bin");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(
            staged.join(Product::Ui.file_name()),
            b"different installation",
        )
        .unwrap();
        let old_cli = old.join(Product::Cli.file_name());
        // Even a missing old companion must not silently select the staged UI.
        assert_eq!(
            Product::Ui.beside(&old_cli).unwrap(),
            old.join(Product::Ui.file_name())
        );
        assert!(!Product::Ui.beside(&old_cli).unwrap().exists());
        assert!(Product::Ui.beside(Path::new("relative/cagents")).is_err());
        assert!(
            Product::Ui
                .beside(Path::new(std::path::MAIN_SEPARATOR_STR))
                .is_err()
        );
    }
    #[test]
    fn the_browser_host_is_found_in_its_runtime_directory_first() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(bin.join(BROWSER_DIRECTORY)).unwrap();
        let ui = bin.join(Product::Ui.file_name());
        // A development build leaves the host beside the UI.
        assert_eq!(
            Product::Browser.beside(&ui).unwrap(),
            bin.join(Product::Browser.file_name())
        );
        std::fs::write(bin.join(Product::Browser.file_name()), b"development host").unwrap();
        assert_eq!(
            Product::Browser.beside(&ui).unwrap(),
            bin.join(Product::Browser.file_name())
        );
        // An installation's host, with its runtime, wins over a stray one.
        let installed = bin
            .join(BROWSER_DIRECTORY)
            .join(Product::Browser.file_name());
        std::fs::write(&installed, b"installed host").unwrap();
        assert_eq!(Product::Browser.beside(&ui).unwrap(), installed);
        // Only the browser host lives there.
        std::fs::write(
            bin.join(BROWSER_DIRECTORY)
                .join(Product::Daemon.file_name()),
            b"not a companion",
        )
        .unwrap();
        assert_eq!(
            Product::Daemon.beside(&ui).unwrap(),
            bin.join(Product::Daemon.file_name())
        );
    }
    #[cfg(unix)]
    #[test]
    fn companion_paths_preserve_non_utf8_parent_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let parent = PathBuf::from(OsString::from_vec(b"/installed/\xff space".to_vec()));
        let path = Product::Daemon
            .beside(&parent.join(Product::Cli.file_name()))
            .unwrap();
        assert_eq!(
            path.parent().unwrap().as_os_str().as_bytes(),
            parent.as_os_str().as_bytes()
        );
        assert_eq!(path.file_name().unwrap(), Product::Daemon.file_name());
    }
}
