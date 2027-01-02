use super::*;

#[test]
fn suspended_rewriter_releases_large_tail_and_restarts_exact_whole_body() {
    let body = "x".repeat(512 * 1024);
    let mut source = Source::default();
    assert_eq!(source.advance(&body, true), Step::Append(body.clone()));
    assert!(source.tail.capacity() >= body.len());
    source.suspend();
    source.suspend();
    assert_eq!(source.tail.capacity(), 0);
    let next = format!("{body}\ncontinued");
    assert_eq!(source.advance(&next, false), Step::Restart(rewrite(&next)));
}

#[test]
fn suspended_rewriter_preserves_provisional_finalization_at_every_cut() {
    for body in [
        "Use Vec<Option<α>> and <https://example.com>",
        "before\n\n    indented\n    more\n\nafter",
        "```rust\nlet text = \"α\";\n```\nend",
        "`one\ntwo` <br /> end",
        "<BR />\nfollowing text",
    ] {
        for end in (0..=body.len()).filter(|end| body.is_char_boundary(*end)) {
            let mut source = Source::default();
            source.advance(&body[..end], true);
            let provisional = source.provisional();
            source.suspend();
            assert_eq!(source.provisional(), provisional);
            assert_eq!(source.tail.capacity(), 0);
            assert_eq!(source.advance(body, false), Step::Restart(rewrite(body)));
        }
    }
}

/// What the reader loses today, and what the parser is given instead.
#[test]
fn verified_plain_appends_do_not_rewrite_the_unfinished_line_again() {
    let mut source = Source::default();
    let mut body = "Answer".to_owned();
    let mut given = unfinished(&body);
    source.advance(&body, true);
    let rewritten = source.rewritten_bytes;
    for _ in 0..10000 {
        body.push_str(" ordinary α text");
        take(source.advance_append(&body, true), &mut given);
    }
    assert_eq!(source.rewritten_bytes, rewritten);
    assert_eq!(given, body);
    for suffix in [
        " <",
        "Type",
        ">",
        " `code",
        " span`",
        "\n",
        "    indented",
        "\n\n",
        "---\nnext",
    ] {
        body.push_str(suffix);
        take(source.advance_append(&body, true), &mut given);
        let expected = unfinished(&body);
        assert_eq!(
            given, expected,
            "syntax/newlines return to the normal rewrite: {suffix:?}"
        );
    }
}

#[test]
fn text_the_parser_would_drop_is_rewritten_so_it_is_kept() {
    for (source, expected) in [
        // A separator with text straight after it is not front matter.
        (
            "Intro\n\n---\nNext part\n\n---\nLast\n",
            "Intro\n\n----\nNext part\n\n----\nLast\n",
        ),
        ("---\ntitle: x\n---\nbody\n", "----\ntitle: x\n----\nbody\n"),
        ("---  \ntext\n", "----  \ntext\n"),
        ("+++\ntext\n+++\n", "++\\+\ntext\n++\\+\n"),
        // An underline and a longer rule were never front matter.
        ("Title\n---\n", "Title\n----\n"),
        ("-----\ntext\n", "-----\ntext\n"),
        ("   ---\ntext\n", "   ---\ntext\n"),
        ("--- not a rule\n", "--- not a rule\n"),
        // Generics and tags outside backticks.
        (
            "Use Option<String> or Vec<Option<String>>.\n",
            "Use Option\\<String> or Vec\\<Option\\<String>>.\n",
        ),
        ("HashMap<K, V> maps\n", "HashMap\\<K, V> maps\n"),
        (
            "<details>\n<summary>More</summary>\n\nbody\n</details>\n",
            "\\<details>\n\\<summary>More\\</summary>\n\nbody\n\\</details>\n",
        ),
        ("Press <kbd>Ctrl</kbd>\n", "Press \\<kbd>Ctrl\\</kbd>\n"),
        ("<!-- note -->\n", "\\<!-- note -->\n"),
        ("a < b and a <= b\n", "a \\< b and a \\<= b\n"),
        ("already \\<escaped>\n", "already \\<escaped>\n"),
        // The break survives, in the spelling the parser knows.
        (
            "one<br>two<br/>three<BR />four\n",
            "one<br>two<br>three<br>four\n",
        ),
        ("  <BR />\nfollowing text\n", "  &#10;\nfollowing text\n"),
        ("> <br>\n> following text\n", "> &#10;\n> following text\n"),
        ("- <br>\n  following text\n", "- &#10;\n  following text\n"),
        // Autolinks and bracketed destinations are links, not tags.
        (
            "See <https://example.com/a?b=c> and <me@example.com>.\n",
            "See <https://example.com/a?b=c> and <me@example.com>.\n",
        ),
        ("[docs](<my file.md>)\n", "[docs](<my file.md>)\n"),
        ("[docs](\n<br>\n)\n", "[docs](\n<br>\n)\n"),
        (
            "[docs](/a<br>b \"title\n<br>\nsuffix\")\n",
            "[docs](/a<br>b \"title\n<br>\nsuffix\")\n",
        ),
        (
            "[ref]: <https://example.com>\n",
            "[ref]: <https://example.com>\n",
        ),
        ("[ref]:\n  <br>\n", "[ref]:\n  <br>\n"),
        ("<not a link>\n", "\\<not a link>\n"),
        (
            "<mailto:me@example.com> <file:///tmp/a> <a.b+c@d-e.example>\n",
            "<mailto:me@example.com> <file:///tmp/a> <a.b+c@d-e.example>\n",
        ),
        // A path between a generic's brackets is not an address, though
        // the parser would take its first segment for a scheme.
        (
            "Vec<std::string> or Option<std::path::PathBuf>\n",
            "Vec\\<std::string> or Option\\<std::path::PathBuf>\n",
        ),
        (
            "<a:b> <T:Clone> <x@-y.z> <x@y..z>\n",
            "\\<a:b> \\<T:Clone> \\<x@-y.z> \\<x@y..z>\n",
        ),
        // Nothing is interpreted in a code span, so nothing is escaped.
        (
            "`Vec<T>` and ``a ` <b>`` then <c>\n",
            "`Vec<T>` and ``a ` <b>`` then \\<c>\n",
        ),
        ("a lone ` then <c>\n", "a lone ` then \\<c>\n"),
        ("a lone ` then <c>", "a lone ` then \\<c>"),
        // An indented block is fenced, without the blank lines after it.
        (
            "Run:\n\n    cargo test\n\n    cargo fmt\n\nThen <done>.\n",
            "Run:\n\n~~~~~~~~\ncargo test\n\ncargo fmt\n~~~~~~~~\n\nThen \\<done>.\n",
        ),
        ("\tfn a<T>() {}\n", "~~~~~~~~\nfn a<T>() {}\n"),
        ("      deeper\n", "~~~~~~~~\n  deeper\n"),
        // An indented line continues a paragraph or a list item.
        ("text\n    more <b>\n", "text\n    more \\<b>\n"),
        (
            "- item\n\n    still the item\n\nAfter\n\n    code\n",
            "- item\n\n    still the item\n\nAfter\n\n~~~~~~~~\ncode\n",
        ),
    ] {
        assert_eq!(rewrite(source), expected, "{source:?}");
    }
}

/// A fence's text reaches the parser byte for byte, whatever it holds.
#[test]
fn fenced_code_is_never_rewritten() {
    const CODE: &str = "---\nlet x: Vec<T> = <br>;\n+++\n\n    indented\n";
    for (open, close) in [
        ("```", "```"),
        ("```rust", "```"),
        ("```rust,ignore", "```"),
        ("```ts title=\"x.ts\"", "```"),
        ("~~~", "~~~"),
        ("~~~~ text", "~~~~~"),
        ("   ```", "   ```"),
        ("> ```rust", "> ```"),
    ] {
        let quoted = open.starts_with('>');
        let body = if quoted {
            CODE.lines()
                .map(|line| format!("> {line}\n"))
                .collect::<String>()
        } else {
            CODE.to_owned()
        };
        let source = format!("Before <a>\n\n{open}\n{body}{close}\n\nAfter <b>\n");
        let expected = format!("Before \\<a>\n\n{open}\n{body}{close}\n\nAfter \\<b>\n");
        assert_eq!(rewrite(&source), expected, "{open:?}");
    }
    // A longer fence holds a shorter one, and only its own length closes it.
    let nested = "````md\n```rust\nVec<T>\n```\n---\n<b>\n````\n<c>\n";
    assert_eq!(
        rewrite(nested),
        "````md\n```rust\nVec<T>\n```\n---\n<b>\n````\n\\<c>\n"
    );
    // A tilde fence is not closed by backticks, nor the other way round.
    let mixed = "~~~\n```\n<a>\n~~~\n<b>\n";
    assert_eq!(rewrite(mixed), "~~~\n```\n<a>\n~~~\n\\<b>\n");
    // A fence inside a list item, at the item's indentation and deeper.
    let listed = "1. Step\n\n   ```rust\n   Vec<T>\n   ```\n\n   - nested\n\n     ```\n     <x>\n     ```\n\nDone <y>\n";
    assert_eq!(
        rewrite(listed),
        "1. Step\n\n   ```rust\n   Vec<T>\n   ```\n\n   - nested\n\n     ```\n     <x>\n     ```\n\nDone \\<y>\n"
    );
    // A fence opened on the item's own line.
    assert_eq!(rewrite("- ```\n  <x>\n  ```\n"), "- ```\n  <x>\n  ```\n");
    // A quote that ends takes its unclosed fence with it.
    assert_eq!(rewrite("> ```\n> <a>\n\n<b>\n"), "> ```\n> <a>\n\n\\<b>\n");
    // An unclosed fence runs to the end.
    assert_eq!(rewrite("```\n<a>\n---\n"), "```\n<a>\n---\n");
    // Backticks with a backtick in their info string open no fence.
    assert_eq!(rewrite("```a`b <c>\n"), "```a`b \\<c>\n");
}

/// A fence is left by a line that leaves the quote or the list item it
/// is in, and by nothing that only looks like its closing line.
#[test]
fn a_fence_ends_where_its_container_does() {
    for (source, expected) in [
        // A quoted fence inside a fence is the code's own text.
        (
            "```\n> ```\nVec<T>\n---\n```\n<a>\n",
            "```\n> ```\nVec<T>\n---\n```\n\\<a>\n",
        ),
        (
            "> ```\n> > ```\n> <a>\n> ```\n> <b>\n",
            "> ```\n> > ```\n> <a>\n> ```\n> \\<b>\n",
        ),
        // A line that starts short of the item's text has left the item.
        (
            "- ```\n  code <a>\nout <x>\n",
            "- ```\n  code <a>\nout \\<x>\n",
        ),
        (
            "1. Step\n\n   ```\n   <a>\n\n  <b>\n",
            "1. Step\n\n   ```\n   <a>\n\n  \\<b>\n",
        ),
        ("> - ```\n>   <a>\n> <b>\n", "> - ```\n>   <a>\n> \\<b>\n"),
        // So a fence at the margin does not close the item's: it opens
        // one of its own.
        (
            "- ```\n  <a>\n```\n<x>\n```\n<y>\n",
            "- ```\n  <a>\n```\n<x>\n```\n\\<y>\n",
        ),
        // Blank lines and deeper lines stay in the item's fence.
        (
            "- a\n  - ```\n\n      <a>\n    <b>\n    ```\n  <c>\n",
            "- a\n  - ```\n\n      <a>\n    <b>\n    ```\n  \\<c>\n",
        ),
    ] {
        assert_eq!(rewrite(source), expected, "{source:?}");
    }
}

/// A code span runs on over the lines of its paragraph, and a backtick
/// that no later line of the paragraph answers is only a backtick.
#[test]
fn a_code_span_runs_on_to_the_line_that_closes_it() {
    for (source, expected) in [
        (
            "a `code <x>\nstill` b <y>\n",
            "a `code <x>\nstill` b \\<y>\n",
        ),
        (
            "a ``code <x>\nmore ` <y>\n  still`` b <z>\n",
            "a ``code <x>\nmore ` <y>\n  still`` b \\<z>\n",
        ),
        (
            "- a `code <x>\n  still` <y>\n",
            "- a `code <x>\n  still` \\<y>\n",
        ),
        (
            "a `code <x>\r\nstill` <y>\r\n",
            "a `code <x>\r\nstill` \\<y>\r\n",
        ),
        ("a `code <x>\nstill` <y>", "a `code <x>\nstill` \\<y>"),
        // The paragraph ends first, so the span never opened.
        (
            "a ` lone <x>\nnext <y>\n\nafter` <z>\n",
            "a ` lone \\<x>\nnext \\<y>\n\nafter` \\<z>\n",
        ),
        ("a ` lone <x>\nnext <y>", "a ` lone \\<x>\nnext \\<y>"),
        ("a `b <x>\n- item` <y>\n", "a `b \\<x>\n- item` \\<y>\n"),
        ("a `b <x>\n# head` <y>\n", "a `b \\<x>\n# head` \\<y>\n"),
        ("a `b <x>\n```\n<c>`\n", "a `b \\<x>\n```\n<c>`\n"),
        ("a `b <x>\n---\nc` <y>\n", "a `b \\<x>\n----\nc` \\<y>\n"),
        // A heading is one line, and a table's cells are read apart.
        ("# a `b <x>\nc` <y>\n", "# a `b \\<x>\nc` \\<y>\n"),
        (
            "| a `b <x> | c |\n| d` | <y> |\n",
            "| a `b \\<x> | c |\n| d` | \\<y> |\n",
        ),
    ] {
        assert_eq!(rewrite(source), expected, "{source:?}");
    }
}

const CORPUS: &[&str] = &[
    "Intro\n\n---\nNext <part>\n\n---\n\n+++\nLast\n+++\n",
    "Use Vec<Option<String>> and HashMap<K, V>, then `Vec<T>`.\n\nSee <https://example.com/a> or <me@example.com>.\n",
    "| a | b |\n|---|---|\n| one<br>two | x<br/>y |\n| `Vec<T>` | Option<T> |\n",
    "Before\n\n```rust,ignore\nfn a<T>() {}\n---\n```\n\n~~~\n<b>\n~~~\n\nAfter <c>\n",
    "Run:\n\n    cargo test\n\n    cargo fmt  \n\nThen:\n\n\tmake <all>\n",
    "1. One\n\n   ```sh\n   echo <x>\n   ```\n\n       not fenced\n\n2. Two <kbd>k</kbd>\n\nλ → <é>\r\n---\r\ntext\r\n",
    "<details>\n<summary>S</summary>\n\nbody\n</details>\n\ntrailing <br",
    "a `code <x>\nstill` b <y>\n\n  \n   \n    late\n",
    "a ` lone <x>\nnext <y>\n\nb ``two <x>\nmore\n- item`` <z>\n",
    "> quoted <b>\n> \n> - item <c>\n>\n> ```\n> <code>\n> ```\n> \n\nafter <d>\n",
    "- ```\n  <a>\n```\n> ```\n<x>\n```\nVec<std::string> <br /> <https://a.b/c> <me@x.y\n",
    "## Notes\n<BR />\nfollowing\n- <br>\n  nested\n> a\n>\n> <br>\n> following\n",
    "From $5 to **$10**, or $5-$10 for $x$ of $$a$$.\nSet $A:$B, `$C`\nor $f$(x) and\n$y$.\n\n- $5 or\n  **$6**\n\n      $A:$B\n\n| $5 | $6-$7 |\n|---|---|\n| $x$ | $ |\n",
    "Is $E\n= mc^2$, or $|a| +\nb$, $5 | 5 $ or \\(x^2\\)\n= `$A\n= $B` too?\n\n| $a | $5 |\n|---|---|\n",
    "So \\(x^2 + y\\) and \\(\\alpha_i\\) hold, but f\\(x\\), \\(.*\\) and `\\(a\\)` do not.\n",
    "Then\n\\[\n\\begin{cases}\n- x & x < 0 \\\\\n+ x & x \\ge 0\n\\end{cases}\n\\]\nafter <b>\r\n",
    "> Quoted\n> \\[\n> a = \\frac{1}{2}\n> \\]\n\n$$\n1. x\n# y\n$$ done\n\n\\[\nnever\n\nclosed \\]\n",
    "Inline \\[ \\sum_i i \\] mid, \\[1\\] cites, \\[x\\] boxes, and \\[\\frac{a}{b\\]x.\n",
    "$x + `a$` and $5 to **$10**.\nFrom $5 to **$10**.\n```\ncode\n```\nAnd $6\n",
    "$x + <https://a.test/?q=$> and $5 to **$10**.\nFrom $5.\n```\ncode\n```\nAnd \\(x\\)\n",
];

/// The whole of `body`, an answer that may still grow, as the parser is
/// given it meanwhile.
fn unfinished(body: &str) -> String {
    match Source::default().advance(body, true) {
        Step::Append(text) | Step::Restart(text) | Step::Replace { text, .. } => text,
    }
}

/// What the parser holds once it has been given `step`.
fn take(step: Step, given: &mut String) {
    match step {
        Step::Append(text) => given.push_str(&text),
        Step::Restart(text) => *given = text,
        Step::Replace { from, text } => {
            given.truncate(from);
            given.push_str(&text);
        }
    }
}

/// However an answer is cut into deltas, the parser ends up holding the
/// rewrite of the whole of it: every append extends what it was given,
/// a restart hands over the whole rewrite again, and what was kept back
/// while the answer grew is handed over once it has ended.
#[test]
fn a_streamed_answer_is_rewritten_as_the_whole_one_is() {
    for body in CORPUS {
        let whole = rewrite(body);
        let boundaries: Vec<usize> = (0..=body.len())
            .filter(|index| body.is_char_boundary(*index))
            .collect();
        // Every delta one character long, then every way of cutting the
        // answer in two and in three.
        let mut cuts: Vec<Vec<usize>> = vec![boundaries.clone()];
        for (index, first) in boundaries.iter().enumerate() {
            cuts.push(vec![*first, body.len()]);
            for second in boundaries[index..].iter().step_by(7) {
                cuts.push(vec![*first, *second, body.len()]);
            }
        }
        for cut in cuts {
            let mut source = Source::default();
            let mut given = String::new();
            for end in &cut {
                take(source.advance(&body[..*end], true), &mut given);
                assert_eq!(given, unfinished(&body[..*end]), "{body:?} cut at {cut:?}");
                // Only the end of the last line is ever kept back.
                let ended = rewrite(&body[..*end]);
                assert!(
                    source.provisional() || given == ended,
                    "{body:?} cut at {cut:?}"
                );
            }
            take(source.advance(body, false), &mut given);
            assert_eq!(given, whole, "{body:?} cut at {cut:?}");
            assert!(!source.provisional());
        }
    }
}

/// The parser reads again only where a backtick turned out not to open
/// a code span, and from there. A tag that turns out to be a link or a
/// break was kept back until it had, however the answer was cut.
#[test]
fn only_a_stray_backtick_is_read_again() {
    let restarts = |body: &str| {
        let mut source = Source::default();
        (1..=body.len())
            .filter(|end| body.is_char_boundary(*end))
            .filter(|end| !matches!(source.advance(&body[..*end], true), Step::Append(_)))
            .count()
    };
    assert_eq!(
        restarts(
            "Intro\n\n---\nUse Vec<Option<String>> and `Vec<T>` here.  \n\n    code\n\n+++\n```rust\nfn a<T>() {}\n```\n- item\n"
        ),
        0
    );
    assert_eq!(
        restarts(
            &"| a<br>b<BR />c | <https://example.com/a?b=c> <me@example.com> x < y <kbd>k</kbd> |\n"
                .repeat(64)
        ),
        0
    );
    assert_eq!(restarts("a `code <x>\nstill` b <y>\n\nnext\n"), 0);
    assert_eq!(restarts("a ` lone <x>\n\nnext `b`\n"), 1);
}

/// What is kept back is the one unfinished word, and it is handed over
/// with the byte that says what it is.
#[test]
fn an_unfinished_tag_is_kept_back_until_it_is_known() {
    let mut source = Source::default();
    let mut advance = |body: &str, open: bool| match source.advance(body, open) {
        Step::Append(text) => (text, source.provisional()),
        step => panic!("{step:?}"),
    };
    assert_eq!(advance("see <", true), ("see ".into(), true));
    assert_eq!(advance("see <https://exa", true), (String::new(), true));
    assert_eq!(
        advance("see <https://example.com> or one<b", true),
        ("<https://example.com> or one".into(), true)
    );
    assert_eq!(
        advance("see <https://example.com> or one<br /", true),
        (String::new(), true)
    );
    assert_eq!(
        advance("see <https://example.com> or one<br />two Vec<Opt", true),
        ("<br>two Vec".into(), true)
    );
    assert_eq!(
        advance(
            "see <https://example.com> or one<br />two Vec<Option<",
            true
        ),
        ("\\<Option".into(), true)
    );
    // The answer ended there, so the `<` is only that.
    assert_eq!(
        advance(
            "see <https://example.com> or one<br />two Vec<Option<",
            false
        ),
        ("\\<".into(), false)
    );
}

/// Reading a `<` looks no further than the word it starts, so a line of
/// them is not read once for each.
#[test]
fn a_tag_is_read_no_further_than_its_word() {
    for (tag, rest) in [
        ("<https://example.com/a b", " c>"),
        ("<me@example.com b", " c>"),
        ("<Option<", "String>>"),
        ("<details ", "open>"),
    ] {
        let whole = format!("{tag}{rest}");
        assert_eq!(
            autolink(tag.as_bytes()),
            Scan::Nothing,
            "{tag:?} is settled by its own last byte"
        );
        assert_eq!(autolink(whole.as_bytes()), Scan::Nothing, "{whole:?}");
        assert_eq!(
            line_break(tag.as_bytes()),
            line_break(whole.as_bytes()),
            "{whole:?}"
        );
    }
    // Whitespace can still precede a line break's closing delimiter.
    assert_eq!(line_break(b"<br "), Scan::Unfinished);
    assert_eq!(line_break(b"<br x>"), Scan::Nothing);
    assert_eq!(line_break(b"<br />"), Scan::Whole(6));
}

/// TeX's delimiters are handed over in dollar signs, display math over
/// several lines on one, and what Markdown writers mean literally is
/// left as it is.
#[test]
fn tex_delimiters_are_handed_over_as_math() {
    for (body, expected) in [
        ("So \\(x^2\\) holds.", "So $\\(x^2\\)$ holds."),
        ("(\\( a_i \\)).", "($\\( a_i \\)$)."),
        (
            "Sum \\[ \\sum_i i \\] here.",
            "Sum $$\\[ \\sum_i i \\]$$ here.",
        ),
        (
            "Then\n\\[\na = b\n\\]\nafter\n",
            "Then\n$$\\[\u{2028}a = b\u{2028}\\]$$\nafter\n",
        ),
        (
            "\\[\r\na = 1\r\n\\]\r\n",
            "$$\\[\u{2029}a = 1\u{2029}\\]$$\r\n",
        ),
        ("> \\[\n> a\n> \\]\n", "> $$\\[\u{2028}a\u{2028}\\]$$\n"),
        (
            "- item\n  \\[\n  - x \\\\\n  + y\n  \\] done\n",
            "- item\n  $$\\[\u{2028}- x \\\\\u{2028}+ y\u{2028}\\]$$ done\n",
        ),
        ("$$\n- x\n# y\n$$\n", "$$\u{2028}- x\u{2028}# y\u{2028}$$\n"),
        // Indentation inside the math is the TeX's, past the list item's.
        (
            "- \\[\n    a &= b\n  \\]\n",
            "- $$\\[\u{2028}  a &= b\u{2028}\\]$$\n",
        ),
        ("\\[ x \\]\n", "$$\\[ x \\]$$\n"),
        ("$5 and $6, then \\(x\\).", "\\$5 and \\$6, then $\\(x\\)$."),
        // One price alone is closed by no dollar sign after white space.
        (
            "At $5 each, \\(r = 5q\\)\n\\(q\\) being how many.",
            "At $5 each, $\\(r = 5q\\)$\n$\\(q\\)$ being how many.",
        ),
        (
            "It costs $5:\n\\[\na = b\n\\]\n",
            "It costs $5:\n$$\\[\u{2028}a = b\u{2028}\\]$$\n",
        ),
        (
            "| $5 | \\(x\\) |\n| - | - |\n",
            "| $5 | $\\(x\\)$ |\n| - | - |\n",
        ),
    ] {
        assert_eq!(rewrite(body), expected, "{body:?}");
    }
    // Not math: joined to a word, regular expressions, words, citations,
    // task boxes, intervals, escaped backslashes, code, unbalanced or
    // dollar-holding TeX, TeX that does not typeset, and display math
    // a blank line or the answer's end leaves unclosed.
    for body in [
        "Call f\\(x\\) or \\(x\\)y.",
        "Match \\(.*\\) or \\([^)]*\\) or \\(\\d+\\).",
        "Escape \\( and \\) like \\(foo\\).",
        "See \\[1\\], \\[x\\] done, \\[WIP\\], \\[0, 1\\] and \\[a\\](b).",
        "A literal \\\\(x\\\\) backslash.",
        "Code `\\(x\\)` and\n\n```\n\\[\nx^2\n\\]\n```\n",
        "Braces \\(\\frac{1}{\\) and \\(a $ b\\).",
        "Bad \\(\\undefinedmacro\\) here.",
        "\\[\nnever\n\nclosed \\]\n",
        "\\[\nstill open",
        "\\[ x^2\nsplit \\]\n",
        // Escaped in addresses, and where a price's dollar sign could
        // pair with the one math is handed over in.
        "See [Avatar](https://en.wikipedia.org/wiki/Avatar_\\(2009_film\\)) now",
        "Open https://x.org/wiki/F_\\(2009_film\\) or [a](\\(x_1\\)).",
        "Costs $5 (\\(x\\)) and more",
        "Costs $$5 or \\[ x = 1 \\] and more",
        "Match \\([a-z]+\\) or \\(a.*b\\).",
    ] {
        assert_eq!(rewrite(body), body, "{body:?}");
    }
}

/// The parser takes any two dollar signs for math and keeps what is between
/// them from being read, so those of prices and shell variables are escaped.
#[test]
fn prices_and_shell_variables_are_not_handed_over_as_math() {
    for (body, expected) in [
        ("From $5 to **$10** now.", "From \\$5 to **\\$10** now."),
        (
            "It costs **$5**, or **$6** for $x$ of them.",
            "It costs **\\$5**, or **\\$6** for $x$ of them.",
        ),
        (
            "Set $A:$B, not `$HOME`, where\n$x$ holds.",
            "Set \\$A:\\$B, not `$HOME`, where\n$x$ holds.",
        ),
        // Its pair is on another line of the paragraph.
        ("From $5\nto **$10** now.", "From \\$5\nto **\\$10** now."),
        (
            "From $5 for \\(x\\) to **$10**.",
            "From \\$5 for $\\(x\\)$ to **\\$10**.",
        ),
        // A sign after the amount opens nothing, so the math is still math.
        (
            "De 5 $ à 10 $ si \\(x = 2\\).",
            "De 5 $ à 10 $ si $\\(x = 2\\)$.",
        ),
        // One left as it is could pair with the math.
        ("$3 and $5-$6, so a=$x$.", "\\$3 and \\$5-\\$6, so a=$x$."),
        // Backticks and `<...>` inside `$...$` math are part of the math, so
        // they never skip past its closing `$` or escape `<`.
        (
            "$x + `a$` and $5 to **$10**.",
            "$x + `a$` and \\$5 to **\\$10**.",
        ),
        (
            "$x + `a$ and `b` and $5 to **$10**.",
            "$x + `a$ and `b` and \\$5 to **\\$10**.",
        ),
        (
            "$x + <https://a.test/?q=$> and $5 to **$10**.",
            "$x + <https://a.test/?q=$> and \\$5 to **\\$10**.",
        ),
        (
            "$a < b$ and $5 to **$10**.",
            "$a < b$ and \\$5 to **\\$10**.",
        ),
        // A fenced code block interrupting a paragraph resets `dollars`.
        (
            "From $5 to **$10**.\n```\ncode\n```\nAnd $6",
            "From \\$5 to **\\$10**.\n```\ncode\n```\nAnd $6",
        ),
        (
            "From $5.\n```\ncode\n```\nAnd \\(x\\)",
            "From $5.\n```\ncode\n```\nAnd $\\(x\\)$",
        ),
    ] {
        assert_eq!(rewrite(body), expected, "{body:?}");
    }
    for body in [
        "Math $x$, $\\text{a $5-$6 b}$, $$y$$-$z$ and $f$(x).",
        "Over $a +\nb$ lines, and **$c$**.",
        // Nor does a line that starts with `=`, or one with a `|` in it, end
        // the paragraph and the formula.
        "The energy is $E\n= mc^2$, where $m$ is the mass.",
        "Let $|x| +\ny$ hold, with $z$.",
        "One price, $5, and one more\n\n$6-",
        "Already \\$5-\\$6.",
        // Code, which would show an escape.
        "`$A:$B`\n\n```sh\necho $A:$B\n```\n\n- Run:\n\n      echo $A:$B\n",
    ] {
        assert_eq!(rewrite(body), body, "{body:?}");
    }
}

/// A formula shows as written until what follows its dollar sign says that it
/// is no price, so "$5-$" is never math on its way to "$5-$10" (#6655).
#[test]
fn a_price_is_never_math_while_it_arrives() {
    let mut source = Source::default();
    let mut given = String::new();
    for (body, expected) in [
        ("From $5-$", "From \\$5-\\$"),
        ("From $5-$10", "From \\$5-\\$10"),
        ("From $5-$10 or $x$", "From \\$5-\\$10 or \\$x\\$"),
        ("From $5-$10 or $x$ a", "From \\$5-\\$10 or $x$ a"),
    ] {
        take(source.advance_append(body, true), &mut given);
        assert_eq!(given, expected);
    }
}

/// Math in TeX's delimiters shows as written while it streams, and when
/// it closes, or turns out not to be math, the parser is told to read
/// it again from where it opened rather than the whole answer again.
#[test]
fn open_tex_delimiters_show_as_written_until_they_close() {
    let mut source = Source::default();
    let mut given = String::new();
    take(source.advance("Area \\(\\pi r", true), &mut given);
    assert_eq!(given, "Area \\\\\\(\\pi r");
    assert!(source.provisional());
    let step = source.advance("Area \\(\\pi r^2\\) is", true);
    assert_eq!(
        step,
        Step::Replace {
            from: 5,
            text: "$\\(\\pi r^2\\)$ is".into()
        }
    );
    take(step, &mut given);
    assert_eq!(given, unfinished("Area \\(\\pi r^2\\) is"));

    // Display math over lines.
    let mut source = Source::default();
    let mut given = String::new();
    let body = "Intro\n\n\\[\n- a\n";
    take(source.advance(body, true), &mut given);
    assert_eq!(given, "Intro\n\n\\\\\\[\n\\- a\n");
    let step = source.advance("Intro\n\n\\[\n- a\n\\]\n", true);
    assert_eq!(
        step,
        Step::Replace {
            from: 7,
            text: "$$\\[\u{2028}- a\u{2028}\\]$$\n".into()
        }
    );

    // Nor is anything in it typeset by itself until then.
    let mut given = String::new();
    take(
        Source::default().advance("\\[\n\\(b\\) c\n", true),
        &mut given,
    );
    assert_eq!(given, "\\\\\\[\n\\(b\\) c\n");

    // A blank line ends it as text.
    let mut source = Source::default();
    let mut given = String::new();
    take(source.advance("\\[\nx\n", true), &mut given);
    take(source.advance("\\[\nx\n\nnext", true), &mut given);
    assert_eq!(given, "\\[\nx\n\nnext");

    // A backslash at the end of a delta may yet open math, so the
    // letters after it are not taken as plain text.
    let mut source = Source::default();
    let mut given = String::new();
    take(source.advance_append("Intro \\", true), &mut given);
    take(source.advance_append("Intro \\(x + y", true), &mut given);
    assert_eq!(given, unfinished("Intro \\(x + y"));

    // No restart for any cut of the math corpus.
    for body in &CORPUS[CORPUS.len() - 4..] {
        let mut source = Source::default();
        for end in (1..=body.len()).filter(|end| body.is_char_boundary(*end)) {
            let step = source.advance(&body[..end], true);
            assert!(!matches!(step, Step::Restart(_)), "{body:?} at {end}");
        }
    }
}

#[test]
fn a_rewritten_body_is_not_trusted_as_an_append() {
    let mut source = Source::default();
    assert_eq!(
        source.advance("one\ntwo\nthree", true),
        Step::Append("one\ntwo\nthree".into())
    );
    // Shorter than what was consumed: the caller's body is another text.
    assert_eq!(source.advance("one", true), Step::Restart("one".into()));
    assert_eq!(
        source.advance("one\n<b>", true),
        Step::Append("\n\\<b>".into())
    );
}
