package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.IncrementalMarkdown
import dev.cagents.mobile.android.ui.InlineRun
import dev.cagents.mobile.android.ui.ListMarker
import dev.cagents.mobile.android.ui.MarkdownBlock.Heading
import dev.cagents.mobile.android.ui.MarkdownBlock.ListItem
import dev.cagents.mobile.android.ui.MarkdownBlock.Paragraph
import dev.cagents.mobile.android.ui.MarkdownBlock.Quote
import dev.cagents.mobile.android.ui.MathSource
import dev.cagents.mobile.android.ui.inlineRuns
import dev.cagents.mobile.android.ui.markdownBlocks
import dev.cagents.mobile.android.ui.wholeMarkdown
import java.lang.management.ManagementFactory
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/** The cases of the desktop's chat_ui/markdown/tests.rs and markdown_source/tests.rs, as the phone reads them. */
class MathReadingTest {
    private fun math(text: String): List<MathSource> = inlineRuns(text).mapNotNull { it.math }
    private fun tex(text: String): List<String> = math(text).map { it.tex }
    private fun said(text: String): String = inlineRuns(text).joinToString("") { it.text }

    /** The formulas of an answer read whole, as its blocks hold them. */
    private fun answer(text: String): List<MathSource> = markdownBlocks(text, finished = true).flatMap {
        when (it) {
            is Paragraph -> math(it.text)
            is ListItem -> math(it.text)
            is Heading -> math(it.text)
            is Quote -> it.blocks.flatMap { block -> math((block as Paragraph).text) }
            else -> emptyList()
        }
    }

    @Test
    fun mathInDollarSignsIsMath() {
        assertEquals(
            listOf(
                InlineRun("Energy is "),
                InlineRun("\$E = mc^2\$", math = MathSource("E = mc^2", false, "\$E = mc^2\$")),
                InlineRun(", and "),
                InlineRun("\$\\alpha_i\$", math = MathSource("\\alpha_i", false, "\$\\alpha_i\$")),
                InlineRun(" too."),
            ),
            inlineRuns("Energy is \$E = mc^2\$, and \$\\alpha_i\$ too."),
        )
        assertEquals(listOf("\\lambda"), tex("TD(\$\\lambda\$) backs up"))
        assertEquals(listOf(MathSource("\\sum_{i=1}^n i", true, "\$\$\\sum_{i=1}^n i\$\$")), math("The sum \$\$\\sum_{i=1}^n i\$\$ is quadratic."))
        // A dollar sign within the formula's own braces, or escaped, doesn't end it.
        assertEquals(listOf("\\text{a \$b\$ c} + 1"), tex("\$\\text{a \$b\$ c} + 1\$"))
        assertEquals(listOf("\\\$5 + x"), tex("\$\\\$5 + x\$"))
    }

    @Test
    fun shellExpansionsKeepTheirDollarsBesideFunctionNotation() {
        for (shell in listOf(
            "\${A}/\${B}",
            "\$(a)/\$(b)",
            "\${root}/\$(whoami)",
            "\$HOME/\${dir}",
            "\$PATH:\$_HOME",
            "\$prefix-\$(date)",
            "\$prefix\$(date)",
            "\$prefix\${suffix}",
            "\$HOME.\${ext}",
            "\$(cmd)\${suffix}",
        )) {
            assertEquals(emptyList(), math(shell), shell)
            assertEquals(shell, said(shell))
        }
        val mixed = "Use \${A}/\${B} to calculate \$f\$(x)."
        assertEquals(listOf("f"), tex(mixed))
        assertEquals(mixed, said(mixed))
    }

    @Test
    fun pricesVariablesCodeAndUnclosedDollarsAreNot() {
        for (text in listOf(
            "It costs \$5 and \$10.",
            "From \$5-\$10 a month.",
            "Set \$PATH:\$HOME and \$HOME/\$USER first.",
            "Between \$20,000 and \$30,000",
            "A lone \$ sign, and \$ spaced \$.",
            "Still streaming \$\\frac{a}{b",
            "Braces \$}\$ apart",
            "Pay \$5, or set `\$HOME`",
            "Open https://a.example/\$x\$/b now",
            "\$\$\$\$ and \$\$ \$\$",
        )) {
            assertEquals(emptyList(), math(text), text)
            assertEquals(text.replace("`", ""), said(text), text)
        }
        assertEquals(emptyList(), math("Use `\$x\$` or ``\$\$y\$\$`` literally."))
        assertEquals("Use \$x\$ or \$\$y\$\$ literally.", said("Use `\$x\$` or ``\$\$y\$\$`` literally."))
        assertEquals(emptyList(), answer("```\n\$\$a^2\$\$\n```"))
    }

    @Test
    fun bracketsAreMathOnlyWhereTheyHoldSome() {
        assertEquals(listOf("E = mc^2", " \\alpha_i "), tex("Energy \\(E = mc^2\\) and \\( \\alpha_i \\)."))
        assertEquals(listOf(MathSource(" \\sum_i i ", true, "\\[ \\sum_i i \\]")), math("Sum \\[ \\sum_i i \\] here."))
        assertEquals(listOf("a + b = c", "v_{max} = 5", "loss = e^x", "\\text{rate} = r"), tex("So \\[a + b = c\\], \\[v_{max} = 5\\], \\[loss = e^x\\] and \\[\\text{rate} = r\\]."))
        assertEquals(listOf("Profit = Revenue - Cost"), tex("So \\[Profit = Revenue - Cost\\]."))
        assertEquals(listOf("x"), tex("\$5 and \$6, then \\(x\\)."))
        for (text in listOf(
            "Call f\\(x\\) or \\(x\\)y.",
            "Match \\(.*\\) or \\([^)]*\\) or \\([a-z]+\\) or \\(a.*b\\).",
            "Escape \\( and \\) like \\(foo\\).",
            "See \\[1\\], \\[x\\] done, \\[WIP\\], \\[0, 1\\] and \\[a\\](b).",
            "Run tool \\[--output=FILE\\] \\[-o <file>\\] \\[--dry\\_run\\] \\[--n=1\\] \\[--level = 2\\] path.",
            "Set \\[MAX_SIZE=10\\] here.",
            "A literal \\\\(x\\\\) backslash.",
            "Braces \\(\\frac{1}{\\) and \\(a \$ b\\).",
            "Costs \$5 (\\(x\\)) and more",
            "See [Avatar](https://a.example/Avatar_\\(2009_film\\)) now",
        )) {
            assertEquals(emptyList(), math(text), text)
        }
        assertEquals("See [1] and f(x).", said("See \\[1\\] and f\\(x\\)."))
        assertEquals("https://a.example/Avatar_(2009_film)", inlineRuns("[Avatar](https://a.example/Avatar_\\(2009_film\\))").single().link)
    }

    @Test
    fun pricesLeaveTheMarkdownBetweenThem() {
        assertEquals(
            listOf(InlineRun("Plans: "), InlineRun("\$5", bold = true), InlineRun(" a month or "), InlineRun("\$10", bold = true), InlineRun(" a year")),
            inlineRuns("Plans: **\$5** a month or **\$10** a year"),
        )
        assertEquals(listOf("src/\$id.tsx", "src/\$x.tsx"), inlineRuns("[a](src/\$id.tsx) and [b](src/\$x.tsx)").mapNotNull { it.link })
        // The second price's sign opens nothing, but what follows may.
        assertEquals(listOf("x"), tex("From \$5-\$10 where \$x\$ holds"))
        assertEquals(listOf("x"), tex("From \$5-\$10 where \\(x\\) holds"))
    }

    @Test
    fun bracketsInAHeadingOrACellNeedMathInThem() {
        for (text in listOf("\\[Unreleased\\]", "\\[x\\]", "\\[1\\]")) {
            assertEquals(emptyList(), inlineRuns(text, lines = false).mapNotNull { it.math }, text)
        }
        assertEquals("x^2", inlineRuns("\\[x^2\\]", lines = false).single().math?.tex)
        assertEquals("x", inlineRuns("\\[x\\]").single().math?.tex)
    }

    @Test
    fun mathNoTypesetterKnowsIsItsSourceOrTheBracketsItEscaped() {
        assertEquals(InlineRun("\$\\nope\$", code = true), math("\$\\nope\$").single().undrawn)
        assertEquals(InlineRun("(\\d+)"), math("Match \\(\\d+\\)").single().undrawn)
        assertEquals(InlineRun("\\[\n\\nope\n\\]", code = true), answer("\\[\n\\nope\n\\]").single().undrawn)
    }

    /** The desktop looks no further than the line; here a paragraph's lines are already one. */
    @Test
    fun mathInBracketsMayBreakItsLine() {
        assertEquals(listOf("a + b"), answer("So \\(a +\nb\\) holds").map { it.tex })
    }

    @Test
    fun manyOpenBracketsStayFast() {
        for (line in listOf("a \\[\n", "- a \\[\n", "\\[\n", "> a \\[\n")) {
            val text = line.repeat(5000)
            val markdown = IncrementalMarkdown()
            assertEquals(markdownBlocks(text, finished = true, math = false), markdown.blocks(text, finished = true).toList(), line)
            // Each line once, and a few times over the lines that one formula may have.
            assertTrue(markdown.parsedLines < 5000 * 5, "$line read ${markdown.parsedLines} lines")
        }
        // One word, which each bracket asks about. The thread's own time, however busy the computer is.
        val clock = ManagementFactory.getThreadMXBean()
        val began = clock.currentThreadCpuTime
        assertTrue(inlineRuns("\\([".repeat(100_000)).none { it.math != null })
        assertTrue(clock.currentThreadCpuTime - began < 5_000_000_000)
        math("\\( ".repeat(20_000))
        math("\${a ".repeat(20_000))
    }

    @Test
    fun mathStillOpensAfterAFewLinesThatOnlySeemedTo() {
        val formula = "Then\n\\[\n- x\n\\]"
        assertEquals(listOf("\n- x\n"), answer("a \\[\n> b\n\n".repeat(20) + formula).map { it.tex })
        assertEquals(listOf("\n- x\n"), answer("a \\[\n}\n".repeat(3) + formula).map { it.tex })
    }

    @Test
    fun marksInMathAndCodeSetNothing() {
        assertEquals(listOf("a*b*c"), tex("So \$a*b*c\$ holds"))
        assertEquals(
            listOf(InlineRun("Use ", bold = true), InlineRun("a**b", code = true, bold = true), InlineRun(" and ", bold = true), InlineRun("\$x\$", bold = true, math = MathSource("x", false, "\$x\$"))),
            inlineRuns("**Use `a**b` and \$x\$**"),
        )
        assertEquals("a`b", inlineRuns("`` a`b ``").single { it.code }.text)
        assertEquals("*not* and snake_case", said("\\*not\\* and snake\\_case"))
        assertEquals("C:\\temp", said("C:\\temp"))
        // A character of the kind atoms are is itself.
        assertEquals("\uE0A0 main and x", said("\uE0A0 main and `x`"))
    }

    @Test
    fun displayMathOverLinesIsOneFormula() {
        assertEquals(
            listOf(Paragraph("\$\$\n\\begin{aligned}\n- a &= b \\\\\n+ c &= d\n\\end{aligned}\n\$\$"), Paragraph("After.")),
            markdownBlocks("\$\$\n\\begin{aligned}\n- a &= b \\\\\n+ c &= d\n\\end{aligned}\n\$\$\n\nAfter.\n", finished = true),
        )
        assertEquals(listOf("\n\\sum_{i=1}^n i\n"), answer("The sum\n\\[\n\\sum_{i=1}^n i\n\\]\nis quadratic.").map { it.tex })
        assertEquals(listOf("\nx\n= \\frac{1}{2}\n"), answer("> \\[\n> x\n> = \\frac{1}{2}\n> \\]\n").map { it.tex })
        assertEquals(listOf("\nx\n===\n# y\n"), answer("\$\$\nx\n===\n# y\n\$\$").map { it.tex })
        assertEquals(
            listOf(ListItem(0, ListMarker.Bullet, "item \$\$\n- x \\\\\n+ y\n\$\$ done"), ListItem(0, ListMarker.Bullet, "next")),
            markdownBlocks("- item\n  \$\$\n  - x \\\\\n  + y\n  \$\$ done\n- next", finished = true),
        )
        assertEquals(listOf(" x "), answer("So\n\\[ x \\]\nholds").map { it.tex })
    }

    @Test
    fun whatNeverClosesReadsAsItDid() {
        for (text in listOf(
            "\$\$\n- a\n- b\n\nnever closed \$\$",
            "\\[\n# Title\n\nclosed \\]",
            "\$\$\n> quoted\n> \$\$",
            "> \$\$\n> a\nlazy \$\$",
            "\$\$ a\n```\n\$\$\n```",
            "\$\$ a `b`\n- c\n\$\$",
            "\$\$ a }\n- c\n\$\$",
            "\$\$\n- a \\[\n- b\n\n- c",
        )) {
            assertEquals(markdownBlocks(text, finished = true, math = false), markdownBlocks(text, finished = true), text)
        }
        assertEquals(
            listOf(Paragraph("\$\$"), ListItem(0, ListMarker.Bullet, "a"), ListItem(0, ListMarker.Bullet, "b")),
            markdownBlocks("\$\$\n- a\n- b", finished = true),
        )
    }

    @Test
    fun aFormulaShowsAsWrittenUntilItCloses() {
        val text = "Then\n\\[\n- a \\\\\n+ b\n\\]\nafter \\(y\\) end\n\n\$\$\n# c\n\$\$\n"
        // Nothing in it is taken for the start of a list or a heading meanwhile.
        for (end in 1..text.length) {
            val blocks = markdownBlocks(text.substring(0, end))
            assertEquals(blocks.filterIsInstance<Paragraph>(), blocks, "at $end")
        }
        assertEquals("Then \\[ - a \\\\ + b", said((markdownBlocks("Then\n\\[\n- a \\\\\n+ b").single() as Paragraph).text).replace('\n', ' '))
        assertEquals("Area is \$\\pi r", said("Area is \$\\pi r"))
    }

    @Test
    fun streamedAnAnswerEndsAsItReadsWhole() {
        for (text in listOf(
            "Intro with \\(x_1\\).\n\nThen\n\\[\n- a \\\\\n+ b\n\\]\nafter \\(y\\) end\n\n\$\$\n# c\n\$\$\n",
            "\$\$\n- a\n- b\n\nnever closed \$\$\n",
            "> Then\n> \$\$\n> - a\n> \$\$\n> so\n\nand \$\$\n",
            "\$\$\n- a \\[\n- b\n\\]\n\n- c",
        )) {
            for (step in listOf(1, 2, 3, 5, 8)) {
                val markdown = IncrementalMarkdown()
                for (end in 1..text.length step step) {
                    val shown = markdown.blocks(text.substring(0, end))
                    assertEquals(markdownBlocks(text.substring(0, end)), shown.toList(), "$text at $end")
                }
                assertEquals(markdownBlocks(text, finished = true), markdown.blocks(text, finished = true).toList(), text)
            }
        }
    }

    @Test
    fun whatIsAgreedToKeepsItsMathAsWritten() {
        val plan = "Delete \$HOME\$ and \\*all\\* of \\(x_1\\)"
        assertEquals(listOf(Paragraph(plan)), wholeMarkdown(plan))
        assertEquals(plan, inlineRuns(plan, stars = true).joinToString("") { it.text })
    }

    @Test
    fun twoBackslashesEndALineWithoutBreakingIt() {
        assertEquals(listOf(Paragraph("a \\\\ b\nc")), markdownBlocks("a \\\\\nb \\\nc", finished = true))
    }
}
