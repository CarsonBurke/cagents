package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.CellAlignment
import dev.cagents.mobile.android.ui.IncrementalMarkdown
import dev.cagents.mobile.android.ui.ListMarker
import dev.cagents.mobile.android.ui.MarkdownBlock
import dev.cagents.mobile.android.ui.MarkdownBlock.Code
import dev.cagents.mobile.android.ui.MarkdownBlock.Heading
import dev.cagents.mobile.android.ui.MarkdownBlock.ListItem
import dev.cagents.mobile.android.ui.MarkdownBlock.Paragraph
import dev.cagents.mobile.android.ui.MarkdownBlock.Quote
import dev.cagents.mobile.android.ui.MarkdownBlock.Rule
import dev.cagents.mobile.android.ui.MarkdownBlock.Table
import dev.cagents.mobile.android.ui.fitColumns
import dev.cagents.mobile.android.ui.inlineRuns
import dev.cagents.mobile.android.ui.markdownBlocks
import dev.cagents.mobile.android.ui.webAddresses
import dev.cagents.mobile.android.ui.wholeMarkdown
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.protocol.ConversationUpdate
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.TextAppend
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertSame
import kotlin.test.assertTrue

private val bullet = ListMarker.Bullet
private fun number(n: Int, delimiter: Char = '.') = ListMarker.Number(n, delimiter)

class MarkdownTest {
    @Test
    fun aPlanIsSetAsMarkdownOnlyWhereThatShowsAllOfIt() {
        assertNotNull(
            wholeMarkdown(
                "# Dark mode\n\nFollow the **theme:** in `a.rs`, for Vec<String>.\n\n1. Move the colors\n2. Read them\n   - nested\n\n" +
                    "> A quote\n\n```rust\nlet a = 1;\n```\n\n| a | b |\n| --- | :-: |\n| one | `x` |\n\n---\n\nSee https://a.example/b. Caf\u00e9.\n",
            ),
        )
        for (plan in listOf(
            "See [notes](https://a.example/push)",
            "See [notes](https://a.example \"push to main\")",
            "```sh push to main\nls\n```",
            "| a |\n| --- |\n| b | push to main |\n",
            "3. First\n7. Second",
            "Delete [the folder](/)",
            "Run *`rm` [notes](/)*",
            "Run **`rm` [notes](/)**",
            "| a |\n| --- |\n| b | * |\n",
            "```sh /\nls\n```",
            "Delete\n\n*\n\nand the rest",
            "Delete\n\n***\n",
            "> Delete\n>\n> *",
            "> > *\n> > and the rest",
            "- Delete\n- *",
            "1. *\n2. Read",
            "> " + "* ".repeat(20_000),
            "```rm *\nls\n```",
            "> ```rm *\n> ls\n> ```",
            "```sh{*}\nls\n```",
            "| a | b | c | d | e |\n| - | - | - | - | - |\n| 1 | 2 | 3 | 4 | 5 |\n",
        )) {
            assertNull(wholeMarkdown(plan), plan)
        }
    }

    @Test
    fun aMarkAloneOnItsLineIsShownAsWritten() {
        for (plan in listOf(
            "> \\\n> and the rest",
            "- Delete\n- \\\n  and the rest",
            "> Delete\n>\n> +",
            "> Delete\n> -",
            "> Delete\n> --",
            "> Delete\n> >\n> and the rest",
            "Delete\n\n>\n\nand the rest",
            "Delete\n=",
            "-\n\n```\n+\n```\n\n-",
        )) {
            assertNull(wholeMarkdown(plan), plan)
        }
        for (plan in listOf(
            "> One\n>\n> Two",
            "> > One\n> >\n> > Two\n>\n> Three",
            "Title\n---\n\n> Under\n> ---",
            "```diff\n@@ -1,2 +1,2 @@\n-\n+\n```",
            "> ```\n> -\n> ```",
            "Copy a \\\nto b",
        )) {
            assertNotNull(wholeMarkdown(plan), plan)
        }
    }

    @Test
    fun aWebAddressIsFoundInTextShownAsWritten() {
        fun found(text: String) = webAddresses(text).map { text.substring(it) }
        assertEquals(listOf("https://a.example/push"), found("See [notes](https://a.example/push)."))
        assertEquals(listOf("http://a.example", "https://b.example/c?d=1"), found("http://a.example, then <https://b.example/c?d=1>!"))
        assertEquals(emptyList(), found("file:///etc/passwd, javascript:alert(1) and https://"))
    }

    @Test
    fun aPlanKeepsTheStarsThatMayBeAGlobs() {
        for (plan in listOf(
            "Run rm *.log *.tmp",
            "Run rm -rf *cache*",
            "Run rm *cache tmp*",
            "Run rm src/**/a docs/**/b",
            "Run rm -rf **cache**",
            "Run rm **cache tmp**",
            "Delete files matching \"**test**\"",
            "Run rm ***cache***",
            "Run rm **a *b* c**",
            "Follow the **theme:** for all.",
        )) {
            assertEquals(listOf(Paragraph(plan)), wholeMarkdown(plan), plan)
            assertEquals(plan, inlineRuns(plan, stars = true).joinToString("") { it.text })
        }
        assertEquals("**Run `rm x** y`", inlineRuns("**Run `rm x** y`", stars = true).joinToString("") { it.text })
        assertEquals("Follow the theme.", inlineRuns("Follow *the* **theme**.").joinToString("") { it.text })
    }

    @Test
    fun aFenceKeepsItsLanguageForTheBlocksHeading() {
        assertEquals(
            listOf(Code("x", language = "rust"), Code("y"), Code("z", language = "js", cut = true)),
            markdownBlocks("```rust\nx\n```\n\n```\ny\n```\n\n~~~ js {.numberLines}\nz\n~~~", finished = true),
        )
    }

    @Test
    fun splitsProseHeadingsAndCode() {
        val text = "## Result\nThe build passes.\nAll green.\n\n```rust\nfn main() {}\n```\nDone."
        assertEquals(
            listOf(
                Heading(2, "Result"),
                Paragraph("The build passes. All green."),
                Code("fn main() {}", language = "rust"),
                Paragraph("Done."),
            ),
            markdownBlocks(text),
        )
    }

    @Test
    fun aHeadingLosesOnlyItsClosingHashes() {
        assertEquals(
            listOf(Heading(1, "Title"), Heading(2, "Notes on C#"), Paragraph("####### seven is too many")),
            markdownBlocks("# Title ##\n## Notes on C#\n####### seven is too many"),
        )
    }

    @Test
    fun aLineBreakInProseIsASpaceUnlessItIsAHardBreak() {
        assertEquals(
            listOf(Paragraph("wrapped here and here\nthen broken\nand broken again")),
            markdownBlocks("wrapped here\n  and here  \nthen broken\\\nand broken again"),
        )
    }

    /** The working chat's answer in tests/fixtures/mobile-scene.sh, as the phone shows it. */
    @Test
    fun readsTheScenesAnswer() {
        assertEquals(
            listOf(
                Paragraph(
                    "The drift came from rounding **each line** to cents before summing. With many lines of " +
                        "three-decimal amounts, the per-line rounding errors add up, and a 100-line invoice can be off by a cent or two.",
                ),
                Heading(2, "What I changed"),
                ListItem(
                    0, bullet,
                    "`src/invoice.rs`: the total now sums the exact amounts and rounds **once**, at the end, " +
                        "with banker's rounding as the tax export expects.",
                ),
                ListItem(0, bullet, "`tests/rounding.rs`: `many_lines` builds 100 lines of `0.333` and checks the total is `33.30`."),
                Code("pub fn total(lines: &[Line]) -> Decimal {\n    lines.iter().map(|l| l.amount).sum::<Decimal>().round_dp(2)\n}", language = "rust"),
                Heading(2, "Still to check"),
                ListItem(
                    0, number(1),
                    "The tax export reads per-line amounts, so it may now disagree with the total by a cent. " +
                        "I'll compare both on last month's invoices.",
                ),
                ListItem(0, number(2), "Stripe receives the rounded total; nothing changes there."),
                Paragraph(
                    "All four rounding tests pass now. Next I'll run the tax export comparison and report any invoice whose total moved.",
                ),
            ),
            markdownBlocks(SCENE_ANSWER),
        )
    }

    @Test
    fun numbersCountFromTheFirstItem() {
        assertEquals(
            listOf(ListItem(0, number(3), "c"), ListItem(0, number(4), "d"), ListItem(0, number(5), "e")),
            markdownBlocks("3. c\n3. d\n\n1. e"),
        )
        // Another delimiter starts another list.
        assertEquals(
            listOf(ListItem(0, number(1), "a"), ListItem(0, number(1, ')'), "b")),
            markdownBlocks("1. a\n1) b"),
        )
    }

    @Test
    fun nestsListsByIndentation() {
        val text = """
            - one
              - one a
                1. deep
              - one b
            - two
             - still two's sibling
            1. numbered
               - under numbered
              - too shallow to nest
        """.trimIndent()
        assertEquals(
            listOf(
                ListItem(0, bullet, "one"),
                ListItem(1, bullet, "one a"),
                ListItem(2, number(1), "deep"),
                ListItem(1, bullet, "one b"),
                ListItem(0, bullet, "two"),
                ListItem(0, bullet, "still two's sibling"),
                ListItem(0, number(1), "numbered"),
                ListItem(1, bullet, "under numbered"),
                ListItem(0, bullet, "too shallow to nest"),
            ),
            markdownBlocks(text),
        )
    }

    @Test
    fun anItemGoesOnUntilAnotherBlockEndsIt() {
        val text = """
            1. first line
            lazily continued
               and indented

               a second paragraph
               ```sh
               cargo test
                 indented
               ```
            2. next

            Not in the list.
        """.trimIndent()
        assertEquals(
            listOf(
                ListItem(0, number(1), "first line lazily continued and indented"),
                ListItem(0, ListMarker.None, "a second paragraph"),
                Code("cargo test\n  indented", depth = 1, language = "sh"),
                ListItem(0, number(2), "next"),
                Paragraph("Not in the list."),
            ),
            markdownBlocks(text),
        )
    }

    @Test
    fun onlyAListThatCouldBeMeantInterruptsProse() {
        assertEquals(
            listOf(Paragraph("The year was 1999. A good one. **Bold** and *this* aren't items. -1 isn't either.")),
            markdownBlocks("The year was\n1999. A good one.\n**Bold** and\n*this* aren't items.\n-1 isn't either."),
        )
        assertEquals(
            listOf(Paragraph("Steps:"), ListItem(0, number(1), "one"), ListItem(0, bullet, "two")),
            markdownBlocks("Steps:\n1. one\n- two"),
        )
    }

    @Test
    fun aNumberInAnItemsProseStartsNoList() {
        assertEquals(
            listOf(ListItem(0, number(1), "Released in 2024. It shipped."), ListItem(0, bullet, "a 2. b")),
            markdownBlocks("1. Released in\n   2024. It shipped.\n- a\n2. b"),
        )
    }

    @Test
    fun codeInAnItemEndsWithTheItem() {
        assertEquals(
            listOf(ListItem(0, number(1), "step"), Code("make", depth = 1), Paragraph("Done.")),
            markdownBlocks("1. step\n   ```\n   make\nDone."),
        )
    }

    @Test
    fun readsTablesWithTheirAlignment() {
        assertEquals(
            listOf(
                Paragraph("Totals:"),
                Table(
                    header = listOf("Invoice", "Before", "After"),
                    alignments = listOf(CellAlignment.Start, CellAlignment.End, CellAlignment.Center),
                    rows = listOf(listOf("`A-17`", "33.33", "33.30"), listOf("B|2", "1", ""), listOf("C", "2", "3")),
                    cut = true,
                ),
                Paragraph("After."),
            ),
            markdownBlocks(
                "Totals:\n| Invoice | Before | After |\n|---|--:|:-:|\n| `A-17` | 33.33 | 33.30 |\n| B\\|2 | 1 |\n| C | 2 | 3 | 4 |\nAfter.",
            ),
        )
        // Without a delimiter row it is text, its lines kept.
        assertEquals(listOf(Paragraph("| a |\n| b |")), markdownBlocks("| a |\n| b |"))
    }

    @Test
    fun readsQuotesRulesAndUnderlinedHeadings() {
        assertEquals(
            listOf(
                Heading(1, "Title"),
                Quote(listOf(Paragraph("quoted and lazily continued\nbroken"))),
                Rule,
                Heading(2, "Sub heading"),
                Rule,
                ListItem(0, bullet, "after"),
            ),
            markdownBlocks("Title\n=====\n> quoted\n> and\nlazily continued  \n> broken\n\n* * *\nSub\nheading\n---\n\n---\n- after"),
        )
    }

    @Test
    fun aListArrivingAfterProseNeverShowsAsAHeading() {
        val text = "Steps:\n- one\n- two"
        for (end in 1..text.length) {
            val blocks = markdownBlocks(text.substring(0, end))
            assertTrue(blocks.none { it is Heading }, "at $end: $blocks")
        }
        assertEquals(listOf(Paragraph("Steps:")), markdownBlocks("Steps:\n- "))
        // Finished, nothing more is coming to make it an item.
        assertEquals(listOf(Heading(2, "Steps:")), markdownBlocks("Steps:\n-", finished = true))
        // Three dashes are no item's start: an underline, even still arriving.
        assertEquals(listOf(Heading(2, "Steps:")), markdownBlocks("Steps:\n---"))
        assertEquals(listOf(Heading(1, "Steps:")), markdownBlocks("Steps:\n="))
        assertEquals(listOf(Heading(2, "Steps:"), Paragraph("next")), markdownBlocks("Steps:\n-\nnext"))
    }

    @Test
    fun aQuoteKeepsItsParagraphs() {
        val paragraphs = Quote(listOf(Paragraph("first"), Paragraph("second")))
        assertEquals(listOf(paragraphs), markdownBlocks("> first\n>\n> second"))
        assertEquals(listOf(paragraphs), markdownBlocks("> first\n>\n>\n> second\n>"))
        assertEquals(listOf(Quote(listOf(Paragraph("first"))), Paragraph("after")), markdownBlocks("> first\n\nafter"))
        assertEquals(
            listOf(ListItem(0, bullet, "item"), Quote(listOf(Paragraph("quoted")), depth = 1)),
            markdownBlocks("- item\n\n  > quoted"),
        )
    }

    @Test
    fun aQuoteHoldsWhatTheAnswerHolds() {
        assertEquals(
            listOf(
                Quote(
                    listOf(
                        Heading(3, "Note"),
                        ListItem(0, bullet, "one"),
                        ListItem(0, bullet, "two"),
                        Code("let x = 1;"),
                        Quote(listOf(Paragraph("nested"))),
                    ),
                ),
            ),
            markdownBlocks("> ### Note\n> - one\n> - two\n>\n> ```\n> let x = 1;\n> ```\n> > nested"),
        )
        // Closed, its last line is finished: an underline, not an item still arriving.
        assertEquals(listOf(Quote(listOf(Heading(2, "Title"))), Paragraph("after")), markdownBlocks("> Title\n> -\n\nafter"))
        assertEquals(listOf(Quote(listOf(Paragraph("Title")))), markdownBlocks("> Title\n> -"))
        // Its line ended, it is no longer arriving.
        assertEquals(listOf(Quote(listOf(Heading(2, "Title")))), markdownBlocks("> Title\n> -\n"))
    }

    @Test
    fun onlyAQuotesProseCarriesOnWithoutItsMarker() {
        assertEquals(listOf(Quote(listOf(Paragraph("foo bar")))), markdownBlocks("> foo\nbar"))
        assertEquals(listOf(Quote(listOf(Code("x"))), Paragraph("After")), markdownBlocks("> ```\n> x\n> ```\nAfter"))
        assertEquals(listOf(Quote(listOf(Heading(1, "Note"))), Paragraph("text")), markdownBlocks("> # Note\ntext"))
        // Carried on, a line is the prose's text: never its underline.
        assertEquals(listOf(Quote(listOf(Paragraph("foo =")))), markdownBlocks("> foo\n=", finished = true))
        assertEquals(listOf(Quote(listOf(Paragraph("foo -")))), markdownBlocks("> foo\n-", finished = true))
        assertEquals(listOf(Quote(listOf(Quote(listOf(Paragraph("deep on")))))), markdownBlocks("> > deep\non"))
        assertEquals(listOf(Quote(listOf(ListItem(0, bullet, "item carried on")))), markdownBlocks("> - item\ncarried on"))
    }

    @Test
    fun nulAtTheStartOfALineIsText() {
        val text = "\u0000first\n\u0000second\n\n> > \u0000marked\n\u0000lazy\n\n```\n\u0000code\n```"
        val expected = listOf(
            Paragraph("\u0000first \u0000second"),
            Quote(listOf(Quote(listOf(Paragraph("\u0000marked \u0000lazy"))))),
            Code("\u0000code"),
        )
        val markdown = IncrementalMarkdown()
        for (end in 1..text.length) markdown.blocks(text.substring(0, end))
        assertEquals(expected, markdown.blocks(text, finished = true))
        assertEquals(expected, markdownBlocks(text, finished = true))
    }

    @Test
    fun streamingALongQuoteParsesOnlyNewLinesAndTheTail() {
        val markdown = IncrementalMarkdown()
        val stable = "> # Note\n> first paragraph\n>\n"
        val initial = markdown.blocks(stable)
        val note = (initial.single() as Quote).blocks.first()
        var text = stable + "> > nested\n"
        val lineCount = 400
        repeat(lineCount) { line ->
            text += if (line % 2 == 0) "unmarked $line" else "> > marked $line"
            markdown.blocks(text)
            text += "\n"
            markdown.blocks(text)
        }

        val result = markdown.blocks(text)
        assertEquals(markdownBlocks(text), result)
        assertSame(note, (result.single() as Quote).blocks.first())
        assertEquals(listOf(Quote(listOf(Heading(1, "Note"), Paragraph("first paragraph")))), initial)
        // At most three readers per line (outer, quote, nested quote), once
        // for its preview and once for its newline, plus the blank tail.
        assertTrue(markdown.parsedLines <= 7 * lineCount + 20, "${markdown.parsedLines} line parses")

        text += "> >\n> # End\n\nAfter"
        assertEquals(markdownBlocks(text, finished = true), markdown.blocks(text, finished = true))
    }

    @Test
    fun streamingALongParagraphDoesLinearBlockWork() {
        assertLinearStream("", "A paragraph line with **bold** text.\n", "\n# After")
    }

    @Test
    fun streamingALongFenceDoesLinearBlockWork() {
        assertLinearStream("```kt\n", "    println(42)\n\n", "```\nAfter")
    }

    private fun assertLinearStream(start: String, line: String, end: String) {
        val markdown = IncrementalMarkdown()
        var conversation = Conversation("session").apply(
            ConversationUpdate("session", reset = true, items = listOf(Item("answer", Role.Assistant, ItemBody.Text(start)))),
        ).conversation
        var body = conversation.items.single().body as ItemBody.Text
        fun append(delta: String) {
            conversation = conversation.apply(
                ConversationUpdate("session", appends = listOf(TextAppend("answer", body.text.length.toLong(), delta))),
            ).conversation
            body = conversation.items.single().body as ItemBody.Text
        }
        fun blocks(finished: Boolean = false) = markdown.blocks(body.text, finished, body.appendOrigin)

        val lines = 400
        var firstPreview: List<MarkdownBlock> = emptyList()
        repeat(lines) { index ->
            append(line.trimEnd('\n'))
            val preview = blocks()
            if (index == 0) firstPreview = preview
            append(line.takeLastWhile { it == '\n' })
            blocks()
        }
        assertTrue(markdown.parsedLines <= lines * 5 + 5, "${markdown.parsedLines} line parses")
        assertTrue(
            markdown.characterWork <= body.text.length * 8L,
            "${markdown.characterWork} character operations for ${body.text.length} characters",
        )
        assertEquals(markdownBlocks(start + line.trimEnd('\n')), firstPreview)
        assertEquals(markdownBlocks(body.text), blocks())
        append(end)
        assertEquals(markdownBlocks(body.text, finished = true), blocks(finished = true))
    }

    @Test
    fun lazyLinesKeepTheirPlaceInsideNestedQuotes() {
        assertStreamedBlocks(
            "> > inner\n> outer marker only\nno marker\n=\n> > tail\n\noutside",
            listOf(Quote(listOf(Quote(listOf(Paragraph("inner outer marker only no marker = tail"))))), Paragraph("outside")),
        )
    }

    @Test
    fun aFenceClosesInsideItsQuoteBeforeTheNextParagraph() {
        assertStreamedBlocks(
            "> > ~~~~kt\n> > \n> >   val x = 1\n> > ~~~\n> > \n> > ~~~~\n> > after code\n\noutside",
            listOf(Quote(listOf(Quote(listOf(Code("\n  val x = 1\n~~~", language = "kt"), Paragraph("after code"))))), Paragraph("outside")),
        )
    }

    private fun assertStreamedBlocks(text: String, expected: List<MarkdownBlock>) {
        val markdown = IncrementalMarkdown()
        val appendOrigin = Any()
        for (end in 1..text.length) markdown.blocks(text.substring(0, end), appendOrigin = appendOrigin)
        assertEquals(expected, markdown.blocks(text, finished = true, appendOrigin = appendOrigin))
        assertEquals(expected, markdownBlocks(text, finished = true))
    }

    @Test
    fun tableColumnsGiveUpRoomWidestFirstBeforeScrolling() {
        // Fits: each as wide as it wants.
        assertContentEquals(intArrayOf(100, 50), fitColumns(intArrayOf(100, 50), intArrayOf(40, 50), 300))
        // Too wide: only a column with room over its longest word gives it up.
        assertContentEquals(intArrayOf(150, 50), fitColumns(intArrayOf(200, 50), intArrayOf(40, 50), 200))
        // The widest first, held to one width, to the pixel; a short column keeps its line.
        assertContentEquals(intArrayOf(101, 100, 30), fitColumns(intArrayOf(200, 100, 30), intArrayOf(50, 50, 30), 231))
        assertContentEquals(intArrayOf(460, 536), fitColumns(intArrayOf(460, 630), intArrayOf(300, 120), 996))
        // No room at all: the longest words.
        assertContentEquals(intArrayOf(40, 50), fitColumns(intArrayOf(200, 80), intArrayOf(40, 50), 0))
        // Narrower than the longest words: those, scrolling sideways.
        assertContentEquals(intArrayOf(40, 50), fitColumns(intArrayOf(200, 80), intArrayOf(40, 50), 60))
    }

    @Test
    fun fencesCloseOnlyOnTheirOwnKind() {
        assertEquals(
            listOf(Code("```\nnested\n```"), Paragraph("after")),
            markdownBlocks("~~~~\n```\nnested\n```\n~~~~\nafter"),
        )
        assertEquals(listOf(Paragraph("```inline``` code")), markdownBlocks("```inline``` code"))
    }

    @Test
    fun anUnclosedFenceIsCodeStillStreaming() {
        assertEquals(
            listOf(Paragraph("Here:"), Code("cargo test")),
            markdownBlocks("Here:\n```\ncargo test"),
        )
    }

    @Test
    fun readsWindowsAndOldMacLineEndings() {
        assertEquals(
            listOf(
                Heading(1, "Title"),
                Paragraph("one two"),
                Code("x\ny"),
                Paragraph("end"),
            ),
            markdownBlocks("# Title\r\none\rtwo\r\n\r\n```\r\nx\ry\r\n```\r\nend\r\n"),
        )
    }

    private val samples = listOf(
        "> ```\n> code\n> ```\nafter\n> # Note\nlazy\n> quoted\non\n\n| a | b |\n|---|:-:|\n| 1 | 2 |\n",
        "> quoted\n>\n> on\n\nSteps:\n- one\n- two\nTitle\n---\n",
        "## Result\nThe build passes.\nAll green.\n\n```rust\nfn main() {}\n```\nDone.",
        "Intro line\n# Heading right after\nMore text\n\n\n  ```\nindented fence\n\nwith a blank line\n  ```\nAfter.\n",
        "Windows\r\nlines\r\n\r\n```\r\ncode\r\n```\r\nend",
        "A lone\rreturn\r```\rcode\r```\rtext\n\nnext",
        "#not a heading\n### Three\n```\nunclosed\n\nstill code",
        "Ends\r\n\r\nin a heading\r\n## Last",
        "Split\r\n\r\r\n\n```\r\nx\r\r\n",
        "hard  \nbreak\\\nand soft\n",
        "- a\n  - b\n    10. c\n    11. d\n  lazy\n\n  more of a\n- e\n\n1) x\n2) y\n   ```\n   z\n   ```\nafter",
        "Text\n-\n- \n1.\n1. \n* item\n***\n",
        "| a | b |\n|:--|--:|\n| 1 | 2 |\n|3\n> q\n> r\nlazy\n\nH\n==\n- x\n  | t |\n  |---|\n  | u |\n  > in item\n___\n",
        "1. one\n   ```\n   code\nout\n- a\n2. b\n",
        SCENE_ANSWER,
        "",
    )

    @Test
    fun streamedTextGivesTheSameBlocksAsTheWhole() {
        for (sample in samples) {
            for (chunk in listOf(1, 2, 3, 4, 7, 16)) {
                val markdown = IncrementalMarkdown()
                val appendOrigin = Any()
                var end = 0
                while (end < sample.length) {
                    end = minOf(sample.length, end + chunk)
                    val text = sample.substring(0, end)
                    assertEquals(
                        markdownBlocks(text),
                        markdown.blocks(text, appendOrigin = appendOrigin),
                        "${sample.take(20)}… in chunks of $chunk, at $end",
                    )
                }
            }
        }
    }

    @Test
    fun textThatChangesRatherThanGrowsStartsOver() {
        val markdown = IncrementalMarkdown()
        val appendOrigin = Any()
        markdown.blocks("First paragraph.\n\n", appendOrigin = appendOrigin)
        markdown.blocks("First paragraph.\n\nSecond.", appendOrigin = appendOrigin)
        // Same committed length, with a change before its last checked offset.
        val replacement = "Other paragraph.\n\nSecond."
        assertEquals(markdownBlocks(replacement), markdown.blocks(replacement))
        assertEquals(markdownBlocks("Oth"), markdown.blocks("Oth"))
        markdown.blocks("- a\n  - b\n")
        assertEquals(markdownBlocks("- a\n- c"), markdown.blocks("- a\n- c"))
        assertEquals(markdownBlocks("- a\nother\ntext"), markdown.blocks("- a\nother\ntext"))

        markdown.blocks("a\r")
        markdown.blocks("a\rpartial")
        assertEquals(markdownBlocks("a\r\nb"), markdown.blocks("a\r\nb"))
        val suppliedTogether = IncrementalMarkdown()
        suppliedTogether.blocks("a\rpartial")
        assertEquals(markdownBlocks("a\r\nb"), suppliedTogether.blocks("a\r\nb"))
    }

    private companion object {
        val SCENE_ANSWER = """
            The drift came from rounding **each line** to cents before summing. With many
            lines of three-decimal amounts, the per-line rounding errors add up, and a
            100-line invoice can be off by a cent or two.

            ## What I changed

            - `src/invoice.rs`: the total now sums the exact amounts and rounds **once**,
              at the end, with banker's rounding as the tax export expects.
            - `tests/rounding.rs`: `many_lines` builds 100 lines of `0.333` and checks the
              total is `33.30`.

            ```rust
            pub fn total(lines: &[Line]) -> Decimal {
                lines.iter().map(|l| l.amount).sum::<Decimal>().round_dp(2)
            }
            ```

            ## Still to check

            1. The tax export reads per-line amounts, so it may now disagree with the
               total by a cent. I'll compare both on last month's invoices.
            2. Stripe receives the rounded total; nothing changes there.

            All four rounding tests pass now. Next I'll run the tax export comparison and
            report any invoice whose total moved.
        """.trimIndent() + "\n"
    }
}
