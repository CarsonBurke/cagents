//! The syntect palette each [`SyntaxTheme`] draws code in.
//!
//! Every surface that colours code (the editor, diffs, chat code blocks,
//! previews) takes its palette from [`syntect_theme`]. A built-in choice is
//! one of syntect's bundled themes; Match app under a named app theme is
//! generated from that theme's terminal palette, so code shares the colours
//! the app and its terminals are drawn in.

use std::sync::{LazyLock, OnceLock};

use cosmic::iced::{Font, font};
use two_face::re_exports::syntect::{
    highlighting::{
        Color, FontStyle, ScopeSelectors, StyleModifier, Theme, ThemeItem, ThemeSet, ThemeSettings,
    },
    parsing::Scope,
};

use crate::settings::{AppTheme, SyntaxTheme};
use crate::terminal::{TerminalPalette, ThemeColor};

/// The syntect palette `theme` draws code in when the appearance is `dark`
/// or light. Only Match app under System, Dark or Light differs between the
/// two. Each palette is built once and kept, so asking costs a lookup.
pub(crate) fn syntect_theme(theme: SyntaxTheme, dark: bool) -> &'static Theme {
    static BUNDLED: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);
    let name = match theme {
        SyntaxTheme::App(app) => match generated(app) {
            Some(theme) => return theme,
            None => tone(dark),
        },
        SyntaxTheme::Auto => tone(dark),
        SyntaxTheme::SolarizedDark => "Solarized (dark)",
        SyntaxTheme::Mocha => "base16-mocha.dark",
        SyntaxTheme::Ocean => "base16-ocean.dark",
        SyntaxTheme::Eighties => "base16-eighties.dark",
        SyntaxTheme::InspiredGitHub => "InspiredGitHub",
    };
    &BUNDLED.themes[name]
}

/// The bundled palette Match app takes for a tone when the app theme has no
/// palette of its own.
fn tone(dark: bool) -> &'static str {
    if dark {
        "base16-ocean.dark"
    } else {
        "InspiredGitHub"
    }
}

/// `app`'s generated palette, built the first time it is asked for. `None`
/// for an app theme without a terminal palette.
fn generated(app: AppTheme) -> Option<&'static Theme> {
    static GENERATED: [OnceLock<Theme>; AppTheme::ALL.len()] =
        [const { OnceLock::new() }; AppTheme::ALL.len()];
    let palette = app.terminal_theme()?.palette();
    Some(GENERATED[app as usize].get_or_init(|| from_palette(&palette)))
}

/// Calls `style` with the scopes the token `text` is styled by: those its
/// grammar put it in, `scopes`, and `keyword.operator.word` for a word the
/// grammar scopes as an operator.
///
/// Grammars scope a word that works as an operator (Rust's `as` and `in`,
/// JavaScript's `typeof`, Python's `not`, SQL's `like`) as `keyword.operator`,
/// as they do `+` and `=`, and often under the same name: Rust's `as` and `?`
/// are both `keyword.operator.rust`. No selector can tell them apart, so the
/// word is told by its text and given the scope the conventions name such
/// words with, which a palette reads as a keyword. Every surface that colours
/// code styles its tokens through here, so they agree.
pub(crate) fn style_token<T>(
    scopes: &mut Vec<Scope>,
    text: &str,
    style: impl FnOnce(&[Scope]) -> T,
) -> T {
    static OPERATOR: LazyLock<[Scope; 2]> = LazyLock::new(|| {
        ["keyword.operator", "keyword.operator.word"]
            .map(|name| Scope::new(name).expect("the operator scopes parse"))
    });
    let [operator, word] = *OPERATOR;
    let text = text.trim();
    let is_word = text.starts_with(|c: char| c.is_alphabetic())
        && text.chars().all(|c| c.is_alphanumeric() || c == '_');
    let word_operator = is_word
        && scopes.last().is_some_and(|innermost| {
            operator.is_prefix_of(*innermost) && !word.is_prefix_of(*innermost)
        });
    if !word_operator {
        return style(scopes);
    }
    scopes.push(word);
    let styled = style(scopes);
    scopes.pop();
    styled
}

/// The font a token in a palette's `style` is drawn in; see [`emphasized`].
pub(crate) fn token_font(base: Font, style: Option<FontStyle>) -> Option<Font> {
    style.and_then(|style| {
        emphasized(
            base,
            style.contains(FontStyle::BOLD),
            style.contains(FontStyle::ITALIC),
        )
    })
}

/// `base`, the font of the surface a token is on, in bold or italic, so a
/// bold heading or an italic comment keeps the user's editor font. `None`
/// for neither, where the surface's font stands.
pub(crate) fn emphasized(base: Font, bold: bool, italic: bool) -> Option<Font> {
    (bold || italic).then_some(Font {
        weight: if bold {
            font::Weight::Bold
        } else {
            base.weight
        },
        style: if italic {
            font::Style::Italic
        } else {
            base.style
        },
        ..base
    })
}

/// The part a token plays, which decides its colour in a generated palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Keywords, storage and modifiers, tags, and `self`: ANSI magenta.
    Keyword,
    /// Function and macro names, where defined and where called, and the
    /// commands a shell script runs: blue.
    Function,
    /// Types, classes and builtins: cyan.
    Type,
    /// Numbers and constants: yellow.
    Constant,
    /// Strings: green.
    String,
    /// Comments: the foreground mixed toward the background, in italic.
    Comment,
    /// Symbolic operators, which read with the punctuation around them in
    /// the foreground rather than as keywords. A word operator, such as `as`
    /// or `typeof`, is a keyword; see [`style_token`].
    Plain,
    /// Invalid code: red.
    Invalid,
}

/// Which scopes take each role, most general first. syntect scores a
/// selector by how deep in a token's scopes it matches and how much of the
/// scope it names, so a narrower rule below wins over a broader one above:
/// a symbolic operator is `keyword.operator` but not a keyword, while a word
/// operator, which [`style_token`] scopes `keyword.operator.word`, is one
/// again. Punctuation has no rule, so a string's quotes and a comment's marks
/// take their string's and comment's colour, and everything else stays in
/// the foreground.
const RULES: &[(Role, &str)] = &[
    (
        Role::Keyword,
        "keyword, storage, entity.name.tag, variable.language",
    ),
    (Role::Plain, "keyword.operator"),
    (Role::Keyword, "keyword.operator.word"),
    (
        Role::Function,
        "entity.name.function, support.function, variable.function, support.macro",
    ),
    // Rust scopes a primitive type as plain `storage.type`, as it does `let`,
    // so a primitive is told by where it stands: in a signature, a generic
    // argument or a type definition.
    (
        Role::Type,
        "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, \
         entity.name.union, entity.name.trait, entity.name.interface, \
         entity.other.inherited-class, support.type, support.class, support.function.builtin, \
         meta.function.parameters.rust storage.type.rust, \
         meta.function.return-type.rust storage.type.rust, meta.generic.rust storage.type.rust, \
         meta.struct.rust storage.type.rust, meta.enum.rust storage.type.rust",
    ),
    (
        Role::Constant,
        "constant, support.constant, entity.name.constant, entity.other.attribute-name",
    ),
    (Role::String, "string, markup.inserted, markup.raw"),
    (Role::Comment, "comment"),
    (Role::Invalid, "invalid, markup.deleted"),
];

/// The syntax palette generated from a terminal `palette`; see [`Role`] for
/// which colour each part of code takes.
pub(crate) fn from_palette(palette: &TerminalPalette) -> Theme {
    let foreground = color(palette.foreground);
    let background = color(palette.background);
    let ansi = |index: usize| color(palette.ansi[index]);
    let style = |role| {
        let (foreground, font_style) = match role {
            Role::Keyword => (ansi(5), None),
            Role::Function => (ansi(4), None),
            Role::Type => (ansi(6), None),
            Role::Constant => (ansi(3), None),
            Role::String => (ansi(2), None),
            Role::Comment => (mix(foreground, background, 0.45), Some(FontStyle::ITALIC)),
            Role::Plain => (foreground, None),
            Role::Invalid => (ansi(1), None),
        };
        StyleModifier {
            foreground: Some(foreground),
            background: None,
            font_style,
        }
    };
    let mut scopes: Vec<ThemeItem> = RULES
        .iter()
        .map(|&(role, selectors)| ThemeItem {
            scope: selectors.parse().expect("the rules' selectors parse"),
            style: style(role),
        })
        .collect();
    // Prose in a Markdown diff keeps the foreground; only its marks of
    // emphasis carry over, as weight and slant.
    for (selectors, font_style) in [
        ("markup.heading", FontStyle::BOLD),
        ("markup.bold", FontStyle::BOLD),
        ("markup.italic", FontStyle::ITALIC),
    ] {
        scopes.push(ThemeItem {
            scope: selectors
                .parse::<ScopeSelectors>()
                .expect("the markup selectors parse"),
            style: StyleModifier {
                foreground: None,
                background: None,
                font_style: Some(font_style),
            },
        });
    }
    Theme {
        name: None,
        author: None,
        settings: ThemeSettings {
            foreground: Some(foreground),
            background: Some(background),
            caret: Some(color(palette.cursor)),
            ..ThemeSettings::default()
        },
        scopes,
    }
}

fn color(color: ThemeColor) -> Color {
    let (r, g, b) = color.rgb();
    Color { r, g, b, a: 0xff }
}

/// `from` moved `amount` of the way toward `to`.
fn mix(from: Color, to: Color, amount: f32) -> Color {
    let channel = |from: u8, to: u8| {
        (f32::from(from) + (f32::from(to) - f32::from(from)) * amount).round() as u8
    };
    Color {
        r: channel(from.r, to.r),
        g: channel(from.g, to.g),
        b: channel(from.b, to.b),
        a: 0xff,
    }
}

#[cfg(test)]
mod tests {
    use two_face::re_exports::syntect::{highlighting::Highlighter, parsing};

    use super::*;
    use crate::terminal::TerminalTheme;

    fn style(theme: &Theme, scopes: &str) -> StyleModifier {
        let stack: Vec<parsing::Scope> = scopes
            .split_whitespace()
            .map(|scope| parsing::Scope::new(scope).unwrap())
            .collect();
        Highlighter::new(theme).style_mod_for_stack(&stack)
    }

    #[test]
    fn a_generated_palette_colours_each_part_of_code_from_the_terminal_palette() {
        let palette = TerminalTheme::Dracula.palette();
        let theme = from_palette(&palette);
        let ansi = |index: usize| Some(color(palette.ansi[index]));
        let foreground = color(palette.foreground);
        let background = color(palette.background);
        for (scopes, expected) in [
            ("source.rust keyword.control.rust", ansi(5)),
            ("source.rust storage.modifier.rust", ansi(5)),
            ("source.python variable.language.python", ansi(5)),
            (
                "source.rust meta.function.rust entity.name.function.rust",
                ansi(4),
            ),
            (
                "source.python meta.function-call.python variable.function.python",
                ansi(4),
            ),
            ("source.rust support.macro.rust", ansi(4)),
            ("source.rust entity.name.struct.rust", ansi(6)),
            ("source.ts support.type.primitive.ts", ansi(6)),
            ("source.python support.function.builtin.python", ansi(6)),
            ("source.rust constant.numeric.integer.decimal.rust", ansi(3)),
            ("source.python constant.language.python", ansi(3)),
            ("source.rust string.quoted.double.rust", ansi(2)),
            (
                "source.rust string.quoted.double.rust punctuation.definition.string.begin.rust",
                ansi(2),
            ),
            ("source.rust invalid.illegal.rust", ansi(1)),
            (
                "source.rust keyword.operator.assignment.rust",
                Some(foreground),
            ),
            (
                "source.python keyword.operator.logical.python keyword.operator.word",
                ansi(5),
            ),
            ("source.rust punctuation.separator.rust", None),
            ("source.rust variable.other.rust", None),
        ] {
            assert_eq!(style(&theme, scopes).foreground, expected, "{scopes}");
        }
        let comment = style(
            &theme,
            "source.rust comment.line.double-slash.rust punctuation.definition.comment.rust",
        );
        assert_eq!(comment.foreground, Some(mix(foreground, background, 0.45)));
        assert_eq!(comment.font_style, Some(FontStyle::ITALIC));
        assert_eq!(theme.settings.foreground, Some(foreground));
        assert_eq!(theme.settings.background, Some(background));
    }

    #[test]
    fn comments_sit_between_the_foreground_and_the_background() {
        let mixed = mix(
            Color {
                r: 0xf8,
                g: 0xf8,
                b: 0xf2,
                a: 0xff,
            },
            Color {
                r: 0x28,
                g: 0x2a,
                b: 0x36,
                a: 0xff,
            },
            0.45,
        );
        assert_eq!((mixed.r, mixed.g, mixed.b), (154, 155, 157));
    }

    #[test]
    fn match_app_uses_a_named_app_themes_palette_and_the_tone_otherwise() {
        let bundled = |name: &str| ThemeSet::load_defaults().themes[name].scopes.len();
        for dark in [false, true] {
            for app in AppTheme::ALL {
                let theme = syntect_theme(SyntaxTheme::App(app), dark);
                match app.terminal_theme() {
                    Some(terminal) => {
                        let palette = terminal.palette();
                        assert_eq!(
                            theme.settings.background,
                            Some(color(palette.background)),
                            "{app:?}"
                        );
                        // Built once: asking again finds the same palette.
                        assert!(std::ptr::eq(
                            theme,
                            syntect_theme(SyntaxTheme::App(app), !dark)
                        ));
                    }
                    None => assert!(std::ptr::eq(theme, syntect_theme(SyntaxTheme::Auto, dark))),
                }
            }
        }
        assert_eq!(
            syntect_theme(SyntaxTheme::Auto, true).scopes.len(),
            bundled("base16-ocean.dark")
        );
        assert_eq!(
            syntect_theme(SyntaxTheme::Auto, false).scopes.len(),
            bundled("InspiredGitHub")
        );
        assert!(std::ptr::eq(
            syntect_theme(SyntaxTheme::Mocha, false),
            syntect_theme(SyntaxTheme::Mocha, true)
        ));
    }

    /// Real code in the languages agents write most, coloured through the
    /// bundled grammars: each listed token takes its role's colour.
    #[test]
    fn generated_palettes_colour_rust_typescript_python_and_shell() {
        let palette = TerminalTheme::Dracula.palette();
        let theme = from_palette(&palette);
        let ansi = |index: usize| Some(color(palette.ansi[index]));
        let (keyword, function, kind, constant, string, plain) =
            (ansi(5), ansi(4), ansi(6), ansi(3), ansi(2), None);
        let comment = Some(mix(
            color(palette.foreground),
            color(palette.background),
            0.45,
        ));
        let samples: &[(&str, &str, &[(&str, Option<Color>)])] = &[
            (
                "rs",
                "// note\npub fn parse(input: &str) -> Option<u32> {\n    let count = 42;\n    println!(\"{count}\");\n    Some(count)\n}\nstruct Point {\n    x: i64,\n}\n",
                &[
                    ("note", comment),
                    ("pub", keyword),
                    ("fn", keyword),
                    ("parse", function),
                    ("str", kind),
                    ("Option", kind),
                    ("u32", kind),
                    ("let", keyword),
                    ("count", plain),
                    ("42", constant),
                    ("println!", function),
                    ("\"", string),
                    ("struct", keyword),
                    ("Point", kind),
                    ("i64", kind),
                ],
            ),
            (
                "ts",
                "// note\nexport async function load(id: string): Promise<number> {\n  const value = await fetch(`/items/${id}`);\n  return 42;\n}\nclass Store extends Base {}\n",
                &[
                    ("note", comment),
                    ("export", keyword),
                    ("function", keyword),
                    ("load", function),
                    ("string", kind),
                    ("const", keyword),
                    ("value", plain),
                    ("await", keyword),
                    ("fetch", function),
                    ("42", constant),
                    ("class", keyword),
                    ("Store", kind),
                    ("Base", kind),
                ],
            ),
            (
                "py",
                "# note\ndef parse(text: str) -> int:\n    if text and not None:\n        return len(text)\n    return 42\nclass Store(Base):\n    pass\n",
                &[
                    ("note", comment),
                    ("def", keyword),
                    ("parse", function),
                    ("str", kind),
                    ("if", keyword),
                    ("and", keyword),
                    ("None", constant),
                    ("len", kind),
                    ("42", constant),
                    ("class", keyword),
                    ("Store", kind),
                ],
            ),
            (
                "sh",
                "# note\nif [ -n \"$1\" ]; then\n  echo \"hi\" | grep -q h\nfi\nexport COUNT=42\n",
                &[
                    ("note", comment),
                    ("if", keyword),
                    ("then", keyword),
                    // Builtins and commands alike are things run.
                    ("echo", function),
                    ("grep", function),
                    ("fi", keyword),
                    ("export", keyword),
                ],
            ),
        ];
        assert_tokens(&theme, samples);
    }

    /// A word that works as an operator is a keyword in every language, even
    /// where its grammar gives it the scope of a symbol beside it, which
    /// stays in the foreground.
    #[test]
    fn word_operators_are_keywords_and_symbolic_ones_are_not() {
        let palette = TerminalTheme::Dracula.palette();
        let theme = from_palette(&palette);
        let keyword = Some(color(palette.ansi[5]));
        let symbol = Some(color(palette.foreground));
        let samples: &[(&str, &str, &[(&str, Option<Color>)])] = &[
            (
                "rs",
                "fn f(v: &[u8]) -> Option<u32> {\n    for byte in v {}\n    let n = v.len() as u32;\n    let first = v.first()?;\n    Some(n + 1)\n}\n",
                &[
                    ("in", keyword),
                    ("as", keyword),
                    ("=", symbol),
                    ("?", symbol),
                    ("+", symbol),
                ],
            ),
            (
                "js",
                "if (typeof a === 'x' && a instanceof B && 'k' in a) { delete a.k; }\nconst c = new B();\n",
                &[
                    ("typeof", keyword),
                    ("instanceof", keyword),
                    ("in", keyword),
                    ("delete", keyword),
                    ("new", keyword),
                    ("===", symbol),
                    ("&&", symbol),
                ],
            ),
            (
                "ts",
                "type K = keyof T;\nif (typeof a === 'x' && a instanceof B) {}\n",
                &[
                    ("keyof", keyword),
                    ("typeof", keyword),
                    ("instanceof", keyword),
                    ("===", symbol),
                ],
            ),
            (
                "py",
                "x = a if b and not c in d or e is None else 0\n",
                &[
                    ("and", keyword),
                    ("not", keyword),
                    ("in", keyword),
                    ("or", keyword),
                    ("is", keyword),
                    ("=", symbol),
                ],
            ),
            (
                "kt",
                "val n = x as Int\nif (n is Int && 1 in list) {}\n",
                &[
                    ("as", keyword),
                    ("is", keyword),
                    ("in", keyword),
                    ("&&", symbol),
                ],
            ),
            (
                "c",
                "int n = sizeof(int) + 1;\n",
                &[("sizeof", keyword), ("+", symbol)],
            ),
            (
                "cs",
                "var s = o as string;\nif (o is int) {}\n",
                &[("as", keyword), ("is", keyword)],
            ),
            (
                "rb",
                "x = a and not b\n",
                &[("and", keyword), ("not", keyword)],
            ),
            (
                "lua",
                "local x = a and not b or c\n",
                &[("and", keyword), ("not", keyword), ("or", keyword)],
            ),
        ];
        assert_tokens(&theme, samples);
    }

    /// Every word a bundled grammar scopes as an operator, in any language,
    /// is coloured as a keyword: the rule is the word, not its scope's name,
    /// which no list of names could keep up with.
    #[test]
    fn every_grammars_word_operators_are_keywords() {
        use two_face::re_exports::syntect::parsing::{Regex, Region, syntax_definition::Pattern};
        let palette = TerminalTheme::Dracula.palette();
        let theme = from_palette(&palette);
        let highlighter = Highlighter::new(&theme);
        let keyword = Some(color(palette.ansi[5]));
        let operator = Scope::new("keyword.operator").unwrap();
        let builder = two_face::syntax::extra_no_newlines().into_builder();
        let mut checked = std::collections::BTreeSet::new();
        let mut failures = Vec::new();
        for syntax in builder.syntaxes() {
            for pattern in syntax
                .contexts
                .values()
                .flat_map(|context| &context.patterns)
            {
                let Pattern::Match(pattern) = pattern else {
                    continue;
                };
                let source = pattern.regex.regex_str();
                if Regex::try_compile(source).is_some() {
                    continue;
                }
                let regex = Regex::new(source.to_owned());
                // The words the pattern names: its runs of letters.
                let words: std::collections::BTreeSet<&str> = source
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .filter(|word| word.len() > 1)
                    .collect();
                let groups = std::iter::once((0, &pattern.scope)).chain(
                    pattern
                        .captures
                        .iter()
                        .flatten()
                        .map(|(group, scopes)| (*group, scopes)),
                );
                for (group, scopes) in groups {
                    for &scope in scopes.iter().filter(|scope| operator.is_prefix_of(**scope)) {
                        for word in &words {
                            // A word the pattern matches as the operator,
                            // not a letter escape or a lookaround's.
                            let text = format!(" {word} x");
                            let mut region = Region::new();
                            let matches = [0, 1].into_iter().any(|start| {
                                regex.search(&text, start, text.len(), Some(&mut region))
                                    && region.pos(group) == Some((1, 1 + word.len()))
                            });
                            if !matches {
                                continue;
                            }
                            let mut stack = vec![syntax.scope, scope];
                            let style = style_token(&mut stack, word, |scopes| {
                                highlighter.style_mod_for_stack(scopes)
                            });
                            if style.foreground != keyword {
                                failures.push(format!("{}: {word:?} as {scope}", syntax.name));
                            }
                            checked.insert((syntax.name.as_str(), *word));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        for expected in [("Rust", "as"), ("Rust", "in"), ("JavaScript", "typeof")] {
            assert!(checked.contains(&expected), "{expected:?} was not checked");
        }
    }

    /// Checks that each listed token of each sample, coloured through its
    /// bundled grammar as every surface colours code, takes its colour.
    fn assert_tokens(theme: &Theme, samples: &[(&str, &str, &[(&str, Option<Color>)])]) {
        let highlighter = Highlighter::new(theme);
        let lease = crate::diff_view::syntax_lease();
        let mut failures = Vec::new();
        for (token, code, expected) in samples {
            let syntax = lease.syntaxes().find_syntax_by_token(token).unwrap();
            let mut state = parsing::ParseState::new(syntax);
            let mut stack = parsing::ScopeStack::new();
            // Each token's colour and scopes, by its text.
            let mut seen: Vec<(String, Option<Color>, String)> = Vec::new();
            for line in code.lines() {
                let ops = state.parse_line(line, lease.syntaxes()).unwrap();
                let mut start = 0;
                for (end, op) in ops
                    .iter()
                    .map(|(end, op)| (*end, Some(op)))
                    .chain(std::iter::once((line.len(), None)))
                {
                    if start < end {
                        let text = &line[start..end];
                        let (style, scopes) = style_token(&mut stack.scopes, text, |scopes| {
                            let names = scopes
                                .iter()
                                .map(|scope| scope.build_string())
                                .collect::<Vec<_>>()
                                .join(" ");
                            (highlighter.style_mod_for_stack(scopes), names)
                        });
                        seen.push((text.to_owned(), style.foreground, scopes));
                    }
                    if let Some(op) = op {
                        stack.apply(op).unwrap();
                    }
                    start = end;
                }
            }
            for (text, colour) in expected.iter() {
                let found = seen
                    .iter()
                    .find(|(seen, ..)| seen.trim() == *text || seen.trim_start() == *text);
                let Some((_, actual, scopes)) = found else {
                    panic!("{token}: no token {text:?} in {seen:#?}");
                };
                if actual != colour {
                    failures.push(format!("{token}: {text:?} is {scopes}"));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
