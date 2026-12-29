//! The linked computers whose bots answer the permission prompts of the
//! computer a window works with.

use super::*;
use cagents::{
    automations::prompts::remote::{Answerer, Answering},
    hidden_text::shown_line,
};

/// What is known of them.
#[derive(Default)]
pub enum Answerers<'a> {
    /// Nothing to say: they weren't read yet, or its cagents has none.
    #[default]
    Unsaid,
    /// They couldn't be read.
    Unread,
    Known(Vec<(&'a Answerer, Answers)>),
}

/// How one of them stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answers {
    /// It may answer. `waits` while another change does.
    Yes { waits: bool },
    /// The person stopped it, since the page was opened.
    Stopped,
    /// It still may, as stopping it failed.
    NotStopped,
}

/// The group that lists them, if there is anything to say. `device` is the one
/// the window works with, unless that is this computer.
pub(super) fn group<'a>(
    answerers: &Answerers<'a>,
    device: Option<&str>,
) -> Option<Group<'a, Action>> {
    let rows = match answerers {
        Answerers::Unsaid => return None,
        Answerers::Known(known) if known.is_empty() => return None,
        Answerers::Known(known) => known
            .iter()
            .map(|(answerer, answers)| row(answerer, *answers, device))
            .collect(),
        Answerers::Unread => vec![setting_field(
            "Couldn’t read which computers these are",
            "",
            ui_controls::button::secondary("Try again")
                .on_press(Action::Answerers(Answering::Read))
                .into(),
        )],
    };
    Some(
        settings_group("Computers that answer permission prompts", "", rows).keywords(
            "linked devices computers bots automations permission reviewer approve allow deny stop",
        ),
    )
}

fn row<'a>(answerer: &Answerer, answers: Answers, device: Option<&str>) -> Setting<'a, Action> {
    let computer = shown_line(&answerer.computer).into_owned();
    let stopped = answers == Answers::Stopped;
    let detail = if stopped {
        let here = device.unwrap_or("this computer");
        format!("To let it answer again, choose {here} for the bot on {computer}.")
    } else {
        let bots = answerer.automations.iter().map(|bot| shown_line(bot));
        bots.collect::<Vec<_>>().join(", ")
    };
    let word = if stopped { "Stopped" } else { "Stop" };
    let can = matches!(answers, Answers::Yes { waits: false } | Answers::NotStopped);
    let peer = answerer.peer;
    // The keyboard stays on it as the computer is stopped.
    let stop = ui_controls::button::secondary(word)
        .id(widget::Id::new(format!("settings.answerers.{peer}")))
        .name(format!("{word} {computer}"))
        .on_press_maybe(can.then_some(Action::Answerers(Answering::Stop { peer })))
        .focus_stop(true);
    setting_field(computer, detail, stop.into())
        .error((answers == Answers::NotStopped).then_some("Couldn’t stop it. It can still answer."))
}
