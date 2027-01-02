package dev.cagents.mobile.android.ui

// ---------------------------------------------------------------------------
// What someone wrote on GitHub about their work, read by its sections, as the
// desktop's pull request page reads it: how it opens is shown whole, and every
// section after that as its heading and first sentence, opening in place.
// ---------------------------------------------------------------------------

/** A description's parts; without headings, all of it is its [opening]. */
internal data class Description(val opening: List<MarkdownBlock>, val sections: List<Section>) {
    data class Section(
        val title: String,
        /** What it says first, shown while it is folded. */
        val line: String,
        /** Whether [line] is all of it, so there is nothing to open. */
        val whole: Boolean,
        val blocks: List<MarkdownBlock>,
    )

    val isBlank: Boolean get() = opening.isEmpty() && sections.isEmpty()

    companion object {
        fun of(markdown: String): Description = arrange(markdownBlocks(fromGitHub(markdown), finished = true))
    }
}

/** Headings that only announce what any description says. */
private val ANNOUNCEMENTS = setOf(
    "change", "changes", "description", "goal", "intent", "overview", "purpose",
    "summary", "tl;dr", "tldr", "what", "what changed", "what changes",
)

private fun arrange(blocks: List<MarkdownBlock>): Description {
    val opening = blocks.takeWhile { it !is MarkdownBlock.Heading }.toMutableList()
    val parts = mutableListOf<Pair<MarkdownBlock.Heading, MutableList<MarkdownBlock>>>()
    for (block in blocks.drop(opening.size)) {
        if (block is MarkdownBlock.Heading) parts += block to mutableListOf() else parts.last().second += block
    }
    // A rule that sets the next section off has nothing to do here.
    (parts.map { it.second } + listOf(opening)).forEach { part ->
        while (part.lastOrNull() == MarkdownBlock.Rule) part.removeAt(part.lastIndex)
    }
    // What stands above the first heading may only say which issue it is for.
    if (opening.none(::saysSomething)) {
        val index = parts.indexOfFirst { (_, under) -> under.any(::saysSomething) }
        val (heading, under) = parts.getOrNull(index) ?: return Description(opening, parts.map(::section))
        val first = under.indexOfFirst(::saysSomething)
        // A list opens it as a whole.
        val end = if (under[first] is MarkdownBlock.ListItem) {
            under.withIndex().indexOfFirst { it.index > first && it.value !is MarkdownBlock.ListItem }.let { if (it < 0) under.size else it }
        } else {
            first + 1
        }
        if (end == under.size) {
            parts.removeAt(index)
            if (plain(heading.text).trim().lowercase() !in ANNOUNCEMENTS) opening += heading
        }
        opening += under.subList(0, end)
        // Over what is left of its section, the heading stays.
        if (end < under.size) parts[index] = heading to under.subList(end, under.size)
    }
    return Description(opening, parts.map(::section))
}

private fun section(part: Pair<MarkdownBlock.Heading, List<MarkdownBlock>>): Description.Section {
    val (heading, under) = part
    val line = firstLine(under).orEmpty()
    return Description.Section(
        title = onOneLine(plain(heading.text)),
        line = line,
        whole = under.isEmpty() || (under.size == 1 && (under[0] as? MarkdownBlock.Paragraph)?.let { onOneLine(plain(it.text)) } == line),
        blocks = under,
    )
}

/** Whether [block] is words of its own, not only a pointer to something else, such as "Fixes #12" or a link to a preview. */
private fun saysSomething(block: MarkdownBlock): Boolean = when (block) {
    is MarkdownBlock.Paragraph -> saysSomething(block.text)
    is MarkdownBlock.ListItem -> saysSomething(block.text)
    is MarkdownBlock.Quote -> block.blocks.any(::saysSomething)
    else -> false
}

private fun saysSomething(text: String): Boolean {
    val runs = inlineRuns(text)
    val words = runs.filter { it.link == null }.sumOf { run -> words.findAll(run.text).count() }
    return words > 3 * runs.count { it.link != null } && !closing.matches(plain(text).trim())
}

private val words = Regex("""[\p{L}\p{N}]+""")

/** "Fixes #12, closes #13.": what GitHub reads, rather than the person. */
private val closing = Regex("""(?i)((part of|related to|refs?|for|close[sd]?|fix(e[sd])?|resolve[sd]?)?:?\s*([\w.-]+/[\w.-]+)?#\d+[\s,;.]*+(and\s++)?)+""")

/** The first line [blocks] say, for the section they are folded into. */
private fun firstLine(blocks: List<MarkdownBlock>): String? = blocks.withIndex().firstNotNullOfOrNull { (index, block) ->
    val line = when (block) {
        is MarkdownBlock.Heading -> plain(block.text)
        is MarkdownBlock.Paragraph -> firstSentence(block.text).let { sentence ->
            // "It does three things:" says nothing without the first.
            val next = blocks.getOrNull(index + 1) as? MarkdownBlock.ListItem
            if (sentence.endsWith(':') && next != null) "$sentence ${firstSentence(next.text)}" else sentence
        }
        is MarkdownBlock.ListItem -> firstSentence(block.text)
        is MarkdownBlock.Code -> block.text.lineSequence().firstOrNull { it.isNotBlank() }
        is MarkdownBlock.Quote -> firstLine(block.blocks)
        is MarkdownBlock.Table -> (block.header.takeIf { header -> header.any { it.isNotBlank() } } ?: block.rows.firstOrNull())
            ?.filter { it.isNotBlank() }
            ?.joinToString(" · ", transform = ::plain)
        is MarkdownBlock.Figures -> block.figures.firstOrNull { it.caption.isNotEmpty() }?.caption
        MarkdownBlock.Rule -> null
    }
    line?.let(::onOneLine)?.takeIf { it.isNotEmpty() }
}

/** What a folded thought's row says: its title, or else how it starts, as plain words on one line. */
internal fun thoughtLine(markdown: String): String =
    markdownBlocks(markdown.take(4 * LINE_CHARS), finished = true)
        .firstNotNullOfOrNull { block -> wordsOf(listOf(block)).ifEmpty { null } } ?: "Thinking"

/**
 * How [markdown] starts, as plain words on one line, as far as a line could
 * show. Where it opens with the summary it stands [after], as a failed
 * agent's report does, it starts with what follows that.
 */
internal fun openingWords(markdown: String, after: String = ""): String {
    val said = wordsOf(markdownBlocks(markdown.take(4 * LINE_CHARS), finished = true))
    val summary = onOneLine(plain(after))
    val rest = if (summary.isNotEmpty() && said.startsWith(summary)) said.substring(summary.length) else null
    // Not where the summary is only the start of a longer word.
    val news = rest?.takeUnless { it.firstOrNull()?.isLetterOrDigit() == true }?.trimStart { it.isWhitespace() || it in ":.,;–—-" }
    return (news ?: said).take(LINE_CHARS)
}

/** What [blocks] say, as plain words on one line, as far as a line could show. */
private fun wordsOf(blocks: List<MarkdownBlock>): String {
    val words = StringBuilder()
    fun read(blocks: List<MarkdownBlock>) {
        for (block in blocks) {
            if (words.length >= LINE_CHARS) return
            when (block) {
                is MarkdownBlock.Heading -> plain(block.text)
                is MarkdownBlock.Paragraph -> plain(block.text)
                is MarkdownBlock.ListItem -> plain(block.text)
                is MarkdownBlock.Code -> block.text
                is MarkdownBlock.Quote -> null.also { read(block.blocks) }
                is MarkdownBlock.Table -> (listOf(block.header) + block.rows).joinToString(" ") { row -> row.joinToString(" ", transform = ::plain) }
                is MarkdownBlock.Figures -> block.figures.joinToString(" ") { it.caption }
                MarkdownBlock.Rule -> null
            }?.let { words.append(it.take(LINE_CHARS)).append(' ') }
        }
    }
    read(blocks)
    return onOneLine(words.toString())
}

/** More than one line shows, on a wide screen in small text too. */
private const val LINE_CHARS = 300

/** [text] up to the end of its first sentence, as plain words. */
internal fun firstSentence(text: String): String {
    val runs = inlineRuns(text)
    // The same characters, with what doesn't end a sentence where it stands masked.
    val read = buildString {
        for (run in runs) append(if (run.code || run.link != null) run.text.replace(sentenceEnd, "_") else run.text)
    }
    val end = sentenceBreak.findAll(read).firstOrNull { match ->
        val word = read.substring(0, match.range.first + 1).takeLastWhile { !it.isWhitespace() && it != '(' }
        ABBREVIATIONS.none { word.equals(it, ignoreCase = true) }
    }?.range?.last ?: (read.length - 1)
    return plain(runs).substring(0, end + 1).trim()
}

private val sentenceEnd = Regex("""[.!?。！？]""")

/**
 * What ends a sentence: its mark, with any quote or bracket it closes, before
 * white space and anything but a small letter. Only scripts that set no space
 * between sentences leave it out.
 */
private val sentenceBreak = Regex("""[.!?…][)\]"'”’]*(?=\s+[^\p{Ll}\s])|[。！？]""")
private val ABBREVIATIONS = setOf("e.g.", "i.e.", "vs.", "cf.")

private fun plain(text: String): String = plain(inlineRuns(text))
private fun plain(runs: List<InlineRun>): String = runs.joinToString("") { it.text }

private val whitespace = Regex("""\s+""")
private fun onOneLine(text: String): String = text.trim().replace(whitespace, " ")

/**
 * GitHub's Markdown as the app's reads it: without comments and HTML's tags,
 * whose words stay, and with task boxes drawn and pictures as links to them,
 * which open where the person is signed in to see them.
 */
internal fun fromGitHub(markdown: String): String = gitHubOnly.replace(markdown.replace("\r\n", "\n")) { match ->
    val (kept, imageTag, alt, image, address, linked, summary, bullet, done, tag) = match.destructured
    when {
        kept.isNotEmpty() -> match.value
        imageTag.isNotEmpty() -> picture(attribute(imageTag, "alt").orEmpty(), attribute(imageTag, "src").orEmpty())
        image.isNotEmpty() -> picture(alt, image)
        address.isNotEmpty() -> "[${linked.replace(anyTag, "").trim()}]($address)"
        summary.isNotEmpty() -> "\n\n**${summary.replace(anyTag, "").trim()}**\n\n"
        bullet.isNotEmpty() -> bullet + if (done == " ") "☐ " else "☑ "
        tag.equals("br", ignoreCase = true) || tag.equals("p", ignoreCase = true) -> " "
        tag.equals("li", ignoreCase = true) && !match.value.startsWith("</") -> "\n- "
        else -> ""
    }
}

private fun picture(alt: String, address: String): String {
    val name = alt.replace('[', '(').replace(']', ')').trim().takeIf { it.isNotEmpty() && !it.equals("image", ignoreCase = true) }
    return if (address.isEmpty()) name.orEmpty() else "[${if (name == null) "Picture" else "Picture: $name"}]($address)"
}

private fun attribute(tag: String, name: String): String? =
    Regex("""(?i)\b$name\s*=\s*(?:"([^"]*)"|'([^']*)')""").find(tag)?.let { it.groupValues[1].ifEmpty { it.groupValues[2] } }

private val anyTag = Regex("""<[^>]*>""")
private val gitHubOnly = Regex(
    listOf(
        // Code is kept as written: fenced, then within a line.
        """((?:^|(?<=\n))[ \t]*(?:```|~~~)[\s\S]*?(?:\n[ \t]*(?:```|~~~)[^\n]*|\z)|`[^`\n]+`)""",
        """<!--[\s\S]*?(?:-->|\z)""",
        """(<img\b[^>]*>)""",
        // A picture that is itself a link, as a badge is, leads to the picture.
        """\[?!\[([^\]]*)\]\(([^\s)]+)[^)\n]*\)(?:\]\([^)\n]*\))?""",
        """<a\b[^>]*?\bhref\s*=\s*"([^"]*)"[^>]*>([\s\S]*?)</a>""",
        """<summary\b[^>]*>([\s\S]*?)</summary>""",
        """((?:^|(?<=\n))[ \t]*(?:[-*+]|\d+[.)])[ \t]+)\[([ xX])\][ \t]""",
        """</?(details|summary|p|br|div|span|img|a|table|thead|tbody|tr|td|th|ul|ol|li|h[1-6]|sub|sup|b|i|em|strong|u|s|del|ins|kbd|samp|picture|source|video|center|blockquote|hr)\b[^>]*>""",
    ).joinToString("|"),
    RegexOption.IGNORE_CASE,
)
