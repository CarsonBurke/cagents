use super::*;
use crate::chat_ui::markdown as native;
use cosmic::widget::markdown as original;

/// The paragraphs `markdown` is shown as: each one's text, and its
/// text as Copy gives it.
fn math_paragraphs(markdown: &str) -> Vec<(String, String, usize, bool)> {
    shown_paragraphs(&Content::parse(markdown))
}

fn shown_paragraphs(content: &Content) -> Vec<(String, String, usize, bool)> {
    shown_items(content.items())
}

fn shown_items(items: &[Item]) -> Vec<(String, String, usize, bool)> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Paragraph(text) | Item::Heading(_, text) => Some(text),
            _ => None,
        })
        .map(|text| {
            let plain = text.plain();
            let copied = text.inlines().map_or_else(
                || plain.to_string(),
                |inlines| inlines.copy(&plain, 0..plain.len()),
            );
            let formulas = text.inlines().map_or(0, |inlines| inlines.formulas.len());
            (
                plain.to_string(),
                copied,
                formulas,
                text.display_formula().is_some(),
            )
        })
        .collect()
}

/// An answer as the chat shows it once it has ended.
fn answer(body: &str) -> Vec<(String, String, usize, bool)> {
    math_paragraphs(&super::super::markdown_source::rewrite(body))
}

#[test]
fn bold_prices_are_shown_without_their_marks() {
    for (body, shown, formulas) in [
        ("**$20** to **$100** a month", "$20 to $100 a month", 0),
        ("**$HOME** or\n**$PATH**", "$HOME or $PATH", 0),
        ("**$20** for **$n$** units", "$20 for n units", 1),
    ] {
        let paragraphs = answer(body);
        assert_eq!(paragraphs.len(), 1, "{body:?}");
        assert_eq!(paragraphs[0].0, shown, "{body:?}");
        assert_eq!(paragraphs[0].2, formulas, "{body:?}");
    }
}

#[test]
fn tex_delimiters_are_typeset_and_copy_as_written() {
    assert_eq!(
        answer("Energy \\(E = mc^2\\) and \\( \\alpha_i \\)."),
        [(
            "Energy E = mc^2 and \\alpha_i.".to_owned(),
            "Energy \\(E = mc^2\\) and \\( \\alpha_i \\).".to_owned(),
            2,
            false
        )]
    );
    assert_eq!(
        answer("The policy \\(\\pi(a|s)\\) maximizes."),
        [(
            "The policy \\pi(a|s) maximizes.".to_owned(),
            "The policy \\(\\pi(a|s)\\) maximizes.".to_owned(),
            1,
            false
        )]
    );
    assert_eq!(
        answer("The sum\n\\[\n\\sum_{i=1}^n i\n\\]\nis quadratic."),
        [
            ("The sum".to_owned(), "The sum".to_owned(), 0, false),
            (
                "\\sum_{i=1}^n i".to_owned(),
                "\\[\n\\sum_{i=1}^n i\n\\]".to_owned(),
                1,
                true
            ),
            (
                "is quadratic.".to_owned(),
                "is quadratic.".to_owned(),
                0,
                false
            ),
        ]
    );
    assert_eq!(
        answer("Inline \\[ x^2 \\] display."),
        answer("Inline $$ x^2 $$ display.")
            .into_iter()
            .map(|(plain, copied, formulas, display)| (
                plain,
                copied.replace("$$ x^2 $$", "\\[ x^2 \\]"),
                formulas,
                display
            ))
            .collect::<Vec<_>>()
    );
    // What Markdown writers mean literally reads as it did.
    for body in [
        "Call f\\(x\\), match \\(.*\\), and escape \\( and \\).",
        "See \\[1\\] and \\[x\\] done.",
    ] {
        assert_eq!(answer(body), math_paragraphs(body), "{body:?}");
    }
}

/// Lines inside display math that Markdown would read as a list item,
/// a heading or a paragraph break stay TeX (#6655).
#[test]
fn display_math_over_lines_is_not_read_as_markdown_blocks() {
    for (body, copied) in [
        (
            "$$\n\\begin{aligned}\n- a &= b \\\\\n+ c &= d\n\\end{aligned}\n$$\n",
            "$$\n\\begin{aligned}\n- a &= b \\\\\n+ c &= d\n\\end{aligned}\n$$",
        ),
        (
            "> \\[\n> x\n> = \\frac{1}{2}\n> \\]\n",
            "\\[\nx\n= \\frac{1}{2}\n\\]",
        ),
    ] {
        let content = Content::parse(&super::super::markdown_source::rewrite(body));
        let quoted = match content.items() {
            [Item::Quote(items)] => items.as_slice(),
            items => items,
        };
        let paragraphs = shown_items(quoted);
        assert!(
            paragraphs
                .iter()
                .any(|(_, copy, formulas, display)| copy == copied && *formulas == 1 && *display),
            "{body:?}: {paragraphs:?}"
        );
    }
}

/// However the answer is cut, streaming it shows what parsing it whole
/// does, and a formula that closes is read again from where it opened.
#[test]
fn streamed_tex_delimiters_end_as_the_whole_answer_does() {
    use super::super::markdown_source::Source;
    let body = "Intro with \\(x_1\\) and a regex \\(.*\\).\n\nThen\n\\[\n- a \\\\\n+ b\n\\]\nafter \\(y\\) end\n\n$$\n# c\n$$\n";
    let whole = answer(body);
    for step in [1, 2, 3, 5, 8] {
        let mut source = Source::default();
        let mut content = Content::new();
        let mut end = 0;
        while end < body.len() {
            end = (end + step).min(body.len());
            while !body.is_char_boundary(end) {
                end += 1;
            }
            if let Some(text) = source.advance_into(&body[..end], true, &mut content) {
                content = Content::parse(&text);
            }
        }
        if let Some(text) = source.advance_into(body, false, &mut content) {
            content = Content::parse(&text);
        }
        assert_eq!(shown_paragraphs(&content), whole, "steps of {step}");
    }
}

#[test]
fn inline_math_is_typeset_in_its_line_and_copies_as_written() {
    let paragraphs = math_paragraphs("Energy is $E = mc^2$, and $\\alpha_i$ too.");
    assert_eq!(
        paragraphs,
        [(
            "Energy is E = mc^2, and \\alpha_i too.".to_owned(),
            "Energy is $E = mc^2$, and $\\alpha_i$ too.".to_owned(),
            2,
            false
        )]
    );
    let content = Content::parse("Energy is $E = mc^2$.");
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("a paragraph");
    };
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    let spans = text.spans(style);
    let formula = spans
        .iter()
        .find(|span| span.inline_box.is_some())
        .expect("the formula is laid out as a box");
    assert_eq!(formula.text.as_ref(), "E = mc^2");
    assert_eq!(formula.color.map(|color| color.a), Some(0.0));
    // A part of the formula selected copies all of it.
    let inlines = text.inlines().expect("formulas");
    assert_eq!(inlines.copy(&text.plain(), 12..14), "$E = mc^2$");
}

/// Parsing a long answer full of math, against the same answer with its
/// formulas set as code: what typesetting adds to the preparation worker.
#[test]
#[ignore = "performance measurement; run with --ignored --nocapture"]
fn measure_parsing_math() {
    let paragraph = |round: usize, open: &str, close: &str| {
        format!(
            "Step {round}: the policy maximizes {open}\\mathbb{{E}}[r_{{{round}}}]{close} where \
                 {open}a_t \\sim \\pi_\\Phi(\\mathcal{{H}}_{{1:t}}) + {round}{close}, and \
                 {open}\\frac{{n(n+1)}}{{{round}}}{close} grows.\n\n"
        )
    };
    let math = (0..300)
        .map(|round| paragraph(round, "$", "$"))
        .collect::<String>();
    let code = (0..300)
        .map(|round| paragraph(round, "`", "`"))
        .collect::<String>();
    let time = |markdown: &str| {
        let start = std::time::Instant::now();
        std::hint::black_box(Content::parse(markdown));
        start.elapsed()
    };
    let first = time(&math);
    let again = time(&math);
    let baseline = time(&code);
    println!(
        "{} bytes, 900 formulas: math {first:?} first, {again:?} cached; as code {baseline:?}",
        math.len()
    );
}

#[test]
fn prices_code_and_unclosed_dollars_are_not_math() {
    for markdown in [
        "It costs $5 and $10.",
        "From $5-$10 a month.",
        "Set $PATH:$HOME and $HOME/$USER first.",
        "Between $20,000 and $30,000",
        "Use `$x$` or `$$y$$` literally.",
        "```\n$$a^2$$\n```",
        "A lone $ sign, and $ spaced $.",
        "Still streaming $\\frac{a}{b",
    ] {
        let paragraphs = math_paragraphs(markdown);
        assert!(
            paragraphs.iter().all(|(_, _, formulas, _)| *formulas == 0),
            "{markdown:?}: {paragraphs:?}"
        );
    }
    assert_eq!(
        math_paragraphs("From $5-$10 a month.")[0].0,
        "From $5-$10 a month."
    );
    assert_eq!(
        math_paragraphs("Still streaming $\\frac{a}{b")[0].0,
        "Still streaming $\\frac{a}{b"
    );
}

#[test]
fn a_formula_streams_in_as_source_until_it_closes() {
    let mut content = Content::parse("Area is $\\pi r");
    assert_eq!(
        content.items().len(),
        1,
        "the open formula is the paragraph's text"
    );
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("a paragraph");
    };
    assert_eq!(text.plain().as_ref(), "Area is $\\pi r");
    content.push_str("^2$ exactly.");
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("a paragraph");
    };
    assert_eq!(text.plain().as_ref(), "Area is \\pi r^2 exactly.");
    assert_eq!(text.inlines().expect("a formula").formulas.len(), 1);
}

#[test]
fn display_math_is_a_block_of_its_own_wherever_it_was_written() {
    assert_eq!(
        math_paragraphs("The sum $$\\sum_{i=1}^n i$$ is quadratic."),
        [
            ("The sum".to_owned(), "The sum".to_owned(), 0, false),
            (
                "\\sum_{i=1}^n i".to_owned(),
                "$$\\sum_{i=1}^n i$$".to_owned(),
                1,
                true
            ),
            (
                "is quadratic.".to_owned(),
                "is quadratic.".to_owned(),
                0,
                false
            ),
        ]
    );
    assert_eq!(
        math_paragraphs("Objective:\n\n$$\n\\max_\\Phi \\; J\n$$\n\nwhere $J$ is the return."),
        [
            ("Objective:".to_owned(), "Objective:".to_owned(), 0, false),
            (
                "\\max_\\Phi \\; J".to_owned(),
                "$$\n\\max_\\Phi \\; J\n$$".to_owned(),
                1,
                true
            ),
            (
                "where J is the return.".to_owned(),
                "where $J$ is the return.".to_owned(),
                1,
                false
            ),
        ]
    );
    // In a heading it stays in the line, in text style.
    let paragraphs = math_paragraphs("## Bound $$O(n^2)$$");
    assert_eq!(paragraphs.len(), 1);
    assert_eq!(paragraphs[0].1, "Bound $$O(n^2)$$");
    assert_eq!((paragraphs[0].2, paragraphs[0].3), (1, false));
}

#[test]
fn display_math_in_a_tight_list_item_stays_in_its_item() {
    let content = Content::parse("- Objective: $$J = \\sum r$$\n  - where r is the reward\n");
    let Some(Item::List { bullets, .. }) = content.items().first() else {
        panic!("a list");
    };
    let shown = bullets[0]
        .items()
        .iter()
        .map(|item| match item {
            Item::Paragraph(text) => format!("paragraph {}", text.plain()),
            Item::List { bullets, .. } => format!("list of {}", bullets.len()),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        shown,
        ["paragraph Objective:", "paragraph J = \\sum r", "list of 1"]
    );
}

#[test]
fn tex_that_cannot_be_typeset_is_shown_as_code() {
    let content = Content::parse("Bad $\\notacommand{x}$ and $$\\alsonot$$ here.");
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("a paragraph");
    };
    assert_eq!(
        text.plain().as_ref(),
        "Bad $\\notacommand{x}$ and $$\\alsonot$$ here."
    );
    assert!(text.inlines().is_none());
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    let spans = text.spans(style);
    let code = spans
        .iter()
        .filter(|span| span.font == Some(style.inline_code_font))
        .map(|span| span.text.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(code, ["$\\notacommand{x}$", "$$\\alsonot$$"]);
}

#[test]
fn a_less_than_sign_escaped_for_the_parser_is_tex_again() {
    assert_eq!(unescaped("a \\< b"), "a < b");
    assert_eq!(unescaped("a \\\\\\< b"), "a \\\\< b");
    assert_eq!(unescaped("\\{a\\}"), "\\{a\\}");
    let paragraphs = math_paragraphs("If $a \\< b$ then.");
    assert_eq!(paragraphs[0].1, "If $a < b$ then.");
    assert_eq!(paragraphs[0].2, 1);
}

#[test]
fn math_in_links_and_alt_text() {
    let content = Content::parse("See [$$x^2$$](https://example.com) now.");
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("a paragraph");
    };
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    assert!(
        text.spans(style)
            .iter()
            .any(|span| span.inline_box.is_some() && span.link.is_some()),
        "display math in a link stays in the line, linked"
    );
    let paragraphs = math_paragraphs("See [$x^2$](https://example.com) now.");
    assert_eq!(paragraphs[0].2, 1);
    assert_eq!(paragraphs[0].1, "See $x^2$ now.");
    let content = Content::parse("![plot of $y = x$](plot.png)");
    let Some(Item::Image { alt, .. }) = content.items().first() else {
        panic!("an image");
    };
    assert_eq!(alt.plain().as_ref(), "plot of $y = x$");
}

macro_rules! outline {
    ($name:ident, $module:ident, $plain:expr) => {
        fn $name(items: &[$module::Item]) -> Vec<String> {
            let mut out = Vec::new();
            for item in items {
                match item {
                    $module::Item::Heading(level, text) => {
                        out.push(format!("heading {level:?} {}", ($plain)(text)))
                    }
                    $module::Item::Paragraph(text) => {
                        out.push(format!("paragraph {}", ($plain)(text)))
                    }
                    $module::Item::CodeBlock { language, code, .. } => {
                        out.push(format!("code {language:?} {code}"))
                    }
                    $module::Item::Quote(items) => {
                        out.push("quote".into());
                        out.extend($name(items));
                        out.push("/quote".into());
                    }
                    $module::Item::List { start, bullets } => {
                        out.push(format!("list {start:?}"));
                        for bullet in bullets {
                            let items = match bullet {
                                $module::Bullet::Point { items } => {
                                    out.push("bullet".into());
                                    items
                                }
                                $module::Bullet::Task { items, done } => {
                                    out.push(format!("task {done}"));
                                    items
                                }
                            };
                            out.extend($name(items));
                            out.push("/bullet".into());
                        }
                        out.push("/list".into());
                    }
                    $module::Item::Table { columns, rows } => {
                        out.push("table".into());
                        for column in columns {
                            out.push(format!("column {:?}", column.alignment));
                            out.extend($name(&column.header));
                        }
                        for row in rows {
                            out.push("row".into());
                            for cell in &row.cells {
                                out.push("cell".into());
                                out.extend($name(cell));
                            }
                        }
                        out.push("/table".into());
                    }
                    $module::Item::Image {
                        url, title, alt, ..
                    } => out.push(format!("image {url} {title} {}", ($plain)(alt))),
                    $module::Item::Rule => out.push("rule".into()),
                }
            }
            out
        }
    };
}
outline!(native_outline, native, |text: &native::Text| text
    .plain()
    .to_string());
outline!(original_outline, original, |text: &original::Text| {
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    text.spans(style)
        .iter()
        .map(|span| span.text.as_ref())
        .collect::<String>()
});

fn paragraph_text(content: &Content) -> Text {
    match content.items() {
        [Item::Paragraph(text)] => text.clone(),
        other => panic!("expected paragraph: {other:?}"),
    }
}

#[test]
fn prose_after_a_line_leading_html_break_remains_visible() {
    for (body, expected) in [
        ("<BR />\nfollowing", vec!["paragraph \nfollowing"]),
        ("<br>text\nfollowing", vec!["paragraph \ntext following"]),
        ("one<br>\nfollowing", vec!["paragraph one\nfollowing"]),
        ("one\n<br>\nfollowing", vec!["paragraph one \nfollowing"]),
        ("<br>\r\n<br>\r\nfollowing", vec!["paragraph \n\nfollowing"]),
        (
            "## Notes\n<br>\nfollowing",
            vec!["heading H2 Notes", "paragraph \nfollowing"],
        ),
        (
            "```\ncode\n```\n<br>\nfollowing",
            vec!["code None code\n", "paragraph \nfollowing"],
        ),
        (
            "***\n<br>\nfollowing",
            vec!["rule", "paragraph \nfollowing"],
        ),
        (
            "Notes\n=====\n<br>\nfollowing",
            vec!["heading H1 Notes", "paragraph \nfollowing"],
        ),
        (
            "- a\n- <br>\n  following",
            vec![
                "list None",
                "bullet",
                "paragraph a",
                "/bullet",
                "bullet",
                "paragraph following",
                "/bullet",
                "/list",
            ],
        ),
        (
            "para\n> <br>\n> following",
            vec!["paragraph para", "quote", "paragraph following", "/quote"],
        ),
        (
            "para\n>\t<br>\n> following",
            vec!["paragraph para", "quote", "paragraph following", "/quote"],
        ),
        (
            "> a\n>\n> <br>\n> following",
            vec!["quote", "paragraph a", "paragraph \nfollowing", "/quote"],
        ),
        (
            "- > <br>\n  > following",
            vec![
                "list None",
                "bullet",
                "quote",
                "paragraph following",
                "/quote",
                "/bullet",
                "/list",
            ],
        ),
        (
            "- [x] <br>\n  following",
            vec![
                "list None",
                "task true",
                "paragraph following",
                "/bullet",
                "/list",
            ],
        ),
        // A break opening an item or a quote would leave its first line
        // empty, so the text starts beside the bullet or quote bar, also
        // when it continues lazily or on the break's own line.
        (
            "- <br>\nfollowing",
            vec![
                "list None",
                "bullet",
                "paragraph following",
                "/bullet",
                "/list",
            ],
        ),
        (
            "- <br>text\n  following",
            vec![
                "list None",
                "bullet",
                "paragraph text following",
                "/bullet",
                "/list",
            ],
        ),
        (
            "> <br>\nfollowing",
            vec!["quote", "paragraph following", "/quote"],
        ),
        (
            "- one\n\n  <br>\n  following",
            vec![
                "list None",
                "bullet",
                "paragraph one",
                "paragraph \nfollowing",
                "/bullet",
                "/list",
            ],
        ),
        // Only the item's or quote's own first line loses its break.
        (
            "- ```\n  x\n  ```\n  <br>\n  following",
            vec![
                "list None",
                "bullet",
                "code None x\n",
                "paragraph \nfollowing",
                "/bullet",
                "/list",
            ],
        ),
        (
            "-\n\n<br>\nfollowing",
            vec![
                "list None",
                "bullet",
                "/bullet",
                "/list",
                "paragraph \nfollowing",
            ],
        ),
        (
            ">\n\n<br>\nfollowing",
            vec!["quote", "/quote", "paragraph \nfollowing"],
        ),
        (
            "-    ## Notes\n      <br>\n     following",
            vec![
                "list None",
                "bullet",
                "heading H2 Notes",
                "paragraph \nfollowing",
                "/bullet",
                "/list",
            ],
        ),
        (
            "> - ## Notes\n>     <br>\n>   following",
            vec![
                "quote",
                "list None",
                "bullet",
                "heading H2 Notes",
                "paragraph \nfollowing",
                "/bullet",
                "/list",
                "/quote",
            ],
        ),
    ] {
        let source = super::super::markdown_source::rewrite(body);
        assert_eq!(
            native_outline(Content::parse(&source).items()),
            expected,
            "{body:?}"
        );
    }
}

#[test]
fn direct_parser_runs_match_owned_span_linking_and_image_text() {
    let span = |text: &str, strong, code, link: Option<Uri>| Span::Standard {
        text: text.into(),
        strikethrough: false,
        link,
        strong,
        emphasis: false,
        code,
    };
    let cases = [
        vec![
            span("ordinary prefix ", false, false, None),
            span("src/first.rs:12", false, true, None),
            span(" then https://example.test/λ ", false, false, None),
            span("src/last.rs:8", false, true, None),
            span("", true, false, None),
        ],
        vec![
            span("https://exa", false, false, None),
            span("mple.test/λ", false, false, None),
        ],
        vec![
            span("", false, false, None),
            span("λ café ", true, false, None),
            span("src/lib.rs:12", false, true, None),
            span("", true, false, None),
        ],
        vec![
            span(
                "https://example.test",
                false,
                false,
                Some("app://explicit".into()),
            ),
            span(" /tmp/λ.rs:8", false, false, None),
        ],
    ];
    for spans in cases {
        for linkify in [false, true] {
            let expected = Text::new(if linkify {
                linked(spans.clone().into_iter())
            } else {
                spans.clone()
            });
            let mut builder = SpanBuffer::default();
            for Span::Standard {
                text,
                strikethrough,
                link,
                strong,
                emphasis,
                code,
            } in spans.clone()
            {
                builder.push(
                    text.into(),
                    Attributes {
                        strikethrough,
                        strong,
                        emphasis,
                        code,
                    },
                    link,
                );
            }
            let actual = builder.finish(linkify);
            assert_eq!(
                format!("{:?}", actual.semantic_spans()),
                format!("{:?}", expected.semantic_spans())
            );
            assert_eq!(actual.plain(), expected.plain());
            assert!(builder.is_empty());
        }
    }
}

#[test]
fn cold_parsed_graph_and_document_clone_keep_compact_unstyled_text() {
    let source =
        "paragraph **λ linked [text](https://example.test)**\n\n![alt](image.png \"title\")\n\n"
            .repeat(1024);
    let content = Content::parse(&source);
    assert!(content.items().len() >= 2048);
    let Item::Paragraph(first) = &content.items()[0] else {
        panic!("real parsed paragraph")
    };
    let materialized = materialized_bytes();
    let cloned = content.clone();
    // As the application's prose documents take their items.
    let document = content.items().to_vec();
    assert_eq!(
        materialized_bytes(),
        materialized,
        "cloning cold publications must not style text"
    );
    assert_eq!(
        native_outline(content.items()),
        native_outline(cloned.items())
    );
    assert_eq!(native_outline(content.items()), native_outline(&document));
    for items in [content.items(), cloned.items(), &document] {
        let Item::Paragraph(copy) = &items[0] else {
            panic!("same parsed shape")
        };
        assert!(
            Arc::ptr_eq(&first.spans, &copy.spans),
            "actual raw span ownership stays shared"
        );
        assert!(
            copy.styled_cache().is_none(),
            "cold clone has no styled allocation"
        );
    }
    // Bound the per-node cold storage, including the raw Flow capture,
    // independently of theme or whether caches were materialized.
    assert!(
        std::mem::size_of::<Text>() <= 96,
        "cold Text bytes: {}",
        std::mem::size_of::<Text>()
    );
    assert!(
        std::mem::size_of::<Item>() <= 128,
        "cold Item bytes: {}",
        std::mem::size_of::<Item>()
    );
    assert!(
        std::mem::size_of::<FlowText>() <= 96,
        "cold Flow text bytes: {}",
        std::mem::size_of::<FlowText>()
    );
}

/// The links a paragraph's text carries, with the text each covers.
fn links(content: &Content) -> Vec<(String, String)> {
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    content
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Paragraph(text) | Item::Heading(_, text) => Some(text.spans(style)),
            _ => None,
        })
        .flat_map(|spans| {
            spans
                .iter()
                .filter_map(|span| {
                    span.link
                        .as_ref()
                        .map(|link| (span.text.to_string(), link.to_string()))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Bare addresses and file positions in prose open like Markdown links,
/// and the text a reader selects or copies is unchanged.
#[test]
fn bare_addresses_and_file_positions_are_links() {
    let answer = "See (https://example.com/a_(b)), src/main.rs:42:7. Then \
            docs/guide.md:9, *lib.rs:3*, docker/Dockerfile:4, .env:2, .env.local:3 and <https://kept.example>.";
    let content = Content::parse(answer);
    let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(text, link)| (text.to_string(), link.to_string()))
            .collect()
    };
    assert_eq!(
        links(&content),
        pairs(&[
            ("https://example.com/a_(b)", "https://example.com/a_(b)"),
            ("src/main.rs:42:7", "src/main.rs:42:7"),
            ("docs/guide.md:9", "docs/guide.md:9"),
            ("lib.rs:3", "lib.rs:3"),
            ("docker/Dockerfile:4", "docker/Dockerfile:4"),
            (".env:2", ".env:2"),
            (".env.local:3", ".env.local:3"),
            ("https://kept.example", "https://kept.example"),
        ])
    );
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("paragraph")
    };
    assert_eq!(
        text.plain().as_ref(),
        "See (https://example.com/a_(b)), src/main.rs:42:7. Then docs/guide.md:9, \
             lib.rs:3, docker/Dockerfile:4, .env:2, .env.local:3 and https://kept.example."
    );
    // A code span that is exactly a position opens too, still as code.
    let content = Content::parse("Open `src/code.rs:22` or `cargo test src/a.rs:3`.");
    assert_eq!(
        links(&content),
        pairs(&[("src/code.rs:22", "src/code.rs:22")])
    );
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("paragraph")
    };
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    assert!(
        text.spans(style)
            .iter()
            .any(|span| { span.link.is_some() && span.font == Some(style.inline_code_font) })
    );
    // An author's own link, hosts, image tags, and colons that are not
    // positions stay as written.
    let content = Content::parse(
        "[the docs](https://display.example) at 12:30, issue:42, v1.2:3, \
             ftp://host/x, https:// alone, api.example.com:5432, db.internal:6379, \
             ghcr.io/org/app:2, docker.io/library/node:20, bitnami/redis:7, \
             app.localhost:3000, api.example.dev:8443, src/bin:3 and std::fmt.",
    );
    assert_eq!(
        links(&content),
        pairs(&[("the docs", "https://display.example")])
    );
}

/// Agents name a stretch of a file as often as a line of it. Verses, times,
/// ports and versions are written with the same signs.
#[test]
fn ranges_of_lines_are_links_and_other_ranges_stay_text() {
    let shown = |text: &str| -> Vec<String> {
        links(&Content::parse(text))
            .into_iter()
            .map(|(shown, destination)| {
                assert_eq!(shown, destination);
                shown
            })
            .collect()
    };
    let references = [
        "src/app.rs:42-50",
        "main.rs:42–50",
        "src/app.rs:42:5-9",
        "docker/Dockerfile:4-8",
        "src/app.rs#L42-L50",
        "src/app.rs#L42",
    ];
    assert_eq!(
        shown(&format!("See {}.", references.join(", "))),
        references
    );
    for reference in references {
        assert_eq!(shown(&format!("Open `{reference}`.")), [reference]);
    }
    for text in [
        "3:42-50",
        "12:30-13:00",
        "12:30-45",
        "9.30:10-20",
        "localhost:3000-3010",
        "127.0.0.1:8000-8010",
        "api.example.com:8000-8010",
        "node:18-20",
        "bitnami/redis:7-8",
        "v1.2:3-4",
        "src/app.rs:50-42",
        "acme/app#L42",
        "#L42-L50",
        "docs/guide.md#Links",
    ] {
        assert_eq!(shown(&format!("At {text} then.")), [""; 0], "{text}");
        assert_eq!(shown(&format!("At `{text}` then.")), [""; 0], "{text}");
    }
}

/// A file an answer names opens without a line: in prose when it is in
/// a directory, and in a code span when its extension names a kind of
/// file. Fields, projects, and words with slashes stay text.
#[test]
fn files_without_a_line_are_links_where_they_read_as_files() {
    let pairs = |list: &[&str]| -> Vec<(String, String)> {
        list.iter()
            .map(|text| (text.to_string(), text.to_string()))
            .collect()
    };
    let content = Content::parse(
        "Wrote docs/report.html and /tmp/out.pdf; see ./notes.md, and/or I/O, \
             Node.js, e.g. this, example.com/page.html and docs/ itself.",
    );
    assert_eq!(
        links(&content),
        pairs(&["docs/report.html", "/tmp/out.pdf", "./notes.md"])
    );
    let content = Content::parse(
        "Open `index.html`, `Cargo.lock` or `config.toml`, not `self.state`, \
             `runtime.session`, `.env`, `foo.bar()` or `a.b = c`.",
    );
    assert_eq!(
        links(&content),
        pairs(&["index.html", "Cargo.lock", "config.toml"])
    );
    // Method calls and project names end in a file extension too.
    let content = Content::parse(
        "Call `console.log`, `response.json`, `mutex.lock`, `mock.patch`, `$.html`, \
             `Next.js` or `stdio.h`; open `package.json`, `build-2024.log`, \
             `fix-links.patch` or `server.py`.",
    );
    assert_eq!(
        links(&content),
        pairs(&[
            "package.json",
            "build-2024.log",
            "fix-links.patch",
            "server.py"
        ])
    );
    // Prose pairs names with a slash, and hosts and media types have
    // directories and dots of their own.
    let content = Content::parse(
        "Use React/Next.js or TypeScript/Node.js with application/vnd.api+json \
             from localhost/index.html or docs.rs/serde/struct.X.html; \
             src/Main.java, ./React/App.tsx and Sources/App/main.swift are files.",
    );
    assert_eq!(
        links(&content),
        pairs(&["src/Main.java", "./React/App.tsx", "Sources/App/main.swift"])
    );
}

/// Names an answer gives files without saying where they are, and the words
/// that only look like them.
#[test]
fn names_link_where_only_a_file_is_named_so() {
    let named = |text: &str| -> Vec<String> {
        links(&Content::parse(text))
            .into_iter()
            .map(|(shown, destination)| {
                assert_eq!(shown, destination);
                shown
            })
            .collect()
    };
    for file in [
        "index.ts",
        "app.js",
        "server.js",
        "vite.config.ts",
        "next.config.js",
        "vue.config.js",
        "nuxt.config.ts",
        "main.c",
        "utils.h",
        "config.json",
        "output.log",
        ".gitignore",
        ".env.example",
        "Makefile",
        "Dockerfile",
        "__init__.py",
        "file:///tmp/out.pdf",
    ] {
        assert_eq!(named(&format!("Open `{file}` next.")), [file]);
    }
    for word in [
        "template.HTML",
        "g.Go",
        "ruamel.yaml",
        "django.utils.html",
        "Next.js",
        "node.js",
        "three.js",
        "@/components/Button.vue",
        "$lib/foo.ts",
        "/api/users.json",
        "localhost/index.html",
        ".env",
        ".items",
        "_.html",
        "file:///",
    ] {
        assert_eq!(named(&format!("Use `{word}` there.")), [""; 0], "{word}");
    }
    assert_eq!(
        named(
            "Sources/App.swift, Models/User.cs and Docs/guide.md changed. Wrote report.html. \
             See file:///tmp/out.pdf and README.md, or main.rs, app.js and Makefile."
        ),
        [
            "Sources/App.swift",
            "Models/User.cs",
            "Docs/guide.md",
            "report.html",
            "file:///tmp/out.pdf",
            "README.md",
        ]
    );
    assert_eq!(
        named(
            "The /api/users.json endpoint, Java/ASP.NET, React/Next.js, Slack/Discord.py, \
             me@site.md, lxml.html, @/components/Button.vue and $lib/foo.ts stay words."
        ),
        [""; 0]
    );
}

/// An answer that arrives a few bytes at a time links what the whole
/// answer links, including a position whose line arrives last.
#[test]
fn a_streamed_reference_is_linked_when_it_completes() {
    let answer = "Open src/lib.rs:12-18 and see https://example.com/docs now";
    for cut in [
        "Open src/lib.rs:".len(),
        "Open src/lib.rs:1".len(),
        "Open src/lib.rs:12".len(),
        "Open src/lib.rs:12-".len(),
        "Open src/lib.rs:12-18 and see https".len(),
        "Open src/lib.rs:12-18 and see https://example.com/do".len(),
    ] {
        let mut streamed = Content::new();
        for piece in [&answer[..cut], &answer[cut..]] {
            streamed.push_str(piece);
        }
        assert_eq!(
            links(&streamed),
            links(&Content::parse(answer)),
            "cut at {cut}"
        );
        assert_eq!(links(&streamed).len(), 2, "cut at {cut}");
    }
    let mut streamed = Content::new();
    for ch in answer.chars() {
        streamed.push_str(&ch.to_string());
    }
    assert_eq!(links(&streamed), links(&Content::parse(answer)));
}

/// A file named without a position links however the answer arrives: whole,
/// in two pieces or a character at a time.
#[test]
fn a_streamed_file_name_is_linked_wherever_the_pieces_fall() {
    for answer in [
        "Wrote report.html.",
        "Wrote report.html",
        "Wrote report.html and moved on",
        "See docs/report.html, e.g. and/or so",
        "Changed Sources/App.swift today",
    ] {
        let whole = links(&Content::parse(answer));
        assert_eq!(whole.len(), 1, "{answer}");
        for cut in 1..answer.len() {
            let mut streamed = Content::new();
            streamed.push_str(&answer[..cut]);
            streamed.push_str(&answer[cut..]);
            assert_eq!(links(&streamed), whole, "{answer} cut at {cut}");
        }
        let mut streamed = Content::new();
        for ch in answer.chars() {
            streamed.push_str(&ch.to_string());
        }
        assert_eq!(links(&streamed), whole, "{answer}");
    }
}

#[test]
fn parsed_style_cache_clone_flow_append_and_restyle_keep_exact_spans() {
    let mut content = Content::parse("hello α");
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("paragraph")
    };
    let original = text.spans(style);
    assert!(Arc::ptr_eq(&original, &text.spans(style)));
    let cloned = text.clone();
    let flow = cloned.flow_source();
    assert!(Arc::ptr_eq(&original, &cloned.spans(style)));
    assert!(Arc::ptr_eq(&original, &flow.spans(style)));

    content.push_str(" β");
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("appended paragraph")
    };
    assert!(
        text.styled_cache().is_none(),
        "append invalidates old presentation"
    );
    let appended = text.spans(style);
    assert!(!Arc::ptr_eq(&original, &appended));
    assert_eq!(
        appended
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "hello α β"
    );
    assert_eq!(
        flow.spans(style)
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "hello α"
    );

    let mut changed = style;
    changed.link_color = cosmic::iced::Color::from_rgb(0.8, 0.2, 0.1);
    let restyled = text.spans(changed);
    assert!(!Arc::ptr_eq(&appended, &restyled));
    assert_eq!(
        restyled
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "hello α β"
    );
    assert!(Arc::ptr_eq(&restyled, &text.spans(changed)));
    assert_eq!(
        text.spans_range(changed, 0..5)
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "hello"
    );
    assert!(
        Arc::ptr_eq(&restyled, &text.spans(changed)),
        "range extraction preserves the full style cache"
    );

    let linked = Content::parse("[link](https://example.test)");
    let Item::Paragraph(link) = &linked.items()[0] else {
        panic!("parsed link")
    };
    assert_eq!(link.spans(style)[0].color, Some(style.link_color));
    assert_eq!(link.spans(changed)[0].color, Some(changed.link_color));
}

#[test]
fn cloned_code_descriptors_share_the_entire_body_and_release_it_together() {
    let content = Content::parse(&format!("```text\n{}\n```", "x".repeat(1024 * 1024)));
    let block = content.iter().next().expect("parsed block");
    let Item::CodeBlock { code, .. } = block else {
        panic!("code fixture")
    };
    let weak = Arc::downgrade(code);
    let copies: Vec<_> = (0..1000).map(|_| block.clone()).collect();
    assert_eq!(Arc::strong_count(code), 2002);
    assert!(
        copies
            .iter()
            .all(|item| matches!(item,Item::CodeBlock{code:copy,..} if Arc::ptr_eq(code,copy)))
    );
    drop(copies);
    drop(content);
    assert!(weak.upgrade().is_none());
}
#[test]
fn styled_append_lineage_accepts_coalesced_prefixes_and_releases_old_bodies() {
    let mut content = Content::parse(&"words ".repeat(1000));
    let first = paragraph_text(&content);
    content.push_str("more words");
    let middle = paragraph_text(&content);
    let released = Arc::downgrade(&middle.spans);
    content.push_str(" still more");
    let latest = paragraph_text(&content);
    assert!(latest.append_proven(&first));
    assert!(latest.append_proven(&middle));
    drop(middle);
    assert!(
        released.upgrade().is_none(),
        "proof edges must not own source bodies"
    );
    let mut styled = Content::parse("word **bold** tail");
    let previous = paragraph_text(&styled);
    styled.push_str(" continuing");
    assert!(
        paragraph_text(&styled).append_proven(&previous),
        "unchanged emphasis/link/style prefix may complete progressively"
    );
}

#[test]
fn styled_append_lineage_rejects_reinterpretation_rewrites_and_expired_proofs() {
    let mut content = Content::parse("word **bold");
    let previous = paragraph_text(&content);
    content.push_str("**");
    assert!(
        !paragraph_text(&content).append_proven(&previous),
        "raw append that changes emphasis is not a rendered prefix"
    );
    let previous = paragraph_text(&Content::parse("[label](https://old.example) tail"));
    let changed = paragraph_text(&Content::parse("[label](https://new.example) tail"));
    assert!(!changed.append_proven(&previous));
    let mut content = Content::parse("plain words");
    let first = paragraph_text(&content);
    for _ in 0..300 {
        content.push_str(" more");
    }
    let latest = paragraph_text(&content);
    assert!(
        !latest.append_proven(&first),
        "expired proof requires worker-side exact fallback"
    );
    assert!(latest.lineage.lock().unwrap().edges.len() <= 256);
}

const CASES: &[&str] = &[
    "# Heading\n\nA **bold** and *italic* [link](https://example.com), `inline code`, ~~strike~~.\n",
    "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\nAfter.\n",
    "> A quote.\n>\n> - nested\n> - list\n\nOutside.\n",
    "1. one\n2. two\n   - nested\n   - [x] done\n\n- [ ] pending\n",
    "| alpha | beta |\n| :--- | ---: |\n| a | **b** |\n| | empty |\n",
    "![alternative](https://example.com/a.png \"title\")\n\n[label][ref]\n\n[ref]: https://example.com\n",
    "A Unicode αβ emoji 👩🏽‍💻 e\u{301} link [Straße](https://example.com).\n\n----\n",
    "one long paragraph with **bold crossing\nlines** and `code\nspanning lines`, [link\nlabel](https://example.com).\n",
];

#[test]
fn native_model_matches_pinned_markdown_semantics() {
    for source in CASES {
        let native = Content::parse(source);
        let original = original::Content::parse(source);
        assert_eq!(
            native_outline(native.items()),
            original_outline(original.items()),
            "{source:?}"
        );
    }
}

#[test]
fn every_header_cell_is_strong_whatever_is_strong_in_it() {
    let source = "| **A** | B `c` | d **e** f |\n|---|---|---|\n| 1 | **2** 3 | 4 |\n";
    let content = Content::parse(source);
    let [Item::Table { columns, rows }] = content.items() else {
        panic!("a table");
    };
    let strong = |cell: &[Item]| match cell {
        [Item::Paragraph(text)] => text
            .spans
            .iter()
            .map(|span| span.run.attributes.strong)
            .collect::<Vec<_>>(),
        other => panic!("expected a cell of text: {other:?}"),
    };
    assert_eq!(columns.len(), 3);
    for column in columns {
        assert!(strong(&column.header).iter().all(|strong| *strong));
    }
    assert_eq!(strong(&rows[0].cells[0]), [false]);
    assert_eq!(strong(&rows[0].cells[1]), [true, false]);

    // Pull request descriptions and file previews are read by the widget's.
    let content = original::Content::parse(source);
    let [original::Item::Table { columns, .. }] = content.items() else {
        panic!("a table");
    };
    for column in columns {
        let [original::Item::Paragraph(text)] = column.header.as_slice() else {
            panic!("expected a cell of text");
        };
        assert!(text.runs().all(|run| run.strong));
    }
}

/// A block straight under a tight list item's text follows that text, which
/// has no end of its own there, however the answer arrives.
#[test]
fn a_block_under_a_list_items_text_leaves_the_text_above_it() {
    for (source, expected) in [
        (
            "- Results:\n  | Case | Time |\n  |---|---|\n  | a | 1 s |\n",
            vec![
                "paragraph Results:",
                "table",
                "column None",
                "paragraph Case",
                "column None",
                "paragraph Time",
                "row",
                "cell",
                "paragraph a",
                "cell",
                "paragraph 1 s",
                "/table",
            ],
        ),
        (
            "- Step one\n  ### Details\n  more\n",
            vec!["paragraph Step one", "heading H3 Details", "paragraph more"],
        ),
        (
            "- Before\n  ***\n  after\n",
            vec!["paragraph Before", "rule", "paragraph after"],
        ),
        (
            "- See ![plot](p.png)\n  # Next\n",
            vec!["paragraph See ", "image p.png  plot", "heading H1 Next"],
        ),
        (
            "- Sum: $$x^2$$\n  ```\n  code\n  ```\n",
            vec!["paragraph Sum:", "paragraph x^2", "code None code\n"],
        ),
        (
            "- Sum: $$x^2$$\n  | H |\n  |---|\n",
            vec![
                "paragraph Sum:",
                "paragraph x^2",
                "table",
                "column None",
                "paragraph H",
                "/table",
            ],
        ),
    ] {
        let mut item = vec!["list None", "bullet"];
        item.extend(expected);
        item.extend(["/bullet", "/list"]);
        assert_eq!(
            native_outline(Content::parse(source).items()),
            item,
            "{source:?}"
        );
        let mut streamed = Content::new();
        let mut previous = 0;
        for end in (1..=source.len()).filter(|end| source.is_char_boundary(*end)) {
            streamed.push_str(&source[previous..end]);
            assert_eq!(
                native_outline(streamed.items()),
                native_outline(Content::parse(&source[..end]).items()),
                "{:?}",
                &source[..end]
            );
            previous = end;
        }
    }
}

#[test]
fn partial_table_rows_keep_their_header_context_at_every_utf8_boundary() {
    for source in [
        "| alpha | beta |\n| :--- | ---: |\n| a | **b** |\n| | empty |\n",
        "| H | B |\n|---|---|\n| V | W |\n\nOutside table.\n",
        "| H | B |\n|---|---|\n| V | W |\n  \nOutside table.\n",
        "| H | B |\n|---|---|\n|\nnot a row |\n|\n",
        "- | H | B |\n  |---|---|\n  | V | W |\n  | X | Y |\n",
        "> | H | B |\n> |---|---|\n> | V | W |\n",
        "```\n| H |\n|---|\n| a || b |\n```\n",
        "Both a || b and |x|\n|y|\n",
    ] {
        let mut streamed = Content::new();
        let mut previous = 0;
        for end in (1..=source.len()).filter(|end| source.is_char_boundary(*end)) {
            streamed.push_str(&source[previous..end]);
            assert_eq!(
                native_outline(streamed.items()),
                native_outline(Content::parse(&source[..end]).items()),
                "table prefix {:?}",
                &source[..end]
            );
            previous = end;
        }
    }
}

/// The row a table is about to get is not text under it, in a list and a
/// quote too, and a `|` anywhere else is the text's own.
#[test]
fn only_a_started_table_row_is_left_out() {
    let plain = |source: &str| paragraph_text(&Content::parse(source)).plain().to_string();
    for source in ["bounded by |x|", "in bash that is ||", "|"] {
        assert_eq!(plain(source), source);
        let mut streamed = Content::new();
        for character in source.chars() {
            streamed.push_str(character.encode_utf8(&mut [0; 4]));
        }
        assert_eq!(paragraph_text(&streamed).plain().as_ref(), source);
    }
    assert_eq!(
        native_outline(Content::parse("```\na |").items()),
        ["code None a |"]
    );
    for prefix in ["", "> ", "  "] {
        let mut table = format!("{prefix}| H |\n{prefix}|---|\n{prefix}| V |");
        if prefix == "  " {
            table.replace_range(..1, "-");
        }
        let whole = native_outline(Content::parse(&table).items());
        assert!(whole.contains(&"paragraph V".to_owned()));
        for started in ["|", "| "] {
            let source = format!("{table}\n{prefix}{started}");
            assert_eq!(
                native_outline(Content::parse(&source).items()),
                whole,
                "{source:?}"
            );
        }
    }
}

fn reference_text(items: &[Item]) -> Vec<(char, Option<Uri>)> {
    let mut output = Vec::new();
    for item in items {
        match item {
            Item::Paragraph(text) | Item::Heading(_, text) => {
                for span in text.spans.iter() {
                    output.extend(span.text.chars().map(|ch| (ch, span.run.link.clone())));
                }
            }
            Item::Image { alt: text, .. } => {
                for span in text.spans.iter() {
                    output.extend(span.text.chars().map(|ch| (ch, span.run.link.clone())));
                }
            }
            Item::Quote(items) => output.extend(reference_text(items)),
            Item::List { bullets, .. } => {
                for bullet in bullets {
                    output.extend(reference_text(bullet.items()));
                }
            }
            Item::Table { columns, rows } => {
                for column in columns {
                    output.extend(reference_text(&column.header));
                }
                for row in rows {
                    for cell in &row.cells {
                        output.extend(reference_text(cell));
                    }
                }
            }
            _ => {}
        }
    }
    output
}

#[test]
fn separate_rows_share_the_first_reference_definition_in_document_order() {
    let first = "Open [the guide][Guide] and [missing][Missing].";
    let second = "```\n[Missing]: /in-a-fence\n```\n\n[gUiDe]: /guide\n";
    let third = "[guide]: /duplicate\n\nOpen [the guide][Guide] again.";
    let mut definitions = ReferenceDefinitions::scan(second);
    definitions.extend(&ReferenceDefinitions::scan(third));
    let definitions = Arc::new(definitions);
    for row in [first, third] {
        let mut content = Content::new();
        content.set_reference_definitions(Some(definitions.clone()));
        content.push_str(row);
        let links = reference_text(content.items())
            .into_iter()
            .filter_map(|(ch, target)| {
                target.map(|target| {
                    assert_eq!(&*target, "/guide");
                    ch
                })
            })
            .collect::<String>();
        assert_eq!(links, "the guide");
    }
}

#[test]
fn reference_definitions_match_full_prefixes_without_losing_prior_items_or_targets() {
    assert_eq!(
        native_outline(Content::parse("before ![alt](/i) after").items()),
        vec!["paragraph before ", "image /i  alt", "paragraph  after"]
    );
    assert_eq!(
        native_outline(Content::parse("# before ![alt](/i) after").items()),
        vec!["heading H1 before ", "image /i  alt", "heading H1  after"]
    );
    for source in [
        "![alternative](https://example.com/a.png \"title\")\n\n[label][ref]\n\n[ref]: https://example.com\n",
        "[label][ref]\n\n[ref]: https://example.com \"growing title\"\n",
        "[ref]: https://first.example\n\n[label][REF]\n\n[ref]: https://second.example\n",
        "[Straße][strasse]\n\n[STRASSE]: /destination\n",
        "[label][ref]\n\n[ref]: <https://example.com>\n",
        "![alt][img]\n\n[img]: /one \"caption\"\n\n[img]: /two\n",
        "before ![alt][img] after\n\n[img]: /image.png\n",
        "# before ![alt][img] after\n\n[img]: /image.png\n",
        "before ![one][img] between ![two][img] after\n\n[img]: /image.png\n",
        "- before ![alt][img] after\n\n[img]: /image.png\n",
        "| H |\n|---|\n| before ![alt][img] after |\n\n[img]: /image.png\n",
        "- [label][ref]\n\n| H |\n|---|\n| [label][ref] |\n\n[ref]: /destination\n",
    ] {
        let mut streamed = Content::new();
        let mut previous = 0;
        for end in (1..=source.len()).filter(|end| source.is_char_boundary(*end)) {
            streamed.push_str(&source[previous..end]);
            let full = Content::parse(&source[..end]);
            assert_eq!(
                native_outline(streamed.items()),
                native_outline(full.items()),
                "source prefix {:?}",
                &source[..end]
            );
            assert_eq!(
                reference_text(streamed.items()),
                reference_text(full.items()),
                "link prefix {:?}",
                &source[..end]
            );
            assert_eq!(
                streamed.images(),
                full.images(),
                "image prefix {:?}",
                &source[..end]
            );
            previous = end;
        }
    }
    let content = Content::parse(
        "[ref]: https://first.example\n\n[label][REF]\n\n[ref]: https://second.example\n",
    );
    assert!(
        reference_text(content.items())
            .iter()
            .filter_map(|(_, link)| link.as_deref())
            .all(|link| link == "https://first.example")
    );
    assert!(
        reference_text(content.items())
            .iter()
            .any(|(_, link)| link.as_deref() == Some("https://first.example"))
    );
    let folded = Content::parse("[Straße][strasse]\n\n[STRASSE]: /destination\n");
    assert!(
        reference_text(folded.items())
            .iter()
            .any(|(_, link)| link.as_deref() == Some("/destination"))
    );
}

#[test]
fn all_utf8_append_boundaries_match_a_whole_parse() {
    for source in CASES {
        let expected = native_outline(Content::parse(source).items());
        for stride in [1, 2, 7, 31] {
            let mut content = Content::new();
            let mut previous = 0;
            for end in (1..=source.len())
                .filter(|end| source.is_char_boundary(*end))
                .step_by(stride)
                .chain(std::iter::once(source.len()))
            {
                if end > previous {
                    content.push_str(&source[previous..end]);
                    previous = end;
                }
            }
            assert_eq!(
                native_outline(content.items()),
                expected,
                "stride {stride}, {source:?}"
            );
        }
    }
}

#[test]
fn a_plain_stream_is_linear_and_delimiters_restore_commonmark_semantics() {
    let mut content = Content::parse("Answer");
    let before = content.parsed_bytes;
    let mut source = "Answer".to_owned();
    for _ in 0..10000 {
        content.push_str(" more ordinary α text");
        source.push_str(" more ordinary α text");
    }
    assert_eq!(content.parsed_bytes, before);
    for suffix in [
        " **",
        "bold",
        "**",
        "\n",
        "- item",
        "\n\n",
        "[link",
        "](https://example.com)",
    ] {
        content.push_str(suffix);
        source.push_str(suffix);
        assert_eq!(
            native_outline(content.items()),
            original_outline(original::Content::parse(&source).items()),
            "suffix {suffix:?}"
        );
    }
    for source in [
        "Alpha ordinary text.",
        "Alpha **strong** text",
        "Alpha &amp; entity",
        "Alpha <tag>text</tag>",
        "Alpha `code` end",
        "Alpha\n---",
        "Alpha [link](https://example.com)",
    ] {
        let mut content = Content::new();
        for end in (1..=source.len()).filter(|end| source.is_char_boundary(*end)) {
            let previous = source[..end].char_indices().last().unwrap().0;
            content.push_str(&source[previous..end]);
            assert_eq!(
                native_outline(content.items()),
                original_outline(original::Content::parse(&source[..end]).items()),
                "prefix {:?}",
                &source[..end]
            );
        }
    }
}

#[test]
fn raw_eof_spaces_remain_pending_until_the_next_visible_character() {
    for initial in ["Answer", "Answer **bold** tail"] {
        let mut source = initial.to_owned();
        let mut content = Content::parse(initial);
        for suffix in [
            " ",
            " ",
            "α",
            " ",
            "new ",
            " ",
            "words",
            "  ",
            "**markup** ",
            " ",
            "after",
        ] {
            source.push_str(suffix);
            content.push_str(suffix);
            assert_eq!(
                native_outline(content.items()),
                original_outline(original::Content::parse(&source).items()),
                "{source:?}"
            );
        }
    }
}

#[test]
fn an_open_top_level_fence_parses_new_bytes_without_reparsing_its_body() {
    let mut content = Content::parse("```rust\nfn main() {}\n");
    let before = content.parsed_bytes;
    let mut source = "```rust\nfn main() {}\n".to_owned();
    for _ in 0..10000 {
        content.push_str("let value = 42;\n");
        source.push_str("let value = 42;\n");
    }
    assert_eq!(
        content.parsed_bytes, before,
        "the open body never re-enters CommonMark"
    );
    content.push_str("```\n\nAfter the fence.\n");
    source.push_str("```\n\nAfter the fence.\n");
    assert_eq!(
        native_outline(content.items()),
        original_outline(original::Content::parse(&source).items())
    );
    assert!(
        content.parsed_bytes < source.len() * 2,
        "closing costs one linear parse, not quadratic appends"
    );
}

#[test]
fn extracting_a_visible_span_range_does_not_style_the_hidden_paragraph() {
    let source = format!(
        "{} **linked [αβ](https://example.com)** {}",
        "plain ".repeat(10000),
        "tail ".repeat(10000)
    );
    let content = Content::parse(&source);
    let Item::Paragraph(text) = &content.items()[0] else {
        panic!("paragraph")
    };
    let plain = text.plain();
    let style = crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style;
    let at = plain.find("linked").unwrap();
    let spans = text.spans_range(style, at..at + "linked αβ".len());
    assert_eq!(
        spans
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "linked αβ"
    );
    assert!(
        spans
            .iter()
            .any(|span| span.link.as_deref() == Some("https://example.com"))
    );
    assert!(
        text.styled_cache()
            .as_ref()
            .map(|cache| cache.style)
            .is_none(),
        "hidden text has no styled-span cache"
    );
    assert!(
        text.styled_cache()
            .as_ref()
            .is_none_or(|cache| cache.spans.is_empty())
    );
}

/// Each paragraph's text, and each image as its address, name and place,
/// within lists too.
fn shown(items: &[Item]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Item::Paragraph(text) => out.push(text.plain().to_string()),
            Item::Image {
                url, alt, place, ..
            } => out.push(format!("[{} {url} {place:?}]", alt.plain())),
            Item::List { bullets, .. } => {
                for bullet in bullets {
                    out.extend(shown(bullet.items()));
                }
            }
            Item::Table { .. } => out.push("table".into()),
            other => panic!("unexpected {other:?}"),
        }
    }
    out
}

#[test]
fn a_linked_or_named_picture_is_shown_beneath_the_text_that_names_it() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let committed = format!("https://github.com/o/r/blob/{commit}/after.webp?raw=true");
    for (source, expected) in [
        // A path written out in full keeps its text.
        (
            "It is in `/tmp/after.png`.".to_owned(),
            vec![
                "It is in /tmp/after.png.",
                "[after.png /tmp/after.png Beneath]",
            ],
        ),
        (
            "See [the new page](shots/after.webp).".to_owned(),
            vec![
                "See the new page.",
                "[the new page shots/after.webp Beneath]",
            ],
        ),
        // Links alone are the pictures, under the names they were given.
        (
            "[Before](/a.png) | [After](file:///b.png)".to_owned(),
            vec!["[Before /a.png Instead]", "[After file:///b.png Instead]"],
        ),
        (
            "- Before: [before](/a.png)\n- After: [after](/b.png)".to_owned(),
            vec![
                "Before: before",
                "[before /a.png Beneath]",
                "After: after",
                "[after /b.png Beneath]",
            ],
        ),
        // Once is enough.
        (
            "![Shot](/a.png)\n\nSaved as [the shot](/a.png) and `/a.png`.".to_owned(),
            vec!["[Shot /a.png Written]", "Saved as the shot and /a.png."],
        ),
        // Links keep their words unless every one of them is a picture here.
        (
            "[Shot](/a.png)\n\n[Open full size](/a.png)".to_owned(),
            vec!["[Shot /a.png Instead]", "Open full size"],
        ),
        (
            "[One](/a.png) [Again](/a.png)".to_owned(),
            vec!["One Again", "[One /a.png Beneath]"],
        ),
        // A name without its folder, another kind of file, a web picture.
        (
            "`after.png`, `shots/after.png`, [notes](/a.md), [x](https://example.com/x.png)"
                .to_owned(),
            vec!["after.png, shots/after.png, notes, x"],
        ),
        ("| Shot |\n|---|\n| [x](/a.png) |".to_owned(), vec!["table"]),
    ] {
        assert_eq!(shown(Content::parse(&source).items()), expected, "{source}");
    }
    let content = Content::parse(&format!("Merged; [after]({committed}) shows it."));
    assert_eq!(
        shown(content.items()),
        [
            "Merged; after shows it.".to_owned(),
            format!("[after {committed} Beneath]"),
        ]
    );
    assert!(content.images().contains(committed.as_str()));
}

#[test]
fn an_answers_pictures_are_listed_in_reading_order() {
    let content = Content::parse(
        "- ![Listed](/z.png)\n\n\
         | Before | After |\n|---|---|\n\
         | ![Before](/y.png) | ![After](/a.png) |\n\n\
         > ![Quoted](https://example.com/m.png)\n\n\
         It is `/tmp/b.png`.\n\n\
         ![Again](/y.png)",
    );
    let pictures: Vec<_> = content
        .pictures()
        .into_iter()
        .map(|(url, place)| (&**url, place))
        .collect();
    assert_eq!(
        pictures,
        [
            ("/z.png", Place::Written),
            ("/y.png", Place::Written),
            ("/a.png", Place::Written),
            ("https://example.com/m.png", Place::Written),
            ("/tmp/b.png", Place::Beneath),
            ("/y.png", Place::Written),
        ]
    );
}

#[test]
fn a_link_beside_its_own_picture_keeps_its_words() {
    let content = Content::parse("![Shot](/a.png) [Open full size](/a.png)");
    let items = shown(content.items());
    assert_eq!(items[0], "[Shot /a.png Written]");
    assert_eq!(items[1].trim(), "Open full size");
    assert_eq!(items.len(), 2);
}

#[test]
fn links_and_paths_show_eight_pictures_and_images_as_many_as_there_are() {
    let count = |source: &str, place: Place| {
        shown(Content::parse(source).items())
            .iter()
            .filter(|item| item.ends_with(&format!(" {place:?}]")))
            .count()
    };
    let lines = |line: fn(usize) -> String| (0..10).map(line).collect::<String>();
    let paths = lines(|index| format!("- `/tmp/{index}.png`\n"));
    assert_eq!(count(&paths, Place::Beneath), 8);
    let paragraphs = lines(|index| format!("See /tmp/{index}.png.\n\n"));
    assert_eq!(count(&paragraphs, Place::Beneath), 8);
    let images = lines(|index| format!("![{index}](/i/{index}.png)\n\n"));
    assert_eq!(count(&images, Place::Written), 10);
    assert_eq!(
        count(&format!("{images}{paths}"), Place::Beneath),
        8,
        "images leave room for links"
    );
    // Links that don't all fit keep their words.
    let links = lines(|index| format!("[{index}](/tmp/{index}.png) "));
    assert_eq!(count(&links, Place::Instead), 0);
    assert_eq!(count(&links, Place::Beneath), 8);
}

#[test]
fn a_streamed_answer_shows_the_linked_pictures_the_whole_one_does() {
    let many: String = (0..10)
        .map(|index| format!("See /tmp/{index}.png.\n\n"))
        .collect();
    for source in [
        many.as_str(),
        "![Shot](/a.png)\n\nSee [the shot](/a.png) and /tmp/b.png too.\n\nThen /tmp/b.png again.\n",
        "- one /tmp/a.png\n- two [b](/b.png)\n\nAnd /b.png.\n",
        "| H | B |\n|---|---|\n| V | /tmp/a.png |\n| [x](/b.png) | W |\n\nOutside /tmp/c.png.\n",
        "[Before](/a.png)\n\n[After](/b.png)\n",
    ] {
        let mut streamed = Content::new();
        for (end, ch) in source.char_indices() {
            streamed.push_str(ch.encode_utf8(&mut [0; 4]));
            let prefix = &source[..end + ch.len_utf8()];
            assert_eq!(
                native_outline(streamed.items()),
                native_outline(Content::parse(prefix).items()),
                "{prefix:?}"
            );
            assert_eq!(
                shown(streamed.items()),
                shown(Content::parse(prefix).items()),
                "{prefix:?}"
            );
        }
    }
}

/// How deep lists and quotes nest in `items`, and the text of the innermost.
fn nesting(items: &[Item]) -> (usize, String) {
    let inner = match items.last() {
        Some(Item::Quote(items)) => items,
        Some(Item::List { bullets, .. }) => match bullets.last() {
            Some(Bullet::Point { items } | Bullet::Task { items, .. }) => items,
            None => return (1, String::new()),
        },
        Some(Item::Paragraph(text)) => return (0, text.plain().to_string()),
        _ => return (0, String::new()),
    };
    let (depth, text) = nesting(inner);
    (depth + 1, text)
}

/// Dropping an item recurses into what it holds, so a message nested without
/// end would end the application.
#[test]
fn nesting_past_the_limit_is_shown_as_typed() {
    for marker in ["> ", "+ ", "1. ", "> + "] {
        let levels = marker.split_whitespace().count();
        let source = super::super::markdown_source::rewrite(&format!(
            "{}deep <b> *text*\n\nAfter\n",
            marker.repeat(20_000)
        ));
        let content = Content::parse(&source);
        let items = content.items();
        assert_eq!(items.len(), 2, "{marker:?}");
        let (depth, text) = nesting(&items[..1]);
        assert_eq!(depth, MAX_NESTING, "{marker:?}");
        let rest = marker.repeat(20_000 - MAX_NESTING / levels);
        assert!(
            text == format!("{rest}deep <b> *text*"),
            "{marker:?} ends in {:?}",
            &text[text.len().saturating_sub(40)..]
        );
        assert!(matches!(&items[1], Item::Paragraph(text) if &*text.plain() == "After"));
    }

    let mut streamed = Content::new();
    for _ in 0..200 {
        streamed.push_str("> ");
    }
    streamed.push_str("deep");
    let (depth, text) = nesting(streamed.items());
    assert_eq!(depth, MAX_NESTING);
    assert_eq!(text, format!("{}deep", "> ".repeat(200 - MAX_NESTING)));
}

#[test]
fn a_list_goes_on_after_what_it_nests_past_the_limit() {
    let outer = "> ".repeat(MAX_NESTING - 1);
    let content = Content::parse(&format!("{outer}+ one\n{outer}  + two\n{outer}+ three\n"));
    let mut items = content.items();
    while let [Item::Quote(inner)] = items {
        items = inner;
    }
    let [Item::List { bullets, .. }] = items else {
        panic!("a list within the quotes: {items:?}");
    };
    let shown: Vec<_> = bullets
        .iter()
        .map(|bullet| match bullet {
            Bullet::Point { items } | Bullet::Task { items, .. } => shown_items(items)
                .into_iter()
                .map(|(text, ..)| text)
                .collect::<Vec<_>>(),
        })
        .collect();
    assert_eq!(shown, [vec!["one", "+ two"], vec!["three"]]);
}
