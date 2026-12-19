//! Desktop cursor-blink and reduced-motion preferences, read from the XDG settings portal.
//!
//! The GNOME and GTK portal backends serve GSettings, and COSMIC's portal
//! configuration falls back to GTK's for settings, so on those desktops the
//! blink and animation flags arrive under `org.gnome.desktop.interface` (and
//! reduced motion also under `org.freedesktop.appearance`): whether the cursor
//! blinks at all, the length of one on-and-off cycle, how long after the last
//! input it keeps blinking, and whether animations / reduced motion are set.
//! Without a portal or those keys, cursors keep the shared default and
//! animations stay enabled. macOS has no settings portal, so it keeps the
//! shared defaults too.

/// Desktop settings that affect widget timers and motion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Preferences {
    /// The desktop's text-cursor blink, or `None` when none was stated.
    pub blink: Option<cosmic::iced::advanced::text::Blink>,
    /// Whether the desktop prefers reduced motion or disables animations.
    pub reduced_motion: bool,
}

#[cfg(target_os = "linux")]
pub use portal::stream;

/// macOS states no XDG portal settings this reads, so widgets keep defaults.
#[cfg(target_os = "macos")]
pub fn stream() -> impl cosmic::iced::futures::Stream<Item = Preferences> {
    cosmic::iced::futures::stream::empty()
}

#[cfg(target_os = "linux")]
mod portal {
    use super::Preferences;
    use ashpd::{desktop::settings::Settings, zvariant::Value};
    use cosmic::iced::{
        advanced::text::Blink,
        futures::{SinkExt, Stream, StreamExt},
    };
    use std::time::Duration;

    const INTERFACE_NAMESPACE: &str = "org.gnome.desktop.interface";
    const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
    const ENABLED: &str = "cursor-blink";
    const CYCLE: &str = "cursor-blink-time";
    const TIMEOUT: &str = "cursor-blink-timeout";
    const ENABLE_ANIMATIONS: &str = "enable-animations";
    const REDUCED_MOTION: &str = "reduced-motion";

    /// The blink and motion keys the desktop has stated so far.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Keys {
        enabled: Option<bool>,
        cycle_ms: Option<i64>,
        timeout_s: Option<i64>,
        enable_animations: Option<bool>,
        reduced_motion: Option<i64>,
    }

    impl Keys {
        /// Records one setting, returning whether it was a tracked key.
        fn apply(&mut self, namespace: &str, key: &str, value: &Value<'_>) -> bool {
            match (namespace, key) {
                (INTERFACE_NAMESPACE, ENABLED) => self.enabled = boolean(value),
                (INTERFACE_NAMESPACE, CYCLE) => self.cycle_ms = integer(value),
                (INTERFACE_NAMESPACE, TIMEOUT) => self.timeout_s = integer(value),
                (INTERFACE_NAMESPACE, ENABLE_ANIMATIONS) => {
                    self.enable_animations = boolean(value);
                }
                (APPEARANCE_NAMESPACE, REDUCED_MOTION) => {
                    self.reduced_motion = integer(value);
                }
                _ => return false,
            }
            true
        }

        /// The blink these keys describe, or `None` when the desktop stated none
        /// of them. A missing key keeps its part of [`Blink::DEFAULT`].
        fn blink(&self) -> Option<Blink> {
            if self.enabled.is_none() && self.cycle_ms.is_none() && self.timeout_s.is_none() {
                return None;
            }
            if self.enabled == Some(false) {
                return Some(Blink::STEADY);
            }
            // GSettings bounds the cycle to 100-2500 ms and the timeout to at
            // least a second; a portal serving something else is held to that.
            // The cycle is one lit phase and one dark one.
            let interval = self.cycle_ms.map_or(Blink::DEFAULT.interval, |cycle| {
                Duration::from_millis(cycle.clamp(100, 2500).unsigned_abs() / 2)
            });
            let timeout = self.timeout_s.map_or(Blink::DEFAULT.timeout, |seconds| {
                Duration::from_secs(seconds.clamp(1, i64::from(i32::MAX)).unsigned_abs())
            });
            Some(Blink { interval, timeout })
        }

        fn reduced_motion(&self) -> bool {
            self.reduced_motion == Some(1) || self.enable_animations == Some(false)
        }

        fn preferences(&self) -> Preferences {
            Preferences {
                blink: self.blink(),
                reduced_motion: self.reduced_motion(),
            }
        }
    }

    fn unwrapped<'v>(value: &'v Value<'v>) -> &'v Value<'v> {
        match value {
            Value::Value(inner) => unwrapped(inner),
            value => value,
        }
    }

    fn boolean(value: &Value<'_>) -> Option<bool> {
        match unwrapped(value) {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn integer(value: &Value<'_>) -> Option<i64> {
        match *unwrapped(value) {
            Value::I32(value) => Some(value.into()),
            Value::U32(value) => Some(value.into()),
            Value::I64(value) => Some(value),
            Value::U64(value) => i64::try_from(value).ok(),
            Value::I16(value) => Some(value.into()),
            Value::U16(value) => Some(value.into()),
            _ => None,
        }
    }

    /// The desktop's preferences once at start, when any differ from defaults,
    /// then again each time they change. Without a session bus it ends at once;
    /// with a bus but no settings portal, the read fails and no change ever
    /// arrives, so widgets keep defaults.
    pub fn stream() -> impl Stream<Item = Preferences> {
        cosmic::iced::stream::channel(1, async |mut output| {
            let settings = match Settings::new().await {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::debug!(%error, "no session bus; widgets keep default blink and motion");
                    return;
                }
            };
            // Listen before reading, so a change between the two is not lost.
            let changes = settings.receive_setting_changed().await;
            let mut keys = Keys::default();
            match settings
                .read_all(&[INTERFACE_NAMESPACE, APPEARANCE_NAMESPACE])
                .await
            {
                Ok(namespaces) => {
                    for namespace in [INTERFACE_NAMESPACE, APPEARANCE_NAMESPACE] {
                        for (key, value) in namespaces.get(namespace).into_iter().flatten() {
                            keys.apply(namespace, key, value);
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "no settings portal answered; widgets keep default blink and motion");
                }
            }
            let mut sent = keys.preferences();
            if sent != Preferences::default() && output.send(sent).await.is_err() {
                return;
            }
            let Ok(mut changes) = changes else {
                return;
            };
            while let Some(setting) = changes.next().await {
                if !keys.apply(setting.namespace(), setting.key(), setting.value()) {
                    continue;
                }
                let prefs = keys.preferences();
                if prefs != sent {
                    sent = prefs;
                    if output.send(prefs).await.is_err() {
                        return;
                    }
                }
            }
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn keys(settings: &[(&str, Value<'static>)]) -> Keys {
            let mut keys = Keys::default();
            for (key, value) in settings {
                keys.apply(INTERFACE_NAMESPACE, key, value);
            }
            keys
        }

        #[test]
        fn a_desktop_that_states_nothing_leaves_the_default() {
            assert_eq!(keys(&[]).blink(), None);
            assert!(!keys(&[]).reduced_motion());
            assert_eq!(keys(&[("gtk-theme", Value::from("Adwaita"))]).blink(), None);
        }

        #[test]
        fn blinking_turned_off_holds_every_cursor_steady() {
            let blink = keys(&[(ENABLED, Value::from(false)), (CYCLE, Value::from(1200))]).blink();
            assert_eq!(blink, Some(Blink::STEADY));
        }

        #[test]
        fn the_cycle_and_timeout_set_the_phase_and_the_rest() {
            let blink = keys(&[
                (ENABLED, Value::from(true)),
                (CYCLE, Value::from(1200)),
                (TIMEOUT, Value::from(4)),
            ])
            .blink();
            assert_eq!(
                blink,
                Some(Blink {
                    interval: Duration::from_millis(600),
                    timeout: Duration::from_secs(4),
                })
            );
        }

        #[test]
        fn a_missing_key_keeps_its_default_and_strays_are_bounded() {
            let blink = keys(&[(CYCLE, Value::from(5))]).blink().unwrap();
            assert_eq!(blink.interval, Duration::from_millis(50));
            assert_eq!(blink.timeout, Blink::DEFAULT.timeout);
            let blink = keys(&[(TIMEOUT, Value::from(0))]).blink().unwrap();
            assert_eq!(blink.interval, Blink::DEFAULT.interval);
            assert_eq!(blink.timeout, Duration::from_secs(1));
        }

        #[test]
        fn values_wrapped_in_a_variant_are_read() {
            let wrapped = Value::Value(Box::new(Value::from(false)));
            assert_eq!(keys(&[(ENABLED, wrapped)]).blink(), Some(Blink::STEADY));
        }

        #[test]
        fn disabled_animations_or_portal_reduced_motion_enables_reduced_motion() {
            let mut state = Keys::default();
            assert!(!state.reduced_motion());
            state.apply(INTERFACE_NAMESPACE, ENABLE_ANIMATIONS, &Value::from(false));
            assert!(state.reduced_motion());
            assert_eq!(state.blink(), None);

            state.apply(INTERFACE_NAMESPACE, ENABLE_ANIMATIONS, &Value::from(true));
            assert!(!state.reduced_motion());

            state.apply(APPEARANCE_NAMESPACE, REDUCED_MOTION, &Value::from(1u32));
            assert!(state.reduced_motion());

            state.apply(APPEARANCE_NAMESPACE, REDUCED_MOTION, &Value::from(0u32));
            assert!(!state.reduced_motion());
        }
    }
}
