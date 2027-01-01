//! What sending a draft does, as every client of a conversation decides it.
//!
//! The desktop composer and the phone both send what a person wrote; the
//! person expects the same draft to do the same thing from either. A draft
//! that is one of the provider's commands as a whole runs it, `/compact`
//! compacts where the provider can, and every skill a message names goes out
//! the way the provider invokes it.

use super::{Attachment, Command, PromptMode, Skill, SkillReach, Snapshot};
use std::borrow::Cow;

/// The sigil every provider's commands are named with, and the one the
/// composer accepts for skills whatever the provider spells them with.
pub const COMMAND_SIGIL: char = '/';
/// Compaction, offered as a command wherever the provider can do it.
pub const COMPACT_COMMAND: &str = "compact";
/// The command a client answers with its own permission controls.
pub const PERMISSIONS_COMMAND: &str = "permissions";

/// `invocation` without the sigil it opens with, or `None` for one that is
/// not a sigil and a name, such as Codex's `[$name](path)` link.
pub fn bare(invocation: &str) -> Option<&str> {
    let sigil = invocation
        .chars()
        .next()
        .filter(|sigil| !sigil.is_alphanumeric() && *sigil != '[')?;
    Some(&invocation[sigil.len_utf8()..])
}

/// The sigil a skill's invocation opens with: `$` for Codex's `$name`, and
/// for its `[$name](path)`, which names one of two skills sharing a name.
pub fn sigil_of(invocation: &str) -> Option<char> {
    invocation
        .strip_prefix('[')
        .unwrap_or(invocation)
        .chars()
        .next()
        .filter(|sigil| !sigil.is_alphanumeric())
}

/// Whether `character` can be part of a skill's name where it is named in a
/// message: the punctuation Codex reads a `$name` mention with, which also
/// covers Claude's `plugin:skill` names, around letters and digits.
pub fn is_name_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '-' | ':')
}

/// A skill a message names.
#[derive(Debug)]
struct Named<'a> {
    /// The byte range of the word naming it.
    start: usize,
    end: usize,
    skill: &'a Skill,
    /// Whether the word spells the skill otherwise than the provider invokes
    /// it: the composer's `/name`, or the invocation in another case, which
    /// the provider would not find. It is sent in the provider's spelling.
    respelled: bool,
}

/// Whether a name ending where `rest` begins ends a word: a name running on
/// into a slash is a path segment, and one running into `.md` a file name.
fn ends_word(rest: &str) -> bool {
    let mut after = rest.chars();
    match after.next() {
        None => true,
        Some('.') => !after.next().is_some_and(char::is_alphanumeric),
        Some(next) => {
            next.is_whitespace() || matches!(next, ',' | ';' | '!' | '?' | ')' | ']' | '}' | '"')
        }
    }
}

/// Skills by the words that name them, each a sigil and a name.
///
/// A draft names few skills, so each word is looked up by walking the
/// catalog rather than by maps rebuilt on every frame the draft is read.
struct Names<'a> {
    skills: &'a [Skill],
}

impl<'a> Names<'a> {
    fn of(skills: &'a [Skill]) -> Self {
        Self { skills }
    }

    /// The one skill `name` after `sigil` names: the one spelled so exactly,
    /// or else the one spelled so in another case. A word two skills answer
    /// to names neither.
    ///
    /// A word without a lowercase letter is not taken for a name in another
    /// case: `$DEBUG` is a variable, not the `debug` skill shouted.
    fn get(&self, sigil: char, name: &str) -> Option<&'a Skill> {
        let exact = self.only(sigil, |spelling| spelling == name);
        if exact.is_some() || !name.chars().any(char::is_lowercase) {
            return exact.flatten();
        }
        fn folded(text: &str) -> impl Iterator<Item = char> + '_ {
            text.chars().flat_map(char::to_lowercase)
        }
        self.only(sigil, |spelling| folded(spelling).eq(folded(name)))
            .flatten()
    }

    /// Whether any skill answers to a word `matches`, and if so the one
    /// that alone does.
    fn only(&self, sigil: char, matches: impl Fn(&str) -> bool) -> Option<Option<&'a Skill>> {
        let mut answering = self.skills.iter().filter(|skill| {
            Self::spellings(skill).any(|(known, spelling)| known == sigil && matches(spelling))
        });
        let first = answering.next()?;
        Some(answering.next().is_none().then_some(first))
    }

    /// Every word naming `skill`: its invocation, and the composer's slash
    /// before its name or before its invocation's.
    fn spellings(skill: &Skill) -> impl Iterator<Item = (char, &str)> {
        let invoked = skill.invocation.chars().next().zip(bare(&skill.invocation));
        std::iter::once((COMMAND_SIGIL, skill.name.as_str()))
            .chain(
                skill
                    .invocation
                    .starts_with("[$")
                    .then_some(('$', skill.name.as_str())),
            )
            .chain(
                invoked
                    .into_iter()
                    .flat_map(|(sigil, bare)| [(sigil, bare), (COMMAND_SIGIL, bare)]),
            )
    }
}

/// Every skill `message` names, in order: a word that opens with a skill's
/// invocation, or with the composer's slash and a name only one skill has.
/// A word opens after whitespace, or an opening parenthesis or quote.
/// Nothing quoted as code names a skill.
fn named<'a>(message: &str, skills: &'a [Skill]) -> Vec<Named<'a>> {
    // A draft naming nothing costs no more than a look at its characters,
    // which it is on every frame.
    let mut openers = vec![COMMAND_SIGIL];
    for skill in skills {
        for opener in [skill.invocation.chars().next(), sigil_of(&skill.invocation)]
            .into_iter()
            .flatten()
        {
            if !openers.contains(&opener) {
                openers.push(opener);
            }
        }
    }
    if skills.is_empty() || !message.contains(openers.as_slice()) {
        return Vec::new();
    }
    let names = Names::of(skills);
    let links: Vec<&Skill> = skills
        .iter()
        .filter(|skill| bare(&skill.invocation).is_none())
        .collect();
    let mut named = Vec::new();
    let mut previous = None;
    // Every backtick opens or closes code, which a fence's three do once.
    let mut code = false;
    let mut resume = 0;
    for (index, character) in message.char_indices() {
        let opens_word = previous
            .is_none_or(|previous: char| previous.is_whitespace() || matches!(previous, '(' | '"'));
        previous = Some(character);
        if character == '`' {
            code = !code;
        }
        if index < resume || !opens_word || code || !openers.contains(&character) {
            continue;
        }
        let rest = &message[index..];
        // A link names its skill only as it is written, path and all.
        let linked = links.iter().find(|skill| {
            rest.starts_with(skill.invocation.as_str())
                && ends_word(&rest[skill.invocation.len()..])
        });
        let found = linked
            .map(|skill| (*skill, skill.invocation.len()))
            .or_else(|| {
                let after = &rest[character.len_utf8()..];
                let name = &after[..after
                    .find(|character: char| !is_name_character(character))
                    .unwrap_or(after.len())];
                let length = character.len_utf8() + name.len();
                (!name.is_empty() && ends_word(&rest[length..]))
                    .then(|| names.get(character, name))
                    .flatten()
                    .map(|skill| (skill, length))
            });
        if let Some((skill, length)) = found {
            resume = index + length;
            named.push(Named {
                start: index,
                end: resume,
                skill,
                respelled: rest[..length] != skill.invocation,
            });
        }
    }
    named
}

/// Whether `message` names any of `skills`, however it spells it.
pub fn names_skill(message: &str, skills: &[Skill]) -> bool {
    !named(message, skills).is_empty()
}

/// Whether `message` names the same skills, invoked the same way, among
/// `there` as among `here`.
pub fn same_skills(message: &str, here: &[Skill], there: &[Skill]) -> bool {
    let (here, there) = (named(message, here), named(message, there));
    here.len() == there.len()
        && here.iter().zip(&there).all(|(here, there)| {
            here.start == there.start
                && here.skill.name == there.skill.name
                && here.skill.invocation == there.skill.invocation
        })
}

/// The message with each skill it names spelled the way the provider
/// invokes it, wherever in the message it is named.
///
/// The slash is the composer's way to name a skill whatever the provider, so
/// a reader who types `/commits` to Codex, which acts on `$commits`, still
/// gets the skill, and one who types `$Commits` gets it too, where Codex
/// would look the name up exactly. A word is only rewritten when it names
/// one skill outright;
/// a path, a file name, a URL, a name the provider does not have or two
/// skills share, or anything quoted as code is left as written.
pub fn invocations<'a>(message: &'a str, skills: &[Skill]) -> Cow<'a, str> {
    let mut rewritten = String::new();
    let mut copied = 0;
    for named in named(message, skills) {
        if !named.respelled {
            continue;
        }
        rewritten.push_str(&message[copied..named.start]);
        rewritten.push_str(&named.skill.invocation);
        copied = named.end;
    }
    if copied == 0 {
        return Cow::Borrowed(message);
    }
    rewritten.push_str(&message[copied..]);
    Cow::Owned(rewritten)
}

/// `message` from its first word when that word names a skill, since a
/// provider loads a leading skill only from the message's first character,
/// and otherwise exactly as written, indentation and all.
pub fn from_leading_skill<'a>(message: &'a str, skills: &[Skill]) -> &'a str {
    let trimmed = message.trim_start();
    if trimmed.len() != message.len()
        && named(trimmed, skills)
            .first()
            .is_some_and(|named| named.start == 0)
    {
        trimmed
    } else {
        message
    }
}

/// The skills `message` names that the provider will not load with it, each
/// once, spelled as it will be sent: a provider that loads only a leading
/// skill or only the first leaves every other one to reach the agent as
/// words.
pub fn unloaded<'a>(message: &str, skills: &'a [Skill], reach: SkillReach) -> Vec<&'a str> {
    if reach == SkillReach::Anywhere || skills.is_empty() {
        return Vec::new();
    }
    // What loads is judged on the message as it is sent, which starts at its
    // first word.
    let message = message.trim_start();
    let named = named(message, skills);
    // At most one skill loads, and naming it again later does not make it
    // any less loaded.
    let loaded = match reach {
        SkillReach::Anywhere => named.first(),
        SkillReach::Leading => named.first().filter(|first| first.start == 0),
        SkillReach::First => first_loaded(message, &named),
    };
    let mut unloaded: Vec<&'a str> = Vec::new();
    for named in &named {
        let invocation = named.skill.invocation.as_str();
        if loaded.is_none_or(|loaded| !std::ptr::eq(loaded.skill, named.skill))
            && !unloaded.contains(&invocation)
        {
            unloaded.push(invocation);
        }
    }
    unloaded
}

/// The skill a provider that loads only the first one loads with `message`,
/// as oh-my-pi reads it: the first skill standing apart as a word between
/// whitespace, unless the message opens with a command that is not a skill,
/// or with a shell escape, which it runs instead of reading.
fn first_loaded<'m, 'a>(message: &str, named: &'m [Named<'a>]) -> Option<&'m Named<'a>> {
    let apart = |named: &&Named| {
        message[..named.start]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
            && message[named.end..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
    };
    if message.starts_with(COMMAND_SIGIL) {
        return named.first().filter(|first| first.start == 0).filter(apart);
    }
    if opens_shell_command(message) {
        return None;
    }
    named.iter().find(apart)
}

/// Whether oh-my-pi runs `message` as a shell command or as code rather than
/// reading it: one that opens with `!`, or with `$` or `$$` before a space.
pub fn opens_shell_command(message: &str) -> bool {
    message.starts_with('!')
        || message
            .strip_prefix("$$")
            .or_else(|| message.strip_prefix('$'))
            .is_some_and(|rest| {
                rest.chars()
                    .next()
                    .is_none_or(|next| matches!(next, ' ' | '\t' | '\n' | '\r'))
            })
}

/// Whether the conversation has permissions for a client's own controls to
/// manage: modes to choose between, or refusals to answer. A request has
/// its own place in the conversation.
pub fn permissions_available(snapshot: &Snapshot) -> bool {
    !snapshot.capabilities.permission_modes.is_empty() || !snapshot.permission_denials.is_empty()
}

/// What a draft beginning with `/` asks for, when it is not a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashInvocation {
    /// `/permissions`, which a client answers with its own controls.
    Permissions,
    /// `/permissions` followed by more, which those controls don't take.
    PermissionsArguments,
    /// One of the provider's own commands, sent through its dispatcher.
    Command(String),
    /// Compaction, offered as a command wherever the provider can do it.
    Compact,
}

/// Resolves a draft's leading `/name` against the provider's commands.
///
/// Names match without regard to case and to the `/` the provider prefixes
/// its own form with, because a reader completing from a list and a reader
/// typing from memory should reach the same command; the command goes out
/// named as the provider lists it, since Claude looks it up exactly. A skill
/// is not a command: it is named inside a message, so a draft opening with
/// one is sent as a message, with the skills in it spelled by
/// [`invocations`].
pub fn slash_invocation(draft: &str, snapshot: &Snapshot) -> Option<SlashInvocation> {
    let draft = draft.trim();
    let rest = draft.strip_prefix(COMMAND_SIGIL)?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, arguments) = rest.split_at(end);
    // `//x` is a path or a comment, not a command named twice.
    if name.is_empty() || name.starts_with(COMMAND_SIGIL) {
        return None;
    }
    if name.eq_ignore_ascii_case(PERMISSIONS_COMMAND) && permissions_available(snapshot) {
        return Some(if arguments.is_empty() {
            SlashInvocation::Permissions
        } else {
            SlashInvocation::PermissionsArguments
        });
    }
    if let Some(command) = snapshot.commands.iter().find(|command| command.named(name)) {
        let listed = command.name.trim_start_matches(COMMAND_SIGIL);
        return Some(SlashInvocation::Command(format!(
            "{COMMAND_SIGIL}{listed}{arguments}"
        )));
    }
    if name.eq_ignore_ascii_case(COMPACT_COMMAND) && snapshot.capabilities.compact {
        return Some(SlashInvocation::Compact);
    }
    None
}

/// Why a draft can't be sent as it stands. Each client says it in its own
/// terms, since only it knows where its permission controls are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsendable {
    /// `/permissions`, which the client's permission controls answer.
    Permissions,
    /// `/permissions` with arguments, which those controls don't take.
    PermissionsArguments,
    /// A command with attachments, which only a message carries.
    CommandWithAttachments,
    /// A compaction with attachments, which only a message carries.
    CompactWithAttachments,
}

/// What sending `text` with `attachments` in `mode` asks of the
/// conversation, or why it can't be sent.
///
/// Only a draft sent outright runs a command: steering or queueing carries
/// words to a turn, never a command, as the provider would otherwise run it
/// in the middle of that turn. Every skill the message names is spelled the
/// way the provider invokes it, whatever the reader typed: the slash form is
/// the composer's, the invocation is the provider's.
pub fn submission(
    text: &str,
    snapshot: &Snapshot,
    attachments: &[Attachment],
    mode: PromptMode,
) -> Result<Command, Unsendable> {
    match (mode, slash_invocation(text, snapshot)) {
        (_, Some(SlashInvocation::Permissions)) => Err(Unsendable::Permissions),
        (_, Some(SlashInvocation::PermissionsArguments)) => Err(Unsendable::PermissionsArguments),
        (PromptMode::Send, Some(SlashInvocation::Command(_))) if !attachments.is_empty() => {
            Err(Unsendable::CommandWithAttachments)
        }
        (PromptMode::Send, Some(SlashInvocation::Command(command))) => {
            Ok(Command::Slash { command })
        }
        (PromptMode::Send, Some(SlashInvocation::Compact)) if !attachments.is_empty() => {
            Err(Unsendable::CompactWithAttachments)
        }
        (PromptMode::Send, Some(SlashInvocation::Compact)) => Ok(Command::Compact),
        _ => Ok(Command::Prompt {
            text: invocations(from_leading_skill(text, &snapshot.skills), &snapshot.skills)
                .into_owned(),
            attachments: attachments.to_vec(),
            mode,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str) -> super::super::SlashCommand {
        super::super::SlashCommand {
            name: name.into(),
            description: String::new(),
        }
    }

    /// A command goes out named as the provider lists it, however it was
    /// typed, with what follows its name untouched.
    #[test]
    fn a_command_is_sent_in_the_provider_spelling() {
        let snapshot = Snapshot {
            commands: vec![command("review"), command("/Init")],
            ..Snapshot::default()
        };
        for (typed, sent) in [
            ("/Review src/lib.rs", "/review src/lib.rs"),
            ("  /REVIEW\n  with care ", "/review\n  with care"),
            ("/init", "/Init"),
        ] {
            assert_eq!(
                slash_invocation(typed, &snapshot),
                Some(SlashInvocation::Command(sent.into())),
                "{typed:?}"
            );
        }
        for not_a_command in ["//review", "/ review", "/", "review", "/reviews"] {
            assert_eq!(
                slash_invocation(not_a_command, &snapshot),
                None,
                "{not_a_command:?}"
            );
        }
    }

    /// While the agent works a command goes as it was typed, for the adapter
    /// to act on or hand over as words.
    #[test]
    fn a_command_is_run_when_sent_and_a_message_when_steered() {
        let snapshot = Snapshot {
            commands: vec![command("goal")],
            ..Snapshot::default()
        };
        let text = "/goal Fix the build";
        assert_eq!(
            submission(text, &snapshot, &[], PromptMode::Send),
            Ok(Command::Slash {
                command: text.into()
            })
        );
        assert_eq!(
            submission(text, &snapshot, &[], PromptMode::Steer),
            Ok(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Steer,
            })
        );
    }

    /// `/permissions` belongs to the client's controls only where there are
    /// permissions to manage; elsewhere it is whatever the provider makes of it.
    #[test]
    fn permissions_are_answered_only_where_there_are_some() {
        let mut snapshot = Snapshot::default();
        assert!(matches!(
            submission("/permissions", &snapshot, &[], PromptMode::Send),
            Ok(Command::Prompt { .. })
        ));
        snapshot.capabilities.permission_modes = vec!["default".into()];
        for mode in [PromptMode::Send, PromptMode::Steer, PromptMode::Queue] {
            assert_eq!(
                submission("/Permissions", &snapshot, &[], mode),
                Err(Unsendable::Permissions)
            );
            assert_eq!(
                submission("/permissions plan", &snapshot, &[], mode),
                Err(Unsendable::PermissionsArguments)
            );
        }
    }

    /// What is sent names every skill the way the provider invokes it, at
    /// the head of the message or anywhere after, and leaves everything else
    /// exactly as written.
    #[test]
    fn every_skill_named_in_a_message_is_sent_as_the_provider_invokes_it() {
        let codex = [
            Skill {
                name: "commits".into(),
                description: String::new(),
                invocation: "$commits".into(),
            },
            Skill {
                name: "pr-review".into(),
                description: String::new(),
                invocation: "$pr-review".into(),
            },
        ];
        assert_eq!(
            invocations("/commits then /PR-review, and push", &codex),
            "$commits then $pr-review, and push"
        );
        assert_eq!(
            invocations("line one\n/commits.", &codex),
            "line one\n$commits."
        );
        // Code closes again, and a skill named after it is still found.
        assert_eq!(
            invocations("`/commits` then /commits", &codex),
            "`/commits` then $commits"
        );
        for untouched in [
            "see /usr/commits and https://x/commits",
            "/commits/x a/commits /unknown",
            "$commits already spelled",
            "run `/commits` or\n```\n/commits\n```",
            "",
        ] {
            assert!(
                matches!(invocations(untouched, &codex), Cow::Borrowed(_)),
                "{untouched:?}"
            );
        }
        // A provider whose skills are slash commands is sent the draft as it
        // was typed, several skills and all.
        let claude = [Skill {
            name: "plugin:alpha".into(),
            description: String::new(),
            invocation: "/plugin:alpha".into(),
        }];
        assert_eq!(
            invocations("/plugin:alpha x /plugin:alpha", &claude),
            "/plugin:alpha x /plugin:alpha"
        );
        // A name in another case is sent as the provider spells it, since
        // the provider looks it up exactly.
        assert_eq!(
            invocations("naïve /PLUGIN:alpha", &claude),
            "naïve /plugin:alpha"
        );
        // A shouted word is a variable, not a name in another case.
        assert_eq!(
            invocations("$COMMITS and $Pr-Review", &codex),
            "$COMMITS and $pr-review"
        );
    }

    /// A name only ends where a word does, so a file, a path or a sentence
    /// running on from a name is not taken for the skill.
    #[test]
    fn a_skill_is_named_only_by_a_whole_word() {
        let codex = [Skill {
            name: "commits".into(),
            description: String::new(),
            invocation: "$commits".into(),
        }];
        for (message, sent) in [
            ("/commits.", "$commits."),
            ("/commits. Then", "$commits. Then"),
            (
                "try (/commits) or \"/commits\"",
                "try ($commits) or \"$commits\"",
            ),
            ("/commits!", "$commits!"),
        ] {
            assert_eq!(invocations(message, &codex), sent, "{message:?}");
        }
        // A name ends a word, so a file name, a path or a longer name
        // running on from it is not the skill, and one only opens a word.
        for untouched in [
            "/commits.md",
            "/commits.rs:12",
            "/commits/x",
            "/commits'",
            "/commitsx",
            "x/commits",
            "'/commits",
        ] {
            assert!(
                matches!(invocations(untouched, &codex), Cow::Borrowed(_)),
                "{untouched:?}"
            );
        }
    }

    /// Two skills whose names differ only in case are each named by their own
    /// spelling, and any other spelling names neither.
    #[test]
    fn a_name_in_another_case_names_only_a_skill_it_cannot_be_mistaken_for() {
        let skill = |name: &str| Skill {
            name: name.into(),
            description: String::new(),
            invocation: format!("${name}"),
        };
        let codex = [skill("Foo"), skill("foo"), skill("bar")];
        // A shouted word is a variable, not a name in another case.
        for untouched in ["$Foo and $foo", "$FOO", "/FOO", "/fOo", "$BAR", "/BAR"] {
            assert!(
                matches!(invocations(untouched, &codex), Cow::Borrowed(_)),
                "{untouched:?}"
            );
        }
        assert_eq!(
            invocations("/foo /Foo $Bar /bAR", &codex),
            "$foo $Foo $bar $bar"
        );
    }

    /// A message goes to another account as it is only where every skill it
    /// names is the same one there.
    #[test]
    fn a_message_names_the_same_skills_only_where_each_is_invoked_alike() {
        let linked = |name: &str, path: &str| Skill {
            name: name.into(),
            description: String::new(),
            invocation: format!("[${name}]({path}/{name}/SKILL.md)"),
        };
        let here = [linked("review", "/shared"), linked("commits", "/shared")];
        let same = |message: &str, there: &[Skill]| same_skills(message, &here, there);

        assert!(same("/review then $commits", &here));
        // Only the skills it names count, however many others there are.
        assert!(same("/review this", &[linked("review", "/shared")]));
        assert!(!same(
            "/review then /commits",
            &[linked("review", "/shared")]
        ));
        assert!(!same("/review this", &[]));
        // A copy of the skill is another file, which may say something else.
        assert!(!same("/review this", &[linked("review", "/own")]));
        // Two skills sharing the name leave it naming neither.
        assert!(!same(
            "/review this",
            &[linked("review", "/shared"), linked("review", "/own")]
        ));
        // Plain words here would be a skill there.
        assert!(!same(
            "/deploy this",
            &[linked("review", "/shared"), linked("deploy", "/shared")]
        ));
        // Quoted as code, it names nothing on either.
        assert!(same("explain `/review`", &[]));
        assert!(same("plain words", &[]));
    }

    /// The hint names exactly the skills the provider will send as words.
    #[test]
    fn unloaded_skills_are_those_past_the_provider_reach() {
        let claude = [
            Skill {
                name: "alpha".into(),
                description: String::new(),
                invocation: "/alpha".into(),
            },
            Skill {
                name: "beta".into(),
                description: String::new(),
                invocation: "/beta".into(),
            },
        ];
        // Claude loads a skill only as the message's first word.
        assert!(unloaded("  /alpha then /alpha", &claude, SkillReach::Leading).is_empty());
        assert_eq!(
            unloaded("/alpha then /beta and /beta", &claude, SkillReach::Leading),
            ["/beta"]
        );
        assert_eq!(
            unloaded("please /alpha", &claude, SkillReach::Leading),
            ["/alpha"]
        );
        // Omp loads the first skill wherever it is, and no other.
        let omp = [
            Skill {
                name: "alpha".into(),
                description: String::new(),
                invocation: "/skill:alpha".into(),
            },
            Skill {
                name: "beta".into(),
                description: String::new(),
                invocation: "/skill:beta".into(),
            },
        ];
        assert!(unloaded("please /skill:alpha", &omp, SkillReach::First).is_empty());
        // The composer's slash names an OMP skill by its own name as well.
        assert_eq!(
            unloaded("/alpha and /beta", &omp, SkillReach::First),
            ["/skill:beta"]
        );
        // Only a skill set apart by whitespace is read, and one opening the
        // message is read to the next space.
        assert!(unloaded("/skill:alpha again /alpha", &omp, SkillReach::First).is_empty());
        assert_eq!(
            unloaded("(/skill:alpha) and /skill:beta", &omp, SkillReach::First),
            ["/skill:alpha"]
        );
        assert_eq!(
            unloaded("/skill:alpha, /skill:beta", &omp, SkillReach::First),
            ["/skill:alpha", "/skill:beta"]
        );
        // A message opening with another command, or run as a shell command,
        // loads no skill at all.
        for opening in ["/compact", "!ls", "$ ls", "$$ ls"] {
            assert_eq!(
                unloaded(&format!("{opening} /skill:alpha"), &omp, SkillReach::First),
                ["/skill:alpha"],
                "{opening:?}"
            );
        }
        assert!(unloaded("$HOME /skill:alpha", &omp, SkillReach::First).is_empty());
        assert_eq!(
            unloaded("/skill:alpha and /skill:beta", &omp, SkillReach::First),
            ["/skill:beta"]
        );
        // Code names nothing, so a message opening with it loads no skill.
        assert_eq!(
            unloaded("`/beta` /alpha", &claude, SkillReach::Leading),
            ["/alpha"]
        );
        // Codex loads every skill it is sent.
        assert!(unloaded("/alpha /beta", &claude, SkillReach::Anywhere).is_empty());
    }
}
