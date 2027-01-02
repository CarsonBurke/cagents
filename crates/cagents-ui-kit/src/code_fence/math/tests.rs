use super::*;
use crate::code_fence::{parse, parse_with_lines};

/// Made up, and written as a report is: formulas in a numbered list, in bold
/// text, beside inline code and in nested bullets.
const REPORT: &str = r"1. **Result for $T\to\infty$:** with shrinkage ($r = \sigma_{\text{err}}/\sigma_Q$), $\mathbb{E}[1/P\mid \hat P=p] \sim 1/(\rho^2 p)$ keeps a $1/p$ pole.
2. **Why fixed $T$ fails:** via `ratio` $= G(1/2)/G(1)$, the number $\kappa_{\text{step}} = \frac{2\,\text{ratio}-1}{2\,\text{ratio}-0.5}$ gives `8M` ($0.398 \to +8.1\%$).
3. **Kernel (`Name`):**
   - Mapping `rank`'s value $p$ to $z = \mathrm{clamp}(\Phi^{-1}(1-p), -4, 4)$ fixes it.
     - Lower tail: $\lambda_- = \max(\sqrt{\varepsilon/2},\; 0.65\,\kappa_{\text{step}})$
";

/// The texts of `items` in reading order, each with `[…]` around a formula
/// in its line, `[[…]]` around one that is a block, and `{…}` around code.
fn shown(items: &[Item]) -> Vec<String> {
    fn text(text: &Text) -> String {
        text.runs()
            .map(|run| match run.drawn.as_ref().and_then(Written::of) {
                Some(written) if written.formula.display => format!("[[{}]]", written.source()),
                Some(written) => format!("[{}]", written.source()),
                None if run.code => format!("{{{}}}", run.text),
                None => run.text,
            })
            .collect()
    }
    fn read(items: &[Item], texts: &mut Vec<String>) {
        for item in items {
            match item {
                Item::Paragraph(shown) | Item::Heading(_, shown) => texts.push(text(shown)),
                Item::Image { alt, .. } => texts.push(text(alt)),
                Item::CodeBlock { code, .. } => texts.push(format!("{{{code}}}")),
                Item::Quote(items) => read(items, texts),
                Item::List { bullets, .. } => {
                    for bullet in bullets {
                        let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
                        read(items, texts);
                    }
                }
                Item::Table { columns, rows } => {
                    for column in columns {
                        read(&column.header, texts);
                    }
                    for cell in rows.iter().flat_map(|row| &row.cells) {
                        read(cell, texts);
                    }
                }
                Item::Rule => {}
            }
        }
    }
    let mut texts = Vec::new();
    read(items, &mut texts);
    texts
}

fn parsed(source: &str) -> Vec<String> {
    shown(&parse(source))
}

#[test]
fn a_reports_formulas_are_all_drawn() {
    let texts = parsed(REPORT);
    assert_eq!(
        texts[0],
        r"Result for [$T\to\infty$]: with shrinkage ([$r = \sigma_{\text{err}}/\sigma_Q$]), [$\mathbb{E}[1/P\mid \hat P=p] \sim 1/(\rho^2 p)$] keeps a [$1/p$] pole."
    );
    let formulas = REPORT.matches('$').count() / 2;
    assert_eq!(texts.concat().matches("[$").count(), formulas);
    let (with_lines, lines) = parse_with_lines(REPORT);
    assert_eq!(shown(&with_lines), texts);
    assert_eq!(lines.as_ref(), [1..=5]);
}

#[test]
fn every_delimiter_is_read_and_kept() {
    assert_eq!(
        parsed("One $a_1$, two \\(b_2\\).\n\n$$c_3$$\n\n\\[d_4\\]"),
        [
            "One [$a_1$], two [\\(b_2\\)].",
            "[[$$c_3$$]]",
            "[[\\[d_4\\]]]"
        ]
    );
}

#[test]
fn formulas_are_drawn_in_headings_tables_quotes_and_links() {
    assert_eq!(
        parsed("## Rate $\\eta$\n\n> For *any $x$* here.\n\n[The $k$ page](https://example.test)"),
        ["Rate [$\\eta$]", "For any [$x$] here.", "The [$k$] page"]
    );
    assert_eq!(
        parsed("| Name | $\\sigma$ |\n|---|---|\n| $$x^2$$ | \\(y\\) |\n"),
        ["Name", "[$\\sigma$]", "[$$x^2$$]", "[\\(y\\)]"],
        "a cell has no room for a block"
    );
    let items = parse("[$k$](https://example.test)");
    let Item::Paragraph(text) = &items[0] else {
        panic!("expected a paragraph");
    };
    let run = text.runs().next().unwrap();
    assert!(run.drawn.is_some());
    assert_eq!(run.link.as_deref(), Some("https://example.test"));
}

#[test]
fn prices_shell_variables_and_code_stay_as_written() {
    for text in [
        "It costs $5 to $10.",
        "Set $PATH:$HOME first.",
        "Use ${name}$(date) here.",
        "One dollar $ alone.",
    ] {
        assert_eq!(parsed(text), [text]);
        assert_eq!(shown(&parse_with_lines(text).0), [text]);
    }
    assert_eq!(parsed("Run `echo $a$` now."), ["Run {echo $a$} now."]);
    assert_eq!(
        parsed("```sh\necho $a$ \\(b\\)\n```"),
        ["{echo $a$ \\(b\\)\n}"]
    );
}

/// The parser pairs the dollar signs of two prices as math, which hid the
/// Markdown and the formulas between them.
#[test]
fn text_between_prices_is_still_markdown() {
    for (source, expected) in [
        (
            "It costs $5 to $10, with `$HOME` and $PATH:$HOME as written.",
            "It costs $5 to $10, with {$HOME} and $PATH:$HOME as written.",
        ),
        ("From $5 to **$10** now.", "From $5 to $10 now."),
        (
            "It costs $5 for $x$ of them.",
            "It costs $5 for [$x$] of them.",
        ),
        ("$1-$2-$3-$4-$5-$6-$7-$8 `c`", "$1-$2-$3-$4-$5-$6-$7-$8 {c}"),
        (
            "Already \\$5 or $6, and $y$.",
            "Already $5 or $6, and [$y$].",
        ),
    ] {
        assert_eq!(parsed(source), [expected]);
        assert_eq!(shown(&parse_with_lines(source).0), [expected]);
    }
    let Item::Paragraph(text) = &parse("From $5 to **$10** now.")[0] else {
        panic!("expected a paragraph");
    };
    let strong: String = text
        .runs()
        .filter(|run| run.strong)
        .map(|run| run.text)
        .collect();
    assert_eq!(strong, "$10");
    // Every line is still counted where it was written.
    let (_, lines) = parse_with_lines("$5 or `$6`\n\n$$\na\n$$\n\n$1 to $2");
    assert_eq!(lines.as_ref(), [1..=1, 3..=5, 7..=7]);
}

/// `\(` after a price stayed as Markdown reads it, without its backslash, and
/// a price before a bracket could pair with the dollar sign it is handed over in.
#[test]
fn formulas_in_tex_delimiters_are_read_beside_prices() {
    for (source, expected) in [
        ("$5 to \\(x\\) and $10.", "$5 to [\\(x\\)] and $10."),
        ("$5-$10 (\\(x\\)).", "$5-$10 ([\\(x\\)])."),
        ("Only $5 (\\(x\\)).", "Only $5 ([\\(x\\)])."),
        ("$5 or `$6`\n(\\(x\\))", "$5 or {$6} ([\\(x\\)])"),
        ("> $5 or\n> (\\(x\\))", "$5 or ([\\(x\\)])"),
        (
            "$5-$x$ (\\(y\\)), $6 (\\(z\\))",
            "$5-[$x$] ([\\(y\\)]), $6 ([\\(z\\)])",
        ),
        (
            "$PATH:$HOME is \"\\(x\\)\".",
            "$PATH:$HOME is \"[\\(x\\)]\".",
        ),
    ] {
        assert_eq!(parsed(source), [expected], "{source:?}");
        assert_eq!(shown(&parse_with_lines(source).0), [expected]);
    }
    let (items, lines) = parse_with_lines("It costs $5:\n\\[\na\n\\]\nin all.");
    assert_eq!(
        shown(&items),
        ["It costs $5:", "[[\\[\na\n\\]]]", "in all."]
    );
    assert_eq!(lines.as_ref(), [1..=1, 2..=4, 5..=5]);
    for (source, expected) in [
        // A price with no math after it is left as it was written.
        ("$5 \\(x\\) at $6", "\\$5 $\\(x\\)$ at $6"),
        // Within a formula the delimiters are its own.
        ("$a \\(b\\) c$ at $5", "$a \\(b\\) c$ at $5"),
    ] {
        assert_eq!(readable(source, markdown::OPTIONS), expected);
    }
}

/// The chat reads an answer's dollar signs a line at a time, before there is
/// anything for the parser to read, and finds the same math in it.
#[test]
fn the_chat_pairs_dollar_signs_as_the_parser_does() {
    const CHARACTERS: &[u8] = b"$5x -{}";
    let options = markdown::OPTIONS | Options::ENABLE_MATH;
    let math = |text: &str| -> Vec<String> {
        Parser::new_ext(text, options)
            .filter_map(|event| match event {
                Event::InlineMath(tex) => Some(format!("${tex}$")),
                Event::DisplayMath(tex) => Some(format!("$${tex}$$")),
                _ => None,
            })
            .collect()
    };
    for length in 1..=5 {
        for index in 0..CHARACTERS.len().pow(length) {
            let signs: String = (0..length)
                .map(|place| index / CHARACTERS.len().pow(place) % CHARACTERS.len())
                .map(|character| char::from(CHARACTERS[character]))
                .collect();
            let body = format!("a {signs}$x$ b");
            assert_eq!(
                math(&markdown_source::rewrite(&body)),
                math(&readable(&body, markdown::OPTIONS)),
                "{body:?}"
            );
        }
    }
}

#[test]
fn a_formula_that_cannot_be_drawn_shows_its_tex_and_no_other_is_affected() {
    assert_eq!(
        parsed("A $\\notacommand{x}$ beside $y$.\n\n$$\\alsonot$$\n\n\\(\\nor{this}\\)"),
        [
            "A {$\\notacommand{x}$} beside [$y$].",
            "{$$\\alsonot$$}",
            "{\\(\\nor{this}\\)}",
        ]
    );
}

#[test]
fn display_math_is_a_block_wherever_it_was_written() {
    assert_eq!(
        parsed(
            "So $$a+b$$ holds.\n\n- Then:\n  $$\n  c\n  = d\n  $$\n  after\n\n> \\[\n> e\n> \\]"
        ),
        [
            "So",
            "[[$$a+b$$]]",
            "holds.",
            "Then:",
            "[[$$\nc\n= d\n$$]]",
            "after",
            "[[\\[\ne\n\\]]]",
        ]
    );
}

#[test]
fn each_block_keeps_the_lines_it_was_written_on() {
    let source = "# Top\n\nBefore\n$$\na\n= b\n$$\nafter\nit.\n\n\\[ c \\]\n\nEnd $d$\n";
    let (items, lines) = parse_with_lines(source);
    assert_eq!(
        shown(&items),
        [
            "Top",
            "Before",
            "[[$$\na\n= b\n$$]]",
            "after it.",
            "[[\\[ c \\]]]",
            "End [$d$]",
        ]
    );
    assert_eq!(
        lines.as_ref(),
        [1..=1, 3..=3, 4..=7, 8..=9, 11..=11, 13..=13]
    );
    let (_, crlf) = parse_with_lines(&source.replace('\n', "\r\n"));
    assert_eq!(crlf, lines);
}

#[test]
fn display_math_in_brackets_leaves_its_neighbours_their_lines() {
    let source = "before\n\\[\nc\n\\]\nafter\n\\[ d \\]\nend";
    let (items, lines) = parse_with_lines(source);
    assert_eq!(
        shown(&items),
        ["before", "[[\\[\nc\n\\]]]", "after", "[[\\[ d \\]]]", "end"]
    );
    assert_eq!(lines.as_ref(), [1..=1, 2..=4, 5..=5, 6..=6, 7..=7]);
}

/// The parser says what is code: its text is the file's, wherever it is
/// nested and however it is indented.
#[test]
fn code_in_lists_and_quotes_stays_as_written() {
    for (source, expected) in [
        ("- Run:\n\n      grep '\\(a_1\\)' f", "grep '\\(a_1\\)' f"),
        (
            "> Run:\n>\n>     PS1=\"\\[\\e[0m\\]\"\n>\n> End",
            "PS1=\"\\[\\e[0m\\]\"",
        ),
        ("1. A\n   - B\n\n         \\(a_1\\)", "\\(a_1\\)"),
        ("- Run:\n\n\t  \\(a_1\\)", "\\(a_1\\)"),
        ("-     \\(a_1\\)", "\\(a_1\\)"),
        ("> - Run:\n>\n>       \\(a_1\\)", "\\(a_1\\)"),
        ("- Run:\n\n  ```\n  \\(a_1\\)\n  ```", "\\(a_1\\)"),
        ("- Run:\n\n      a\n\n      \\(a_1\\)", "a\n\n\\(a_1\\)"),
    ] {
        for items in [parse(source), parse_with_lines(source).0] {
            let texts = shown(&items);
            // The parser runs indented code into the paragraph after it.
            let text = texts.concat();
            assert!(
                text.contains(expected) && !text.contains('$'),
                "{source:?} read as {texts:?}"
            );
        }
    }
}

#[test]
fn indented_text_that_is_not_code_still_has_its_math() {
    for source in [
        // It continues the paragraph.
        "- Then\n      \\(a_1\\)",
        "> Then\n      \\(a_1\\)",
        // It is the item's own text.
        "10. Then\n\n    \\(a_1\\)",
        // What looks like a fence is code itself, and opens nothing.
        "- Run:\n\n      ```\n\n  \\(a_1\\)",
        // The fence ended with its item.
        "- ```\n  a\n\n\\(a_1\\)",
    ] {
        let texts = shown(&parse(source));
        assert!(
            texts.last().unwrap().ends_with("[\\(a_1\\)]"),
            "{source:?} read as {texts:?}"
        );
    }
}

/// Only an answer's Markdown is rewritten beyond its math.
#[test]
fn the_rest_of_a_document_reads_as_it_did_without_math() {
    let plain = "---\ntitle: T\n---\n\n    indented\n\nA <b>tag</b> here.\n";
    let (items, _) = parse_with_lines(plain);
    let (with_math, _) = parse_with_lines(&format!("{plain}\n\\(x\\)\n"));
    let texts = shown(&with_math);
    assert_eq!(texts.last().unwrap(), "[\\(x\\)]");
    assert_eq!(texts[..texts.len() - 1], shown(&items));
}

/// Each delimiter that opens nothing is read past once, not to the end of
/// its line, which took minutes on a line this long.
#[test]
fn a_long_line_of_unclosed_delimiters_is_read_once() {
    for unclosed in [" \\(", " \\[", "(\\("] {
        let source = unclosed.repeat(200_000);
        let start = std::time::Instant::now();
        let read = readable(&source, markdown::OPTIONS);
        assert_eq!(read, source);
        assert!(start.elapsed().as_secs() < 20, "{unclosed:?}");
    }
    // The last one that opens is the one that closes, however long it is.
    let long = "a_1".to_owned() + &"{}".repeat(1500);
    assert_eq!(
        readable(
            &format!("An \\(open one, then \\({long}\\)."),
            markdown::OPTIONS
        ),
        format!("An \\(open one, then $\\({long}\\)$.")
    );
}

/// Opening a long document full of math, against the same one with its
/// formulas set as code: `cargo test … -- --ignored --nocapture`.
#[test]
#[ignore = "performance measurement; run with --ignored --nocapture"]
fn measure_a_document_full_of_math() {
    let document = |open: &str, close: &str| -> String {
        (0..200)
            .map(|round| {
                format!(
                    "Step {round}: {open}\\mathbb{{E}}[r_{{{round}}}]{close} where \
                     {open}a_t \\sim \\pi_\\Phi(\\mathcal{{H}}_{{1:t}}) + {round}{close}, and \
                     {open}\\frac{{n(n+1)}}{{{round}}}{close} grows.\n\n"
                )
            })
            .collect()
    };
    let time = |markdown: &str| {
        let start = std::time::Instant::now();
        std::hint::black_box(parse_with_lines(markdown));
        start.elapsed()
    };
    let (math, code) = (document("$", "$"), document("`", "`"));
    // The faces load once in the life of the application.
    std::hint::black_box(math::typeset("x", false));
    let (first, again, baseline) = (time(&math), time(&math), time(&code));
    println!(
        "{} bytes, 600 formulas: {first:?} first, {again:?} again; as code {baseline:?}",
        math.len()
    );
}
