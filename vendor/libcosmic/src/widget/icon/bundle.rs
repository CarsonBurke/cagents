// Copyright 2025 System76 <info@system76.com>
// SPDX-License-Identifier: MPL-2.0

//! Embedded icons: every COSMIC icon on platforms without icon themes, and on
//! the others the ones these widgets draw themselves, which a desktop need not
//! have installed.

/// The icons these widgets name, each with its folder in `cosmic-icons`.
#[cfg(all(unix, not(target_os = "macos")))]
macro_rules! own_icons {
    ($($name:literal => $folder:literal),+ $(,)?) => {
        fn bytes(icon_name: &str) -> Option<&'static [u8]> {
            match icon_name {
                $($name => Some(include_bytes!(concat!(
                    "../../../cosmic-icons/", $folder, "/", $name, ".svg"
                )).as_slice()),)+
                _ => None,
            }
        }
    };
}

#[cfg(all(unix, not(target_os = "macos")))]
own_icons! {
    "application-x-executable-symbolic" => "freedesktop/scalable/mimetypes",
    "document-properties-symbolic" => "freedesktop/scalable/actions",
    "edit-clear-symbolic" => "freedesktop/scalable/actions",
    "edit-copy-symbolic" => "freedesktop/scalable/actions",
    "edit-symbolic" => "extra/scalable/actions",
    "go-next-symbolic" => "freedesktop/scalable/actions",
    "go-previous-symbolic" => "freedesktop/scalable/actions",
    "image-red-eye-symbolic" => "extra/scalable/actions",
    "list-add-symbolic" => "freedesktop/scalable/actions",
    "list-remove-symbolic" => "freedesktop/scalable/actions",
    "navbar-closed-symbolic" => "extra/scalable/actions",
    "navbar-open-symbolic" => "extra/scalable/actions",
    "object-select-symbolic" => "extra/scalable/actions",
    "open-menu-symbolic" => "extra/scalable/actions",
    "pan-down-symbolic" => "extra/scalable/actions",
    "pan-end-symbolic" => "extra/scalable/actions",
    "pan-up-symbolic" => "extra/scalable/actions",
    "printer-symbolic" => "freedesktop/scalable/devices",
    "system-lock-screen-symbolic" => "freedesktop/scalable/actions",
    "system-search-symbolic" => "freedesktop/scalable/actions",
    "window-close-symbolic" => "freedesktop/scalable/actions",
    "window-maximize-symbolic" => "extra/scalable/actions",
    "window-minimize-symbolic" => "extra/scalable/actions",
    "window-restore-symbolic" => "extra/scalable/actions",
}

#[cfg(any(not(unix), target_os = "macos"))]
fn bytes(icon_name: &str) -> Option<&'static [u8]> {
    ICONS.get(icon_name).copied()
}

/// Whether `icon_name` is embedded.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn has(icon_name: &str) -> bool {
    bytes(icon_name).is_some()
}

/// What draws in place of an icon found nowhere.
pub fn stand_in() -> super::Handle {
    super::Handle {
        symbolic: true,
        data: get("application-x-executable-symbolic").expect("the stand-in is embedded"),
    }
}

/// Get an embedded icon.
pub fn get(icon_name: &str) -> Option<super::Data> {
    bytes(icon_name)
        .map(|bytes| super::Data::Svg(crate::iced::widget::svg::Handle::from_memory(bytes)))
}

#[cfg(any(not(unix), target_os = "macos"))]
include!(concat!(env!("OUT_DIR"), "/bundled_icons.rs"));
