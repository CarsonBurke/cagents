//! The vendored syntect goes through a line once and asks at each place only
//! the patterns that can match there. These compare what it says with what it
//! says when it searches the line for every pattern, as the published one does.

use std::{sync::mpsc, thread, time::Duration};
use two_face::re_exports::syntect::parsing::{
    ParseState, Scope, ScopeStackOp, SyntaxDefinition, SyntaxReference, SyntaxSet, SyntaxSetBuilder,
};

// That crate is no member of the workspace, so its own tests run from here.
#[path = "../../../vendor/syntect/src/parsing/spaces.rs"]
mod spaces;
#[path = "../../../vendor/syntect/src/parsing/spelling.rs"]
mod spelling;

/// Parses `text` both ways, and compares after each line what they say of it
/// and what they go on with.
#[track_caller]
fn assert_alike(syntaxes: &SyntaxSet, syntax: &SyntaxReference, text: &str) {
    let mut asking = ParseState::new(syntax);
    let mut searching = asking.clone();
    for line in text.lines() {
        let said = asking.parse_line(line, syntaxes).unwrap();
        let expected = searching.parse_line_searching(line, syntaxes).unwrap();
        assert_eq!(said, expected, "{}: {line:?} of {text:?}", syntax.name);
        assert!(
            asking == searching,
            "{}: after {line:?} of {text:?}",
            syntax.name
        );
    }
}

#[track_caller]
fn assert_samples_alike(samples: &[(&str, &str)]) {
    for (token, sample) in samples {
        // Loaded for each, so that one language's patterns are kept at a time.
        let syntaxes = two_face::syntax::extra_no_newlines();
        let syntax = syntaxes
            .find_syntax_by_token(token)
            .unwrap_or_else(|| panic!("no grammar for {token}"));
        assert_alike(&syntaxes, syntax, sample);
        // Lines that aren't ASCII have forms of the patterns of their own.
        assert_alike(&syntaxes, syntax, &sample.replace('a', "ä"));
        // On a long line, patterns that keep missing are searched for. A
        // sample has its line comments last, since they end what this tests.
        let line = sample.lines().collect::<Vec<_>>().join(" ");
        let line = line.repeat(1 + 1500 / line.len());
        assert_alike(&syntaxes, syntax, &line);
    }
}

#[test]
fn programs_parse_as_with_a_search_for_each_pattern() {
    assert_samples_alike(PROGRAMS);
}

#[test]
fn scripts_parse_as_with_a_search_for_each_pattern() {
    assert_samples_alike(SCRIPTS);
}

#[test]
fn documents_parse_as_with_a_search_for_each_pattern() {
    assert_samples_alike(DOCUMENTS);
}

#[test]
fn deep_nesting_parses_as_with_a_search_for_each_pattern() {
    // From 100 levels on, no pattern that goes deeper is followed.
    let nested = |open: &str, close: &str| {
        let half = open.repeat(60);
        format!("{half}\n{half}\n1, \"a\"\n{}\n", close.repeat(120))
    };
    assert_samples_alike(&[
        ("json", &nested("[", "]")),
        ("js", &nested("f(", ")")),
        ("rs", &nested("m![", "]")),
    ]);
}

/// Rules that take care to follow: a push and a pop that consume nothing and
/// would go round for ever, matches of nothing, a group that a later pattern
/// names, a prototype from outside, and a context that takes another's place.
const ODD: &str = r##"%YAML 1.2
---
name: Odd
scope: source.odd
contexts:
  prototype:
    - match: '#'
      scope: comment.odd
      push:
        - meta_include_prototype: false
        - meta_scope: comment.odd
        - match: '$|(?=\))'
          pop: true
  main:
    - match: '(?=a)'
      push: ahead
    - match: ''
    - match: '(b+)-'
      captures:
        1: word.odd
      push: until_the_same
    - match: '\('
      scope: open.odd
      push: main
      with_prototype:
        - match: '(?=\))'
          pop: true
    - match: '\)'
      scope: close.odd
    - match: '"'
      push: [inside, quoted]
  ahead:
    - match: '(?!b)'
      pop: true
    - match: '\bb?'
    - match: '\w'
      scope: letter.odd
    - match: '-'
      set: until_the_same
  until_the_same:
    - meta_scope: same.odd
    - match: '\b\1\b'
      scope: end.odd
      pop: true
    - match: '-+$'
      scope: dashes.odd
  quoted:
    - meta_content_scope: string.odd
    - match: '"|$'
      pop: true
  inside:
    - clear_scopes: 1
    - match: '(?<=-)b|(?<!")a'
      scope: after.odd
      set: main
    - match: '(?=-)'
      pop: true
"##;

fn only(definition: &str) -> SyntaxSet {
    let mut builder = SyntaxSetBuilder::new();
    builder.add(SyntaxDefinition::load_from_str(definition, false, None).unwrap());
    builder.build()
}

#[test]
fn odd_rules_come_to_the_same_for_every_short_text() {
    const SIGNS: &[u8] = b"ab-()\"#\n";
    const LENGTH: u32 = 5;
    let syntaxes = only(ODD);
    let syntax = syntaxes.find_syntax_by_name("Odd").unwrap();
    for number in 0..SIGNS.len().pow(LENGTH) {
        let text: String = (0..LENGTH)
            .map(|at| char::from(SIGNS[number / SIGNS.len().pow(at) % SIGNS.len()]))
            .collect();
        assert_alike(&syntaxes, syntax, &text);
    }
}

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

#[test]
fn a_pattern_may_ask_where_the_last_match_ended() {
    let syntaxes = only(
        r"%YAML 1.2
---
name: Joined
scope: source.joined
contexts:
  main:
    - match: '\G-'
      scope: joined
    - match: '\w'
",
    );
    // A pattern that found nothing isn't searched for again on the line.
    let starts = starts_of("joined", &["--a-"], &syntaxes, "joined");
    assert_eq!(starts, [[0, 1]]);
}

/// Its patterns take the engine a step for each letter to tell.
const SLOW: &str = r"%YAML 1.2
---
name: Slow
scope: source.slow
contexts:
  main:
    - match: '(x+)(?:a(?!b))*?c'
      captures:
        1: start.slow
      push: inside
    - match: 'a'
      scope: letter.slow
  inside:
    - match: '\1(?:a(?!b))*?d'
      scope: end.slow
      pop: true
    - match: '\w'
      scope: letter.slow
";

#[test]
fn a_pattern_that_takes_long_at_a_place_parses_as_with_a_search() {
    let syntaxes = only(SLOW);
    let syntax = syntaxes.find_syntax_by_name("Slow").unwrap();
    let many = "a".repeat(5_000);
    for text in [
        // It matches there, further on, and nowhere.
        format!("x{many}c"),
        format!("x{many}b xaac a"),
        format!("x{many}b"),
        // So does one that names a group.
        format!("xxc xx{many}d a"),
        format!("xxc xx{many}b xxad a"),
        format!("xxc xx{many}b\nxxd xxxc xxd xxxd"),
    ] {
        assert_alike(&syntaxes, syntax, &text);
    }
}

/// The pattern that ends a level names the group that began it, and is asked in
/// all the levels within.
const LEVELS: &str = r"%YAML 1.2
---
name: Levels
scope: source.levels
contexts:
  main:
    - meta_scope: level.levels
    - match: '(x+)<'
      push: main
      with_prototype:
        - match: '(?=y(?:a(?!b))*?\1>)'
          pop: true
    - match: '>'
";

#[test]
fn what_a_pattern_misses_says_nothing_of_it_with_other_groups() {
    let syntaxes = only(LEVELS);
    let syntax = syntaxes.find_syntax_by_name("Levels").unwrap();
    let many = "a".repeat(5_000);
    for text in [
        // It misses for one level where it matches for another.
        format!("xx<x<y{many}x> yxx>"),
        // It misses, and matches further on in a level begun since.
        format!("xx<y{many}b x<yx> yxx>"),
        // It misses, and matches further on.
        format!("xx<y{many}b yxx> x"),
    ] {
        assert_alike(&syntaxes, syntax, &text);
    }
}

#[test]
fn a_pattern_that_takes_long_at_every_place_doesnt_hold_a_line_up() {
    in_time(|| {
        let syntaxes = only(SLOW);
        let syntax = syntaxes.find_syntax_by_name("Slow").unwrap();
        assert_alike(&syntaxes, syntax, &"x".repeat(60_000));

        // Kotlin looks past any spaces for a word, which takes no steps.
        let syntaxes = two_face::syntax::extra_no_newlines();
        let syntax = syntaxes.find_syntax_by_token("kt").unwrap();
        assert_alike(&syntaxes, syntax, &" ".repeat(200_000));
    });
}

/// Both a command after indentation and an expression after an operator
/// have rules that read past the whole run before they can say no.
#[test]
fn spaces_before_a_command_or_an_expression_keep_the_same_scopes() {
    let syntaxes = two_face::syntax::extra_no_newlines();
    let spaces = " \t".repeat(320);
    for (token, line) in [
        ("sh", format!("{spaces}echo ok; {spaces}alias ls=ls")),
        ("ts", format!("x = {spaces}value;")),
        ("ts", format!("x = {spaces}fn<number>(1);")),
    ] {
        let syntax = syntaxes.find_syntax_by_token(token).unwrap();
        assert_alike(&syntaxes, syntax, &line);
    }
}

/// A miss on one run, then a match. In the last cases the match can
/// even start in the same run as the miss.
#[test]
fn only_a_leading_repeat_can_answer_for_the_rest_of_the_spaces() {
    for (pattern, text) in [
        (r"\s+\b(alias)(?![-=\w])", "   echo   alias"),
        (r"[ \t]*?x(?!y)", "\t  z \tx"),
        (r"\s*+x", "  z  x"),
        (r"\s*foo|\s+bar", "  z  bar"),
        (r"\s*x| y", "  y"),
        (r"(?=\s*x) x", "  x"),
        (r"(?<!z)\s*x", "z  x"),
        (r"(?<![z])\s*x", "z  x"),
        (r"(?<![z\t])\s*x", "z\t\t  x"),
        (r"(?:\sY)?\s*x", "  Y x"),
        (r"(?!\s{2,}x) ", "  x"),
        (r"\s{1,2}x", "   x"),
        (r"(?>\s*?) x", "  x"),
        (r"(\s+)a\1b", "  a b"),
        (r"(?<spaces>\s+)a\k<spaces>b", "  a b"),
    ] {
        let syntaxes = only(&format!(
            r"%YAML 1.2
---
name: Spaces
scope: source.spaces
contexts:
  main:
    - match: '{pattern}'
      scope: matched.spaces
"
        ));
        let syntax = syntaxes.find_syntax_by_name("Spaces").unwrap();
        // Exercise the long-line path, including on a line with Unicode.
        for padding in ["a", "é"] {
            let line = format!("{}:{text}", padding.repeat(520));
            assert_alike(&syntaxes, syntax, &line);
            assert!(
                !starts_of("matched.spaces", &[&line], &syntaxes, "Spaces")[0].is_empty(),
                "{pattern:?} did not match {text:?}"
            );
        }
    }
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
        let syntax = syntaxes.find_syntax_by_token("js").unwrap();
        TEXTS.map(|(lines, _)| {
            assert_alike(&syntaxes, syntax, &lines.join("\n"));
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
            let syntaxes = only(&definition);
            let syntax = syntaxes.find_syntax_by_token("round").unwrap();
            let endless = format!("b{}b", "a".repeat(300));
            let lines = ["bbab", "éaéb", "ba", &endless, "bb"];
            assert_alike(&syntaxes, syntax, &lines.join("\n"));
            starts_of("letter", &lines, &syntaxes, "round")
        });
        // A line that goes round at too many places isn't read to its end.
        let read = [vec![0, 1, 3], vec![0, 3, 5], vec![0], vec![0], vec![0, 1]];
        assert_eq!(starts, read, "{next}");
    }
}

/// At an empty first line the grammar sets the context it is in, and there is
/// nothing to read or skip.
#[test]
fn what_a_command_prints_as_help_may_begin_with_an_empty_line() {
    in_time(|| {
        let syntaxes = two_face::syntax::extra_no_newlines();
        let syntax = syntaxes.find_syntax_by_name("Command Help").unwrap();
        let text = "\nUsage: tool [OPTIONS] <FILE>\n\nOptions:\n  -q, --quiet  Say less";
        assert_alike(&syntaxes, syntax, text);
    });
}

/// The pattern for this sets `(?x)` in the middle of a branch, which
/// fancy-regex reads differently since 0.22.
#[test]
fn a_makefile_variable_may_hold_a_colon() {
    let syntaxes = two_face::syntax::extra_no_newlines();
    let lines = ["URL := http://example.com", "URL = a", "URL ?= a:b"];
    let starts = starts_of("variable.other", &lines, &syntaxes, "make");
    assert_eq!(starts, [[0]; 3]);
}

const PROGRAMS: &[(&str, &str)] = &[
    (
        "rs",
        r###"#![allow(dead_code)]
use std::{collections::HashMap, fmt::{self, Display}};
/* a comment /* in a comment */ goes on */
#[derive(Clone, Debug)]
pub(crate) struct Pair<'a, T: 'a + ?Sized, const N: usize = 3> where T: Display {
    name: &'a str, rest: Option<Box<T>>,
}
impl<'a, T> Pair<'a, T> {
    const TEXT: &'static str = r#"raw "text" \n"#;
    async fn len(&self) -> Result<u64, fmt::Error> {
        let (bytes, quote, mark) = (b"\x00\xff\\", '\'', '\u{2019}');
        let total = self.name.len() as u64 + 0xFF_u64 + 1_000 + 2.5e-3f64 as u64;
        match total { 0..=9 | 100 => return Err(fmt::Error), n if n % 2 == 0 => n, _ => !0 };
        println!("{name:>width$} {0:?} {{}}", bytes, name = quote, width = 4);
        'outer: loop { break 'outer }
        Ok(unsafe { *(&total as *const u64) })
    }
}
macro_rules! sum { ($($x:expr),* $(,)?) => { 0 $(+ $x)* }; }
fn unended() -> &'static str { "a \
    string" } // and "no string"
/// Docs with `code` and [a link](https://example.com).
"###,
    ),
    (
        "py",
        r###"@decorated(name="a", count=1_000)
async def fetch(self, *args: int, key: str = 'x', **rest) -> dict[str, list[int]]:
    """Reads a thing.

    >>> fetch(1)
    """
    total = sum(x ** 2 for x in range(10) if x % 2 and not x == 4)
    text = f"{total!r:>{width}} {{}} {self.name['key']} \N{BULLET}" + rb'\d+\\' + u"é"
    found = re.compile(r"^(?P<name>[a-z_]\w*)\s*(?:#.*)?$", re.X)
    query = """SELECT name, COUNT(*) FROM things WHERE id = %s AND kind LIKE 'a%'"""
    if (n := len(text)) > 0x1F or n <= 1.5e-3j: raise ValueError(f'{n=}') from None
    with open(path, 'rb') as file, lock: yield await file.read()
    return lambda a, /, b=None, *, c: {**a, 'b': [*b, ...]}
class Thing(Base, metaclass=Meta):
    print("50%% of %(name)s" % locals()); del a; global b
    x = 1 + \
        2  # done
"###,
    ),
    (
        "js",
        r###"import React, { useState as state } from "react";
export default class Counter extends React.Component {
  static #count = 0n; get value() { return this.#count ?? 0b101; }
  async *walk({ a, b: [c, ...rest] } = {}) { yield* (await import(`./${a}/${`${c}!`}.js`)).all; }
}
const ratio = total / 2 / (1 + /[/\]"]+\/(?<name>a|b)\k<name>/giu.exec(text)?.index);
const f = async (x, y) => ({ ...x, [y]: x?.y?.[0], "quoted-key": void 0, z() {} });
label: for (const key of Object.keys(f)) { if (!key) continue label; else break; }
let html = <div className="a" {...props} onClick={() => go("a")}>text {value} &amp; <br/></div>;
var s = 'it\'s \x41 \u{1F600}' + "a\
b", o = { if: 1, get: 2, async: 3 };
switch (typeof s) { case "string": throw new Error(`no ${s}`); default: debugger }
/** @param {string} name - a name */
/* a comment */ // and another
"###,
    ),
    (
        "ts",
        r###"import type { A } from './a';
enum Kind { One = 1, Two = One << 2, Three = "three" }
export abstract class Store<T extends object = {}> implements Readable<T>, Other {
  constructor(private readonly items: Map<string, T[]>, public name?: string) { super(); }
  @logged() protected async get<K extends keyof T>(key: K, ...rest: unknown[]): Promise<T[K] | undefined> {
    return (this.items.get(key as string)![0] satisfies T)[key];
  }
}
type Deep<T> = { readonly [K in keyof T]?: T[K] extends (infer U)[] ? Deep<U>[] : `${K & string}_id` };
declare module "thing" { export function on(event: 'a' | "b", then: (this: void, e: Event) => asserts e is A): void; }
function over(x: number): number; let u = <const>{ a: 1 }, t: [a: string, b?: number] = ["a"];
namespace N.M { export const re = /a[/]b/.test("a") ? 1 : 2; } // done
"###,
    ),
    (
        "tsx",
        r###"export const Row: FC<Props> = ({ item, on = () => {} }) => {
  const [open, setOpen] = useState<boolean>(false);
  return (<>
    <Item<string> key={item.id} style={{ color: "red" }} data-x='1' disabled onPick={(e: Event) => setOpen(!open)}>
      {open ? <b>{`${item.name}`}</b> : items.map((x) => <Row {...x} />)} text, "quoted" & more
      {/* a comment */}
    </Item>
  </>);
};
"###,
    ),
    (
        "c",
        r###"#include <stdio.h>
#define MAX(a, b) \
    ((a) > (b) ? (a) : (b))
#if defined(A) && !B
static const unsigned long long big = 0xFFull + 'a' + '\n' + L'\x41';
#elif 0
this isn't code, "nor is this
#else
struct point { int x, y : 3; } __attribute__((packed)) origin = { .x = 1, .y = 010 };
#endif
int main(int argc, char *argv[]) {
    for (size_t i = 0; i < sizeof argv / sizeof(argv[0]); ++i) printf("%5.2f %s\t\"%%\"\n", 1.0e-3f, argv[i]);
    do { goto end; } while (argc-- && ~argc ^ 1);
end:
    return *(&argc) ? EXIT_SUCCESS : (void *) 0; /* a comment
    of two lines */
} // done
"###,
    ),
    (
        "cpp",
        r###"#include "thing.hpp"
namespace a::b { template <typename T, class... Rest> concept Ok = requires(T t) { t.size(); }; }
template <> struct std::hash<Thing> final : public Base<int, 3>, private virtual Other {
    explicit constexpr hash(const std::vector<std::pair<int, int>> &v = {}) noexcept : v_{v}, n(1'000) {}
    ~hash() override = default; bool operator==(const hash &) const; [[nodiscard]] auto f() -> decltype(auto);
};
auto text = R"x(raw ")" text)x" + u8"é"s + LR"(a
b)";
auto sum = [&, this, n = 1](auto &&...xs) mutable { return (xs + ... + 0) >> 1; };
if (auto it = map.find("a"); it != map.end()) delete[] it->second; else throw std::runtime_error{"no"};
static_assert(sizeof(int) <=> 4 == 0, "four"); using enum Kind; co_await x; // done
"###,
    ),
    (
        "go",
        r###"package main
import ( "fmt"; _ "embed" )
type Set[T comparable] struct { items map[T]struct{} `json:"items,omitempty"`; sync.Mutex }
func (s *Set[T]) Add(item T, rest ...func(int) error) (ok bool, err error) {
	defer func() { if r := recover(); r != nil { err = fmt.Errorf("%w: %v\n", err, r) } }()
	for i, c := range []rune("a\u00e9") { switch { case c == '\'': fallthrough; default: continue } }
	select { case v, ok := <-ch: go s.Add(v); case ch <- 0x1p-2: }
	const big = 1 << 100 >> 98 + 0b1_0 + 1i; return len(s.items) > 0 && !ok, nil
}
var raw = `a \n "b"
` + "c" /* a comment */ // done
"###,
    ),
    (
        "java",
        r###"package a.b;
import static java.util.stream.Collectors.*;
@SuppressWarnings({"unchecked", "raw"}) public sealed interface Shape<T extends Comparable<? super T>> permits Circle {
    default <R> R with(Function<? super T, ? extends R> f) throws IOException { return f.apply(get()); }
}
record Point(int x, int y) { static final long serialVersionUID = 0xCAFEL; Point { assert x > 0 : "no"; } }
class A { int[] xs = new int[]{1, 2}; char c = '\u0041'; String s = """
    a "text" \
    block""";
    void m() { var r = switch (o) { case Point(int x, _) when x > 1 -> x; default -> { yield 2.0f; } }; this.<T>go(A::new); } }
/** Docs with {@code code} and {@link A#m}. @param a what */
"###,
    ),
    (
        "kt",
        r###"package a.b
@file:JvmName("A")
data class Point<out T : Any>(val x: Int = 0, private var y: T?) : Base(x), Other by lazy({ 1 }) {
    companion object { const val TEXT = "a $x ${y?.let { "in ${it}" } ?: "\$"}" }
    override suspend fun Int.plus(vararg xs: Int): Int = this@Point.x + xs.sumOf { it * 2 } + 0xFF + 1_0L
}
fun main() { val s = """raw $x "text" \n"""; when (val v = s) { is String, !in 1..10 step 2 -> return@main; else -> Unit } }
inline fun <reified T> f() where T : A = T::class; typealias B = (Int) -> Unit /* a /* nested */ comment */ // done
"###,
    ),
    (
        "swift",
        r###"import Foundation
@main public final class A<T: Equatable>: B, C where T.X == Int {
    @Published private(set) var name: String? = "a \(b + "c") \u{41}" { didSet { print(oldValue ?? #"raw "a""#) } }
    init?(_ x: Int..., by y: inout [String: Any]) throws { guard let x = x.first, x > 0 else { return nil } }
    func f<U>(_ g: @escaping (U) -> Void = { _ in }) async rethrows -> some View { try! await g($0 as! U) }
}
enum E: Int { case a = 1, b; indirect case c(E) }
let s = """
    a \(1)
    """; let r = 1...3; #if os(macOS)
switch s { case let .c(e) where e == .a: fallthrough; default: break } /* a /* nested */ comment */ // done
"###,
    ),
    (
        "cs",
        r###"using System.Linq; namespace A.B;
[Serializable, Obsolete("no")] public partial record struct P<T>(int X, string? Y = null) where T : class, new() {
    public int Z { get; private set; } = 0x1F; event EventHandler? E; ~P() {}
    async Task<int> F(ref int a, out var b, params object[] c) => await G(a: 1) ?? throw new Exception($"{a:N2} {{}} {@"c:\d"}");
    string v = @"a ""b"" \c" + $@"{X}\" + "\u0041" + 'c'; decimal m = 1.5m;
    int H() { foreach (var x in from q in xs where q > 1 select q) lock (x) unchecked { goto end; } end: return default; }
}
#if DEBUG
var t = x switch { > 1 and < 5 => typeof(int), _ => nameof(x) }; /* a comment */ // done
/// <summary>Docs with <c>code</c></summary>
"###,
    ),
    (
        "hs",
        r###"{-# LANGUAGE GADTs #-}
module A.B (f, T(..), module C) where
import qualified Data.Map as M (Map, (!))
data T a = T { x :: !Int, y :: Maybe a } | a :+: b deriving (Show, Eq)
class (Eq a) => C a where { op :: a -> [a] -> IO (); op _ [] = pure () }
f x | x > 0, even x = let y = \z -> z `div` 2 in "a\"b\SOH" ++ show (y x) | otherwise = case x of { 0x1F -> 'a' : "b" ; _ -> ['a'..'z'] }
main = do { l <- getLine ; mapM_ (putStrLn . (l ++)) $ [t | t <- xs, let u = t] } {- a {- nested -} comment -} -- done
"###,
    ),
    (
        "zig",
        r###"const std = @import("std");
pub fn main() !void { var gpa = std.heap.GeneralPurposeAllocator(.{}){}; defer _ = gpa.deinit();
    const x: ?u8 = if (true) 'a' else null; for (0.., "abc") |i, c| { std.debug.print("{d} {c}\n", .{ i, c }); }
    const s = \\a "raw" line
    ; switch (x.?) { 0...9 => |n| return error.Bad, inline else => unreachable } } // done
"###,
    ),
];

const SCRIPTS: &[(&str, &str)] = &[
    (
        "sh",
        r###"#!/usr/bin/env bash
set -euo pipefail; export PATH="$HOME/bin:${PATH:-/usr/bin}"
greet() { local name=${1:?no name}; echo "hi ${name^^} $(date +'%H:%M') `id -u` $((1 + 2 * ${#name}))" >&2; }
cat <<EOF | tee -a out.txt
a $name and $(echo "b")
EOF
cat <<-'END' > /dev/null
	no $name here
	END
if [[ $1 =~ ^[a-z]+$ && ! -f "$2" ]]; then for f in *.{txt,md} "${files[@]}"; do greet "$f" & done; wait; fi
case "$1" in -h|--help) usage;; [0-9]*) shift; exit $?;; *) echo $'a\tb' \
  "c";; esac
while read -r line; do printf '%s\n' "${line//a/b}"; done < <(sort -u --key=1,2 "$1") || true
(( i++ )); a=(1 2 "3"); test -n "$a" -a 1 -lt 2; awk '{ print $1 }' x | sed -e 's/a/b/g' # done
"###,
    ),
    (
        "fish",
        r###"function greet --argument-names name -d "Says hi"
    set -l count (math 1 + 2); if test (count $argv) -gt 0; and not string match -q 'a*' -- $name; echo "hi $name[1]" (date) >&2; end
    for f in *.txt; switch $f; case 'a*' b; continue; case '*'; echo \$f; end; end
end
greet world | string upper; set -gx PATH ~/bin $PATH; and echo {a,b}$name # done
"###,
    ),
    (
        "rb",
        r###"require "set"
module A; class B < Struct.new(:a, :b); include Comparable; attr_accessor :c, :d?
  def <=>(other) = a <=> other.a
  def self.call(x, *rest, key: 1, **opts, &block) = block&.call(x) || raise(ArgumentError, "no #{x.map { |y| "#{y}!" }}")
end; end
text = <<~SQL + 'b' + %w[a b #{c}].join
  SELECT * FROM a WHERE b = #{id}
SQL
puts %Q{a #{1 + 1} {b}} if text =~ /a[\/b]+(?<n>c)/ix and not x unless defined?(y)
case x when 1..3, "a" then :"sym bol" else { a: 1, :b => 2, "c": nil } end
=begin
a comment
=end
$stdout << ?a << `ls` << 1_000 << 0b1 << __FILE__; x = y ? 1 : 2; -> (z) { z / 2 / 3 } # done
"###,
    ),
    (
        "php",
        r###"<p class="<?= $a ?>">text</p>
<?php declare(strict_types=1); namespace A\B; use C\{D, E as F};
abstract class G extends H implements I { use T; public const X = 'a\'b'; private ?int $y = null;
  public static function f(int|string $a, &$b = [], ...$c): ?self { return $this->y ?? static::X . "a {$b['c']} $b[d] ${e}\n"; } }
$s = <<<EOT
a $b {$c->d}
EOT;
$t = <<<'NOW'
a $b
NOW;
foreach ($xs as $k => &$v) { if (!isset($v) && $k <=> 1) continue 2; echo "a", 0x1F, 1.5e3; } $f = fn($x) => $x ** 2; #[Attr(1)]
$q = "SELECT a FROM b WHERE c = '$d'"; $r = preg_match('/^a[b\/]+$/i', $s) ? 1 : 2; /** @var int $a */ /* a comment */ // done
?>
<b>more</b>
"###,
    ),
    (
        "lua",
        r###"local M = {} --[==[ a ]] comment ]==]
function M:f(a, ...) local s, t = "a\"b\n", [[raw
text]] .. [=[ ]] ]=]; if not a and #t ~= 0x1F or a == nil then return select('#', ...) end
  for i, v in ipairs({1, 2; c = 3}) do repeat goto done until v <= 1e3 ::done:: end end
return setmetatable(M, { __index = function(t, k) return t[k] // 2 end }) -- done
"###,
    ),
    (
        "pl",
        r###"#!/usr/bin/perl
use strict; use warnings; my ($a, @b, %c) = @_; our $VERSION = '1.0';
sub f { my $x = shift // 1; return wantarray ? map { $_ => 1 } grep { /^a[\/b]+$/i } @b : \%c; }
(my $s = $a) =~ s{a(\d+)}{$1 + 1}ge; $s =~ tr/a-z/A-Z/; my @w = qw(a b c); print STDERR "a $b[0] $c{d} @{[1]}\n" unless $s;
print <<"END", 'b';
a $s
END
my $h = { a => [1, 2], 'b' => sub { die "no: $!" } }; $h->{a}[0]++; local $_ = `ls`; m!a!x and next;

=pod

Docs with C<code>

=cut

1; # done
"###,
    ),
    (
        "r",
        r###"f <- function(x, ..., na.rm = TRUE) { y <- x[!is.na(x) & x > 0L]; if (length(y) == 0) return(NULL) else sum(y %in% c("a", 'b')) }
df$a[df$b >= 1.5e-3] <- NA; for (i in seq_len(10)) { next }; library(ggplot2); `odd name` = \(x) x |> f() # done
"###,
    ),
    (
        "ex",
        r###"defmodule A.B do
  @moduledoc """
  Docs with `code` and #{1 + 1}
  """
  @spec f(integer(), keyword) :: {:ok, term} | :error
  def f(x, opts \\ []) when is_integer(x) and x > 0, do: "a #{x |> to_string()} \n" <> ~s(b) <> ~S{c #{d}}
  defp g(%{a: a, "b" => b} = m, [h | t]) do case m do %A{} -> {:error, 'c'}; _ -> fn y -> y end end end
  with {:ok, z} <- f(1), :"odd atom" <- ~r/a[\/b]+/iu, do: Enum.map([1, 2], &(&1 * 2)); ?a; 0x1F # done
end
"###,
    ),
    (
        "clj",
        r###"(ns a.b (:require [clojure.string :as str]))
(defn f "Docs" [{:keys [a b] :as m} & rest] (let [x #(str %1 "a\n" \c) re #"a\d+"] (-> m :a (x) `(~a ~@b) @c #'d)))
{:a 1.5 :b/c nil, #{1 2} '(1 2)} #_(ignored) (if-not true 0x1F 1/2) ; done
"###,
    ),
    (
        "ml",
        r###"open List module M : S with type t = int = struct type 'a t = A of int * 'a | B [@@deriving show] end
let rec f ?(x = 1) ~y : int = function | [] when x > 0 -> "a\"b" ^ {|raw "c"|} | h :: t -> (match h with `A -> 'c' | _ -> f ~y t)
let () = try ignore (f ~y:0x1F [1; 2]) with Not_found -> raise (Failure "no") (* a (* nested *) comment *)
"###,
    ),
];

const DOCUMENTS: &[(&str, &str)] = &[
    (
        "md",
        r###"---
title: "A: b"
tags: [a, b]
---
# A *title* with `code`

Text with **bold _both_**, ~~struck~~, a [link](https://example.com "title"), ![image](a.png), <https://example.com> and [a][ref].
Two spaces  
and a \* star, an &amp; and a <b class="x">tag</b> and `` a ` tick ``.

1. one
   - [ ] two
     ```rust
     fn main() { println!("{}", 1); }
     ```
> quoted
> ```py
> def f(x): return f"{x}"
> ```

~~~json
{"a": ["```", 1.5, null]}
~~~
```sh
cat <<EOF
$name
EOF
```
```js
const a = `${b}`;
```
```diff
-old
+new
```
```nothing-known
plain "text"
```
| a | b |
|---|:-:|
| `x|y` | z \| w |

Title
=====
***
<!-- a comment
of two lines -->
<div>

[ref]: https://example.com 'title'
    indented code
"###,
    ),
    (
        "html",
        r###"<!DOCTYPE html>
<html lang="en"><head><meta charset=utf-8><title>A &mdash; b</title>
<style media="print">a:hover > b, #c.d::after { color: #fff; content: "\201C"; margin: calc(1px + 2em) !important } @media (min-width: 1px) { a { b: url(c.png) } }</style>
<script type="module">if (a < b && c > "d</e>") { f(`${g}`); } </script></head>
<body onload="go('a')" style="color: red" data-x='{"a": 1}' hidden><!-- a comment
--><a href="?a=1&b=2">text</a><br/><textarea><b></textarea></body></html>
"###,
    ),
    (
        "css",
        r###"@import url("a.css") screen; @charset "utf-8";
:root { --main-color: #0af; } a[href^="http"]:not(.b):nth-child(2n + 1)::before, ul > li ~ p + q { color: var(--main-color, rgba(0, 0, 0, .5)); }
@media screen and (max-width: 100px) { .a-b_c { margin: -1.5em auto 0 calc(100% - 2 * 3px) !important; content: "\"" attr(x); } }
@keyframes k { from { top: 0 } 50.5% { transform: rotate(45deg) } } /* a comment */
"###,
    ),
    (
        "scss",
        r###"@use "a" as b; $map: (key: 1px, 'other': #{$x}); @mixin m($a: 1, $rest...) { &:hover { @content; } }
.a { @extend %b; @include m($a: 2) { color: darken($c, 10%); } @each $k, $v in $map { &-#{$k} { width: $v * 2 + 1; } } @if $a == 1 { b: c } @else { d: e } } // done
"###,
    ),
    (
        "xml",
        r###"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE a [ <!ELEMENT a (#PCDATA)> <!ENTITY b "c"> ]>
<a:b xmlns:a="http://example.com" c='d &amp; "e"'><![CDATA[ <raw> & ]]> &b; &#x41; <!-- a comment --> <e/></a:b>
"###,
    ),
    (
        "json",
        r###"{"a": [1, -2.5e+3, true, null, "b\n\u0041\"", {}], "c d": {"e": [[], [{"f": false}]]},
  "g": "a long text, with: signs {like} [these]", "h": 1 }
"###,
    ),
    (
        "yaml",
        r###"%YAML 1.2
---
a: &anchor {b: 1, "c": [d, 'e''f', ~]}
<<: *anchor
? odd key
: !!str 1.5
list:
  - name: "x\n\x41" # a comment
    on: [push, pull_request]
    run: |
      echo "${{ matrix.os }}"
      # no comment
  - >-
    folded: text
  - 2001-12-14t21:59:43.10-05:00
  - 0x1F
...
"###,
    ),
    (
        "toml",
        r###"title = "a \"b\" \u0041"
[table."quoted key".c]
a.b = { c = 1_000, d = [1.5, inf, 0xFF], e = 'raw \n' }
text = """
several \
  "lines" """
raw = '''
a \n'''
when = 1979-05-27T07:32:00-08:00
[[array]] # done
"###,
    ),
    (
        "ini",
        r###"[section "a"]
key = value ; no comment
other=1
; a comment
"###,
    ),
    (
        "make",
        r###".PHONY: all clean
CFLAGS += -O2 $(addprefix -I,$(DIRS)) ${X:.c=.o}
URL := http://example.com
all: main.o | build ; @echo done
%.o: %.c $(wildcard *.h)
	@$(CC) $(CFLAGS) -c $< -o $@ && echo "a $$HOME" \
	  || exit 1
ifeq ($(OS),Linux)
include other.mk
endif
define TEXT
a
endef
$(info $(shell uname -s)) # done
"###,
    ),
    (
        "cmake",
        r###"cmake_minimum_required(VERSION 3.20 FATAL_ERROR)
set(SOURCES "a.c;${DIR}/b.c" CACHE STRING [[raw ]=] text]] FORCE)
if(NOT WIN32 AND (A STREQUAL "b" OR DEFINED ENV{X})) add_executable(app $<$<CONFIG:Debug>:a.c>) endif() #[[ a comment ]] # done
"###,
    ),
    (
        "Dockerfile",
        r###"# syntax=docker/dockerfile:1
FROM --platform=linux/amd64 debian:12 AS build
ARG A="b" C
ENV PATH=/a:$PATH X 'y'
RUN apt-get update && \
    apt-get install -y "curl" $A
COPY --from=build ["a", "/b"]
CMD ["sh", "-c", "echo $A"]
"###,
    ),
    (
        "sql",
        r###"WITH t AS (SELECT DISTINCT a.id, COUNT(*) AS n, 'it''s' FROM "a" LEFT JOIN b ON a.id = b.id WHERE n >= 1.5 AND c IS NOT NULL GROUP BY 1)
INSERT INTO d (e, `f`) VALUES (1, NULL), (@x, :y) ON CONFLICT DO NOTHING;
CREATE TABLE g (id BIGINT PRIMARY KEY DEFAULT nextval('s'), h VARCHAR(10) CHECK (h <> '')); /* a comment */ -- done
"###,
    ),
    (
        "diff",
        r###"diff --git a/a.rs b/a.rs
index 1234567..89abcde 100644
--- a/a.rs
+++ b/a.rs
@@ -1,3 +1,4 @@ fn main() {
 same
-old
+new
\ No newline at end of file
"###,
    ),
    (
        "tex",
        r###"\documentclass[a4paper,11pt]{article} \usepackage{amsmath}
\begin{document} \section*{A \emph{title}} Text with $x^2 + \frac{1}{2}$ and \[ \sum_{i=0}^n i \] 50\% \cite{a} \verb|raw $x$|
\begin{equation}\label{b} a & = b \\ \end{equation} \begin{verbatim}
\raw{$x}
\end{verbatim} \end{document} % done
"###,
    ),
    (
        "nix",
        r###"{ pkgs ? import <nixpkgs> { }, lib, ... }@args: with lib; let a = 1; inherit (pkgs) b c; in rec {
  text = ''
    a ${toString a} ''${raw} ''\n
  ''; path = ./a/b.nix; url = "https://${c}/d"; f = x: if x == null then [ 1 2.5 ] else x // { y.z = true; };
} /* a comment */ # done
"###,
    ),
    (
        "graphql",
        r###""""Docs""" type A implements B & C @key(fields: "id") { id: ID! list(first: Int = 10): [String!]! }
query Q($x: Int!) { a(x: $x, y: {z: ENUM, w: [1, "b"]}) @include(if: true) { ...F ... on A { id } alias: b } } fragment F on A { id } # done
"###,
    ),
    (
        "proto",
        r###"syntax = "proto3"; package a.b; import public "c.proto";
message M { reserved 2, 15 to max; oneof o { string s = 1 [deprecated = true]; } map<string, int32> m = 3; enum E { A = 0; } }
service S { rpc Get (M) returns (stream M) { option (http) = { get: "/a" }; } } /* a comment */ // done
"###,
    ),
    (
        "vue",
        r###"<template><li v-for="(a, i) in items" :key="a.id" @click.prevent="go(a, 'b')">{{ a.name | upper }} text</li></template>
<script setup lang="ts">const props = defineProps<{ items: A[] }>(); let a = `${1}`;</script>
<style scoped>.a { color: red; }</style>
"###,
    ),
    (
        "tf",
        r###"resource "aws_a" "b" { count = var.x ? 1 : 0 name = "a-${lower(var.y)}-%{ if z }c%{ endif }"
  tags = { for k, v in local.t : k => v if v != null } user = <<-EOF
    text ${a}
  EOF
  dynamic "e" { for_each = [1, 2.5] content { f = e.value } } } /* a comment */ # done
"###,
    ),
];
