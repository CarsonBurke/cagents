//! When a page may ask to read the system clipboard with
//! `navigator.clipboard.read` or `readText`.
//!
//! The page's own script checks what it can see, as Chromium does: the
//! document has focus, the permissions policy lets it read, and the person
//! has just clicked or typed in it. Those checks run in the page's renderer,
//! so they hold against the page's scripts but not against a compromised
//! renderer. The browser process then decides again from what it knows
//! itself, here, before the UI asks the person. Only the person's answer
//! lets the page have the text.

use std::time::Duration;

/// How long after the person's last click or key in a pane its page may ask
/// to read the clipboard: Chromium's own transient activation lasts as long.
pub const GESTURE: Duration = Duration::from_secs(5);

/// How long after a press in a pane it may write the clipboard, or ask to
/// read it, while the UI's focus is on its way to the pane.
pub const PRESS_FOCUSES: Duration = Duration::from_secs(1);

/// What the browser process knows of a pane and frame asking to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asker {
    /// The UI says the pane has focus.
    pub pane_focused: bool,
    /// How long ago the person last pressed a button or key in the pane,
    /// if they have since it last lost focus.
    pub since_press: Option<Duration>,
    /// The asking frame is the one with the page's focus.
    pub frame_focused: bool,
    /// The pane runs in an agent's profile.
    pub agent_profile: bool,
    /// An agent drives the pane now.
    pub driven: bool,
    /// The pane already waits for the person's answer to an earlier read.
    pub waiting: bool,
}

/// Why a read is refused without asking the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The pane is an agent's, or an agent drives it: the person's clipboard
    /// is no agent's to read.
    Agent,
    /// The pane doesn't have the person's focus.
    Unfocused,
    /// The person hasn't clicked or typed in the pane lately.
    NoGesture,
    /// A frame other than the focused one asked.
    Background,
    /// The page asked again before the person answered.
    Waiting,
    /// The frame's address has no web origin the person could be asked
    /// about, such as `about:blank` or `data:`.
    NoOrigin,
}

impl Refusal {
    /// The refusal as the host's log says it.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Agent => "the pane is an agent's",
            Self::Unfocused => "the pane doesn't have focus",
            Self::NoGesture => "nobody clicked or typed in the pane",
            Self::Background => "the frame doesn't have the page's focus",
            Self::Waiting => "an earlier read waits for an answer",
            Self::NoOrigin => "the frame's address has no web origin",
        }
    }
}

/// Whether `asker` may have the person asked whether it can read the
/// clipboard.
pub fn admit(asker: Asker) -> Result<(), Refusal> {
    if asker.agent_profile || asker.driven {
        return Err(Refusal::Agent);
    }
    let pressed_within = |limit| asker.since_press.is_some_and(|since| since < limit);
    if !asker.pane_focused && !pressed_within(PRESS_FOCUSES) {
        return Err(Refusal::Unfocused);
    }
    if !pressed_within(GESTURE) {
        return Err(Refusal::NoGesture);
    }
    if !asker.frame_focused {
        return Err(Refusal::Background);
    }
    if asker.waiting {
        return Err(Refusal::Waiting);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A focused person's pane whose focused frame asks just after a click.
    fn clicked() -> Asker {
        Asker {
            pane_focused: true,
            since_press: Some(Duration::from_millis(200)),
            frame_focused: true,
            agent_profile: false,
            driven: false,
            waiting: false,
        }
    }

    #[test]
    fn a_focused_frame_just_clicked_may_ask() {
        assert_eq!(admit(clicked()), Ok(()));
        // The click reached the page before the UI said the pane has focus.
        let unfocused = Asker {
            pane_focused: false,
            ..clicked()
        };
        assert_eq!(admit(unfocused), Ok(()));
    }

    #[test]
    fn an_agents_pane_never_asks() {
        for asker in [
            Asker {
                agent_profile: true,
                ..clicked()
            },
            Asker {
                driven: true,
                ..clicked()
            },
        ] {
            assert_eq!(admit(asker), Err(Refusal::Agent));
        }
    }

    #[test]
    fn a_pane_without_focus_never_asks() {
        // Focus went elsewhere a while ago, and the last press with it.
        let gone = Asker {
            pane_focused: false,
            since_press: None,
            ..clicked()
        };
        assert_eq!(admit(gone), Err(Refusal::Unfocused));
        let stale_press = Asker {
            pane_focused: false,
            since_press: Some(Duration::from_secs(2)),
            ..clicked()
        };
        assert_eq!(admit(stale_press), Err(Refusal::Unfocused));
    }

    #[test]
    fn a_read_needs_a_recent_click_or_key() {
        for since_press in [None, Some(GESTURE), Some(Duration::from_secs(60))] {
            let asker = Asker {
                since_press,
                ..clicked()
            };
            assert_eq!(admit(asker), Err(Refusal::NoGesture), "{since_press:?}");
        }
        let late = Asker {
            since_press: Some(GESTURE - Duration::from_millis(1)),
            ..clicked()
        };
        assert_eq!(admit(late), Ok(()));
    }

    #[test]
    fn a_background_frame_never_asks() {
        let background = Asker {
            frame_focused: false,
            ..clicked()
        };
        assert_eq!(admit(background), Err(Refusal::Background));
    }

    #[test]
    fn a_page_asks_once_at_a_time() {
        let again = Asker {
            waiting: true,
            ..clicked()
        };
        assert_eq!(admit(again), Err(Refusal::Waiting));
    }
}
