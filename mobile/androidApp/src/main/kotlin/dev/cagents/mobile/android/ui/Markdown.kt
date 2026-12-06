package dev.cagents.mobile.android.ui

// ---------------------------------------------------------------------------
// The Markdown an agent's answer uses, read as CommonMark reads it: fenced
// code, headings, paragraphs, and bulleted and numbered lists, nested by
// indentation. Inline `code`, **bold** and *emphasis* are styled when shown.
// ---------------------------------------------------------------------------

sealed interface MarkdownBlock {
    /**
     * Prose. A line break within it reads as a space, as on the desktop;
     * only a hard break, two spaces or a backslash ending the line, stays.
     */
    data class Paragraph(val text: String) : MarkdownBlock
    data class Heading(val level: Int, val text: String) : MarkdownBlock

    /** [depth] is how many list items it sits within, which indents it under their text. */
    data class Code(val text: String, val depth: Int = 0) : MarkdownBlock

    /**
     * A paragraph of a list item [depth] lists deep, 0 for a list of its own.
     * Its first paragraph carries the item's [marker]; a later one, after a
     * blank line, carries [ListMarker.None] and lines up with the first's text.
     */
    data class ListItem(val depth: Int, val marker: ListMarker, val text: String) : MarkdownBlock
}

sealed interface ListMarker {
    data object Bullet : ListMarker

    /** An ordered item's number, counted from the list's first, as CommonMark does. */
    data class Number(val number: Int, val delimiter: Char) : ListMarker

    data object None : ListMarker
}

fun markdownBlocks(text: String): List<MarkdownBlock> {
    val lines = text.lines()
    val reader = BlockReader()
    for (i in 0 until lines.lastIndex) reader.line(lines[i])
    return reader.ending(lines.last())
}

/** One list a line may sit within: where its latest item's marker and text start, and its next number. */
private data class ListLevel(val markerIndent: Int, val contentIndent: Int, val kind: Char, val next: Int)

/** The block a reader has open, which the lines that follow may extend. */
private sealed interface Leaf {
    data object None : Leaf
    data object Paragraph : Leaf
    data class Item(val depth: Int, val marker: ListMarker) : Leaf

    /** Fenced code, closed by [length] or more of [fence]; its lines lose up to [indent] leading spaces. */
    data class Code(val depth: Int, val fence: Char, val length: Int, val indent: Int) : Leaf
}

/** A line that starts a list item. */
private class ItemStart(val indent: Int, val contentIndent: Int, val kind: Char, val start: Int?, val content: String) {
    /** Whether it may end a paragraph outside a list, which CommonMark lets only a non-empty bullet or a 1 do. */
    val interrupts: Boolean get() = content.isNotBlank() && (start == null || start == 1)
}

/**
 * Markdown's blocks read a whole line at a time, so text that grows is read
 * once: the open block keeps growing until a line closes it. [ending] reads
 * a last, unfinished line on a copy of what is open, so the same reader goes
 * on with the text and gives what a reading of the whole would.
 */
private class BlockReader private constructor(
    /** The lists the open block sits within, outermost first. */
    private val levels: MutableList<ListLevel>,
    private var leaf: Leaf,
    /** The open block's lines as written. */
    private val lines: MutableList<String>,
    /** Whether the last line was blank, which ends a paragraph's lazy continuation. */
    private var afterBlank: Boolean,
) {
    constructor() : this(mutableListOf(), Leaf.None, mutableListOf(), false)

    /** The blocks closed so far. */
    private val closed = mutableListOf<MarkdownBlock>()

    fun line(line: String) = read(line, closed)

    /**
     * The blocks of the text read, ending with [last], a line with no line
     * break after it. Leaves this reader as it was, for the text to go on.
     */
    fun ending(last: String): List<MarkdownBlock> {
        // Only the open block is copied: its lines, not their text.
        val rest = BlockReader(levels.toMutableList(), leaf, lines.toMutableList(), afterBlank)
        val open = ArrayList<MarkdownBlock>(2)
        rest.read(last, open)
        rest.close(open)
        return if (open.isEmpty()) closed.toList() else closed + open
    }

    private fun read(line: String, out: MutableList<MarkdownBlock>) {
        (leaf as? Leaf.Code)?.let { code ->
            if (closesFence(line, code)) close(out) else lines += line.dropIndent(code.indent)
            return
        }
        if (line.isBlank()) {
            close(out)
            afterBlank = true
            return
        }
        val blankBefore = afterBlank
        afterBlank = false
        val indent = indentOf(line)
        val trimmed = line.trimStart()

        fenceOf(trimmed)?.let { (fence, length) ->
            close(out)
            leaf = Leaf.Code(keepLevelsFor(indent), fence, length, indent)
            return
        }
        if (isHeading(trimmed)) {
            close(out)
            levels.clear()
            out += heading(trimmed)
            return
        }
        val item = itemStart(trimmed, indent)
        if (item != null && (leaf != Leaf.Paragraph || item.interrupts)) {
            close(out)
            startItem(item)
            return
        }
        // A line straight after prose carries it on, however indented.
        if (!blankBefore && (leaf == Leaf.Paragraph || leaf is Leaf.Item)) {
            lines += line
            return
        }
        close(out)
        val depth = keepLevelsFor(indent)
        leaf = if (depth == 0) Leaf.Paragraph else Leaf.Item(depth - 1, ListMarker.None)
        lines += line
    }

    /** Ends the open block, adding it to [out]. */
    private fun close(out: MutableList<MarkdownBlock>) {
        when (val open = leaf) {
            Leaf.None -> Unit
            Leaf.Paragraph -> prose()?.let { out += MarkdownBlock.Paragraph(it) }
            is Leaf.Item -> out += MarkdownBlock.ListItem(open.depth, open.marker, prose().orEmpty())
            is Leaf.Code -> out += MarkdownBlock.Code(lines.joinToString("\n").trimEnd('\n'), open.depth)
        }
        leaf = Leaf.None
        lines.clear()
    }

    /**
     * Keeps the lists whose items' text a line indented by [indent] lines up
     * with, ending the rest; how many are kept.
     */
    private fun keepLevelsFor(indent: Int): Int {
        val kept = levels.indexOfFirst { indent < it.contentIndent }.let { if (it < 0) levels.size else it }
        while (levels.size > kept) levels.removeAt(levels.lastIndex)
        return kept
    }

    private fun startItem(item: ItemStart) {
        while (levels.isNotEmpty() && item.indent < levels.last().markerIndent) levels.removeAt(levels.lastIndex)
        val top = levels.lastOrNull()
        val sibling = top != null && item.indent < top.contentIndent
        // The next item of the same list goes on counting; another kind of marker starts a list of its own.
        val number = if (item.start != null && sibling && top.kind == item.kind) top.next else item.start
        val level = ListLevel(item.indent, item.contentIndent, item.kind, (number ?: 0) + 1)
        if (sibling) levels[levels.lastIndex] = level else levels += level
        leaf = Leaf.Item(
            levels.lastIndex,
            if (number == null) ListMarker.Bullet else ListMarker.Number(number, item.kind),
        )
        lines += item.content
    }

    /**
     * The open lines as prose: each line's text, joined by a space where the
     * line merely wrapped and by a line break where it ended in a hard break.
     */
    private fun prose(): String? {
        val text = StringBuilder()
        lines.forEachIndexed { i, line ->
            val content = line.trim()
            if (content.isEmpty()) return@forEachIndexed
            if (text.isNotEmpty()) text.append(if (hardBreak(lines[i - 1])) '\n' else ' ')
            text.append(if (i < lines.lastIndex && content.endsWith('\\')) content.dropLast(1).trimEnd() else content)
        }
        return text.takeIf { it.isNotEmpty() }?.toString()
    }

    private fun hardBreak(line: String) = line.endsWith("  ") || line.trimEnd().endsWith('\\')

    private fun closesFence(line: String, code: Leaf.Code): Boolean {
        val trimmed = line.trimStart()
        val run = trimmed.takeWhile { it == code.fence }.length
        return run >= code.length && trimmed.substring(run).isBlank()
    }
}

/** The fence character and its count, when [trimmed] opens fenced code. */
private fun fenceOf(trimmed: String): Pair<Char, Int>? {
    val fence = trimmed.firstOrNull()?.takeIf { it == '`' || it == '~' } ?: return null
    val length = trimmed.takeWhile { it == fence }.length
    if (length < 3) return null
    // A backtick fence's info string can't hold a backtick, or it is inline code.
    if (fence == '`' && '`' in trimmed.substring(length)) return null
    return fence to length
}

private fun isHeading(trimmed: String) = trimmed.startsWith("#") && trimmed.trimStart('#').startsWith(" ") &&
    trimmed.takeWhile { it == '#' }.length <= 6

private fun heading(trimmed: String): MarkdownBlock {
    val level = trimmed.takeWhile { it == '#' }.length
    // A closing run of #s goes, but not one that is part of the text, as in C#.
    return MarkdownBlock.Heading(level, " ${trimmed.drop(level).trim()}".replace(closingHashes, "").trim())
}

private val closingHashes = Regex("""\s#+$""")

private val bulletStart = Regex("""^([-*+])([ \t]+|$)""")
private val numberStart = Regex("""^(\d{1,9})([.)])([ \t]+|$)""")

private fun itemStart(trimmed: String, indent: Int): ItemStart? {
    val bullet = bulletStart.find(trimmed)
    val number = if (bullet == null) numberStart.find(trimmed) else null
    val match = bullet ?: number ?: return null
    val marker = match.groupValues[0].trimEnd().length
    val spaces = match.value.length - marker
    val content = trimmed.substring(match.value.length)
    // Text that starts five or more spaces after the marker is indented
    // within the item; the item's own text starts one space after it.
    val gap = if (content.isEmpty() || spaces > 4) 1 else spaces
    val text = if (spaces > 4) trimmed.substring(marker + 1) else content
    return if (bullet != null) {
        ItemStart(indent, indent + marker + gap, match.groupValues[1][0], null, text)
    } else {
        ItemStart(indent, indent + marker + gap, match.groupValues[2][0], match.groupValues[1].toInt(), text)
    }
}

/** The column [line]'s text starts at, a tab reaching the next multiple of four. */
private fun indentOf(line: String): Int {
    var column = 0
    for (c in line) {
        column = when (c) {
            ' ' -> column + 1
            '\t' -> column + 4 - column % 4
            else -> return column
        }
    }
    return column
}

/** [this] without up to [indent] leading spaces, as fenced code inside an indented fence reads. */
private fun String.dropIndent(indent: Int): String {
    var i = 0
    while (i < indent && i < length && this[i] == ' ') i++
    return substring(i)
}

/**
 * [markdownBlocks] for text that grows, as an answer streams. Each whole
 * line is read once, so an append costs its own length and the block still
 * open, not the whole answer. Text that doesn't extend the last is read
 * again from the start.
 */
class IncrementalMarkdown {
    private var reader = BlockReader()
    private var text = ""

    /** How much of [text] [reader] has read: whole lines, as [String.lines] has them. */
    private var read = 0

    /** Whether the last line read ended in a \r at the end of [text], which a \n may yet join. */
    private var lastEndedInReturn = false

    fun blocks(new: String): List<MarkdownBlock> {
        if (new.length < read || !new.regionMatches(0, text, 0, read)) {
            reader = BlockReader()
            read = 0
            lastEndedInReturn = false
        }
        text = new
        if (lastEndedInReturn && read < new.length) {
            if (new[read] == '\n') read++
            lastEndedInReturn = false
        }
        var start = read
        var i = read
        while (i < new.length) {
            val c = new[i]
            if (c == '\n' || c == '\r') {
                reader.line(new.substring(start, i))
                lastEndedInReturn = c == '\r' && i + 1 == new.length
                i += if (c == '\r' && i + 1 < new.length && new[i + 1] == '\n') 2 else 1
                start = i
            } else {
                i++
            }
        }
        read = start
        return reader.ending(new.substring(read))
    }
}
