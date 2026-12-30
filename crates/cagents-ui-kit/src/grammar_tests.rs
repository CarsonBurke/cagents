//! What the vendored syntect does that the published one doesn't. The crate is
//! no member of the workspace, so its tests run from here.

use std::{sync::mpsc, thread, time::Duration};
use two_face::re_exports::syntect::parsing::{
    ParseState, Scope, ScopeStackOp, SyntaxDefinition, SyntaxSet, SyntaxSetBuilder,
};

/// Lets a parser that never returns fail the test instead of holding it up.
fn in_time<T: Send + 'static>(parse: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, parsed) = mpsc::channel();
    thread::spawn(move || done.send(parse()));
    parsed
        .recv_timeout(Duration::from_secs(30))
        .expect("every line comes to an end")
}

/// Where `scope` begins in each of `lines`.
fn starts_of(scope: &str, lines: &[&str], syntaxes: &SyntaxSet, token: &str) -> Vec<Vec<usize>> {
    let scope = Scope::new(scope).unwrap();
    let begins =
        |op: &ScopeStackOp| matches!(op, ScopeStackOp::Push(pushed) if scope.is_prefix_of(*pushed));
    let mut state = ParseState::new(syntaxes.find_syntax_by_token(token).unwrap());
    let mut starts = |line: &&str| {
        let said = state.parse_line(line, syntaxes).unwrap();
        let starts = said.iter().filter(|(_, op)| begins(op));
        starts.map(|(at, _)| *at).collect()
    };
    lines.iter().map(&mut starts).collect()
}

/// Two contexts of the JavaScript grammar hand the place before such a comment
/// to each other, and neither reads anything.
#[test]
fn a_comment_after_a_statement_without_a_semicolon_is_read_like_any_other() {
    // Each with the place where its comment starts.
    const TEXTS: [(&[&str], (usize, usize)); 5] = [
        (&["x = 1 /* why */", "function next() {}"], (0, 6)),
        (&["items.length /* why */", "function next() {}"], (0, 13)),
        (&["i++ /** @type {number} */", "function next() {}"], (0, 4)),
        (
            &[
                "return total /* paid/due,",
                "'as is' */",
                "function next() {}",
            ],
            (0, 13),
        ),
        (
            &[
                "x = 1",
                "    /**",
                "     * a/b",
                "     */",
                "function next() {}",
            ],
            (1, 4),
        ),
    ];
    let read = in_time(|| {
        let syntaxes = two_face::syntax::extra_no_newlines();
        TEXTS.map(|(lines, _)| {
            ["comment.block", "storage.type.function"]
                .map(|scope| starts_of(scope, lines, &syntaxes, "js"))
        })
    });
    for ((lines, (line, column)), [comments, functions]) in TEXTS.iter().zip(read) {
        let mut comment = vec![vec![]; lines.len()];
        comment[*line].push(*column);
        assert_eq!(comments, comment, "{lines:?}");
        let mut function = vec![vec![]; lines.len()];
        function[lines.len() - 1].push(0);
        assert_eq!(functions, function, "{lines:?}");
    }
}

#[test]
fn rules_that_go_round_skip_the_character_they_go_round_at() {
    // The second also has one more context open after each round.
    for next in ["other", "[main, other]"] {
        let definition = format!(
            r"%YAML 1.2
---
name: Round
file_extensions: [round]
scope: source.round
contexts:
  main:
    - match: '(?=a)'
      set: {next}
    - match: '\w'
      scope: letter.round
  other:
    - match: '(?=a)'
      set: main
    - match: '\w'
      scope: letter.round
"
        );
        let starts = in_time(move || {
            let mut syntaxes = SyntaxSetBuilder::new();
            syntaxes.add(SyntaxDefinition::load_from_str(&definition, false, None).unwrap());
            let endless = format!("b{}b", "a".repeat(300));
            let lines = ["bbab", "éaéb", "ba", &endless, "bb"];
            starts_of("letter", &lines, &syntaxes.build(), "round")
        });
        // A line that goes round at too many places isn't read to its end.
        let read = [vec![0, 1, 3], vec![0, 3, 5], vec![0], vec![0], vec![0, 1]];
        assert_eq!(starts, read, "{next}");
    }
}
