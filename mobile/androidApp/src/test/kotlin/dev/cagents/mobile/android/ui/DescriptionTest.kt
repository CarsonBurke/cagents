package dev.cagents.mobile.android.ui

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class DescriptionTest {
    private fun opening(text: String) = Description.of(text).opening.map {
        when (it) {
            is MarkdownBlock.Paragraph -> it.text
            is MarkdownBlock.ListItem -> "- ${it.text}"
            is MarkdownBlock.Heading -> "# ${it.text}"
            else -> it.toString()
        }
    }

    @Test
    fun aSectionIsItsHeadingAndFirstSentence() {
        val read = Description.of("Reads it once.\n\n## Testing\n\nRan it with v1.2 of `a.b`. Twice.\n\n---\n\n## Notes\n\nNothing else.")
        assertEquals(listOf("Testing", "Notes"), read.sections.map { it.title })
        assertEquals(listOf("Ran it with v1.2 of a.b.", "Nothing else."), read.sections.map { it.line })
        assertEquals(listOf(false, true), read.sections.map { it.whole })
    }

    @Test
    fun theOpeningIsTheFirstWordsWhereverTheyStand() {
        assertEquals(listOf("Totals add up."), opening("## Summary\n\nTotals add up.\n\n## Testing\n\nRan it."))
        // Only which issue it is for stands above the heading.
        assertEquals(listOf("Fixes #12, closes #13.", "Totals add up."), opening("Fixes #12, closes #13.\n\n## What changed\n\nTotals add up."))
        assertEquals(listOf("# Why", "It was wrong."), opening("## Why\n\nIt was wrong."))
        assertEquals(listOf("- One thing", "- Another thing"), opening("## Changes\n\n- One thing\n- Another thing\n\nMore below."))
        assertEquals(listOf("Changes"), Description.of("## Changes\n\n- One thing\n- Another thing\n\nMore below.").sections.map { it.title })
    }

    @Test
    fun withoutHeadingsAllOfItIsShown() {
        val read = Description.of("One.\n\nTwo.")
        assertEquals(2, read.opening.size)
        assertTrue(read.sections.isEmpty())
        assertTrue(Description.of(" \n<!-- write here -->\n").isBlank)
        assertFalse(read.isBlank)
    }

    @Test
    fun aSentenceEndsWhereOneDoes() {
        assertEquals("It reads files, e.g. Markdown, twice.", firstSentence("It reads files, e.g. Markdown, twice. Then stops."))
        assertEquals("See docs.rs/a.b for it.", firstSentence("See [docs.rs/a.b](https://docs.rs/a.b) for it. Later."))
        assertEquals("No mark at the end", firstSentence("No mark at the end"))
        assertEquals("Takes a != b?", firstSentence("Takes `a != b`? Yes."))
    }

    @Test
    fun gitHubsHtmlLeavesItsWords() {
        assertEquals("before  after", fromGitHub("before <!-- a\nnote --> after"))
        assertEquals("[Picture: The list](https://x/y.png)", fromGitHub("""<img width="40" alt="The list" src="https://x/y.png">"""))
        assertEquals("[Picture](https://x/y.png)", fromGitHub("![image](https://x/y.png)"))
        assertEquals("[Picture: build](https://x/b.svg)", fromGitHub("[![build](https://x/b.svg)](https://x/runs)"))
        assertEquals("- ☐ one\n- ☑ two", fromGitHub("- [ ] one\n- [x] two"))
        assertEquals("[the docs](https://x)", fromGitHub("""<a href="https://x">the <b>docs</b></a>"""))
        assertEquals(listOf("**More**", "Inside."), opening("<details>\n<summary>More</summary>\n\nInside.\n</details>"))
        // Code is what someone means to be read as written.
        val code = "`<img src=x>`\n\n```html\n<br><!-- kept -->\n```\n"
        assertEquals(code, fromGitHub(code))
    }

    @Test
    fun manyReferencesAreToldFromWordsWithoutDelay() {
        val references = (1..60).joinToString(" ") { "#$it" }
        assertTrue(Description.of("$references and what they were about, at some length here.").opening.isNotEmpty())
    }
}

class InlineRunsTest {
    private fun links(text: String) = inlineRuns(text).filter { it.link != null }.map { it.text to it.link }

    @Test
    fun readsLinksAndWebAddresses() {
        assertEquals(listOf<Pair<String, String?>>("the docs" to "https://x.dev/a_(b)"), links("See [the docs](https://x.dev/a_(b))."))
        assertEquals(listOf<Pair<String, String?>>("https://x.dev/a" to "https://x.dev/a"), links("See https://x.dev/a."))
        assertEquals(listOf<Pair<String, String?>>("src/a.rs" to "/home/me/src/a.rs"), links("In [`src/a.rs`](/home/me/src/a.rs)"))
        assertEquals(emptyList(), links("`https://x.dev` and a[0] (b)"))
        assertEquals("See the docs.", inlineRuns("See [the docs](https://x).").joinToString("") { it.text })
        // A picture that isn't drawn is its name, without its mark.
        assertEquals("See Before, wow!the docs.", inlineRuns("See ![Before](/shots/a.png), wow![the docs](https://x).").joinToString("") { it.text })
    }

    @Test
    fun keepsWhatIsWithinBold() {
        assertEquals(
            listOf(InlineRun("a "), InlineRun("b", code = true, bold = true), InlineRun(" c", bold = true)),
            inlineRuns("a **`b` c**"),
        )
        assertEquals(listOf(InlineRun("2 ** 3 ** 4")), inlineRuns("2 ** 3 ** 4"))
    }

    @Test
    fun onlyTheWebOpens() {
        assertTrue(isWebAddress("https://x"))
        assertFalse(isWebAddress("intent://x"))
        assertFalse(isWebAddress("/etc/passwd"))
        assertFalse(isWebAddress("javascript:alert(1)"))
    }

    @Test
    fun aMessageStartsOnOneLineWithoutItsMarks() {
        assertEquals("Suite passes All 12 tests pass, in ci.yml", openingWords("## Suite passes\n\n**All 12**\ntests pass, in `ci.yml`"))
        assertEquals("first second", openingWords("- first\n- second"))
        assertEquals("", openingWords("---"))
        assertTrue(openingWords("word ".repeat(1000)).length <= 300)
    }

    @Test
    fun aThoughtIsNamedByItsTitleOrHowItStarts() {
        assertEquals("Checking the cache", thoughtLine("**Checking the cache**\n\nThe key changed with the `toolchain`."))
        assertEquals("Good. The key needs the toolchain.", thoughtLine("\nGood. The key needs the `toolchain`.\n\nSo does the cache.\n"))
        assertEquals("Thinking", thoughtLine("---"))
    }

    @Test
    fun aMessageDoesNotRepeatItsSummary() {
        val summary = "Agent \"Check `links`\" failed"
        assertEquals("the glossary is missing", openingWords("Agent \"Check `links`\" failed: the glossary is missing", after = summary))
        assertEquals("", openingWords(summary, after = summary))
        assertEquals("All 12.", openingWords("Suite passes. All 12.", after = "Suite passes"))
        assertEquals("Agents failed", openingWords("Agents failed", after = "Agent"))
        assertEquals("The glossary is missing", openingWords("The glossary is missing", after = summary))
    }
}
