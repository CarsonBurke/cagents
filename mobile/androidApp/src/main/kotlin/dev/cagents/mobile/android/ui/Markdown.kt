package dev.cagents.mobile.android.ui

// ---------------------------------------------------------------------------
// The Markdown an agent's answer uses, read as CommonMark reads it: fenced
// code, headings, paragraphs, bulleted and numbered lists nested by
// indentation, block quotes, rules, and GitHub's pipe tables. Within a block's
// text, [inlineRuns] tells `code`, **bold**, *emphasis*, links and math apart.
// ---------------------------------------------------------------------------

internal sealed interface MarkdownBlock {
    /**
     * Prose. A line break within it reads as a space, as on the desktop;
     * only a hard break, two spaces or a backslash ending the line, stays,
     * and those within display math written over several lines.
     */
    data class Paragraph(private val content: BlockText) : MarkdownBlock {
        constructor(text: String) : this(BlockText(text))
        val text by lazy(LazyThreadSafetyMode.NONE) { content.toString() }
    }

    data class Heading(val level: Int, private val content: BlockText) : MarkdownBlock {
        constructor(level: Int, text: String) : this(level, BlockText(text))
        val text by lazy(LazyThreadSafetyMode.NONE) { content.toString() }
    }

    /**
     * [depth] is how many list items it sits within, which indents it under
     * their text; [language] is the first word of its fence's info string,
     * and [cut] whether that string goes on, which is left out.
     */
    data class Code(private val content: BlockText, val depth: Int = 0, val language: String = "", val cut: Boolean = false) : MarkdownBlock {
        constructor(text: String, depth: Int = 0, language: String = "", cut: Boolean = false) : this(BlockText(text), depth, language, cut)
        val text by lazy(LazyThreadSafetyMode.NONE) { content.toString() }
    }

    /**
     * A paragraph of a list item [depth] lists deep, 0 for a list of its own.
     * Its first paragraph carries the item's [marker]; a later one, after a
     * blank line, carries [ListMarker.None] and lines up with the first's text.
     */
    data class ListItem(val depth: Int, val marker: ListMarker, private val content: BlockText) : MarkdownBlock {
        constructor(depth: Int, marker: ListMarker, text: String) : this(depth, marker, BlockText(text))
        val text by lazy(LazyThreadSafetyMode.NONE) { content.toString() }
    }

    /** A block quote: the [blocks] its lines make without their `>`s; [depth] as for [Code]. */
    data class Quote(val blocks: List<MarkdownBlock>, val depth: Int = 0) : MarkdownBlock

    /** A thematic break, drawn as a line across. */
    data object Rule : MarkdownBlock

    /** A pipe table: every row has as many cells as [header]; [depth] as for [Code]. */
    data class Table(
        val header: List<String>,
        val alignments: List<CellAlignment>,
        val rows: List<List<String>>,
        val depth: Int = 0,
        /** Whether a row had more cells than [header], which are left out. */
        val cut: Boolean = false,
    ) : MarkdownBlock

    /**
     * Pictures that belong together, or one alone; [depth] as for [Code], and
     * [row] whether they are a table row's. Only [withFigures] makes them.
     */
    data class Figures(val figures: List<Figure>, val depth: Int = 0, val row: Boolean = false) : MarkdownBlock
}

enum class CellAlignment { Start, Center, End }

sealed interface ListMarker {
    data object Bullet : ListMarker

    /** An ordered item's number, counted from the list's first, as CommonMark does. */
    data class Number(val number: Int, val delimiter: Char) : ListMarker

    data object None : ListMarker
}

/**
 * The blocks of [text]; one [finished] has no more to come after its last
 * line. Unfinished, a last line that may yet turn out otherwise is held back.
 * Without [math], a line within display math is read as any other.
 */
internal fun markdownBlocks(text: String, finished: Boolean = false, math: Boolean = true): List<MarkdownBlock> {
    val lines = text.lines()
    val reader = BlockReader(math = math)
    for (i in 0 until lines.lastIndex) reader.line(lines[i])
    return reader.ending(lines.last(), unfinished = !finished)
}

/**
 * [text] as blocks that show everything it says, or null when only the text
 * itself does. Markdown passes over some of it: where a link leads, the words
 * after a fence's language, and a table row's cells past its last column. A
 * person must see those before they agree to them. The stars of `**cache**`
 * may be emphasis or a glob, and nothing tells which, so whoever draws these
 * blocks keeps them: `inlineRuns(text, stars = true)`.
 */
internal fun wholeMarkdown(text: String): List<MarkdownBlock>? {
    // Stars alone on a line, or in a quote or list, are a bullet or a rule to Markdown, and may be a glob.
    if (text.lineSequence().any { '*' in it && it.onlyMarks() }) return null
    val blocks = markdownBlocks(text, finished = true, math = false)
    if (!blocks.all { it.drawsAll() }) return null
    // A mark alone on its line shows as itself only in code.
    if (text.loneMarks() != blocks.sumOf { it.loneMarks() }) return null
    val drawn = buildString { blocks.forEach { said(it) } }
    return blocks.takeIf { said(drawn) == said(text) }
}

/** A line of nothing but marks that open a quote, a list item or a rule. */
private fun String.onlyMarks(): Boolean = replace(itemNumber, "").all { it.isWhitespace() || it in ">*+-" }

/**
 * How many lines hold one mark and nothing else, quoted or not. Markdown
 * takes it for an empty bullet, the line under a heading, a line break or a
 * quote of nothing, any of which leaves it out.
 */
private fun String.loneMarks(): Int {
    fun marksQuote(c: Char) = c == '>' || c.isWhitespace()
    // How deep the last line that says something is quoted: a line quoted no deeper only parts it from the next.
    var quoted = 0
    return lineSequence().count { line ->
        val depth = line.takeWhile(::marksQuote).count { it == '>' }
        val said = line.trimStart(::marksQuote).trimEnd()
        if (said.isEmpty()) {
            if (depth == 0) quoted = 0
            depth > quoted
        } else {
            quoted = depth
            said in LONE_MARKS || (said.endsWith('\\') && said.dropLast(1).onlyMarks())
        }
    }
}

private val LONE_MARKS = setOf("+", "-", "--", "=", "==")

private fun MarkdownBlock.loneMarks(): Int = when (this) {
    is MarkdownBlock.Code -> text.loneMarks()
    is MarkdownBlock.Quote -> blocks.sumOf { it.loneMarks() }
    else -> 0
}

private val itemNumber = Regex("""\d{1,9}[.)](?=\s)""")

/** What [text] says, without the marks that only set it. */
private fun said(text: String): String = text.filterNot { it.isWhitespace() || it in MARKS }

private const val MARKS = "*_`#>-+|:~=\\"

/** The most columns a phone's width has room for with none out of sight. */
private const val WHOLE_TABLE_COLUMNS = 4

private fun MarkdownBlock.drawsAll(): Boolean = when (this) {
    is MarkdownBlock.Paragraph -> inlineDrawsAll(text)
    is MarkdownBlock.Heading -> inlineDrawsAll(text)
    is MarkdownBlock.ListItem -> inlineDrawsAll(text)
    is MarkdownBlock.Quote -> blocks.all { it.drawsAll() }
    is MarkdownBlock.Table -> !cut && header.size <= WHOLE_TABLE_COLUMNS && (header + rows.flatten()).all { inlineDrawsAll(it) }
    is MarkdownBlock.Code -> !cut
    MarkdownBlock.Rule -> true
    is MarkdownBlock.Figures -> false
}

/** Whether [inlineRuns] says all of [text] with its stars kept: where a link leads can't be seen on a phone. */
private fun inlineDrawsAll(text: String): Boolean = inlinePattern.findAll(text).all { match ->
    val (_, bold, emphasis, link) = match.destructured
    link.isEmpty() && inlineDrawsAll(bold) && inlineDrawsAll(emphasis)
}

private fun StringBuilder.said(block: MarkdownBlock) {
    fun inline(text: String) = inlineRuns(text, stars = true).forEach { append(it.text) }
    when (block) {
        is MarkdownBlock.Paragraph -> inline(block.text)
        is MarkdownBlock.Heading -> inline(block.text)
        is MarkdownBlock.Code -> append(block.language).append(block.text)
        is MarkdownBlock.ListItem -> {
            (block.marker as? ListMarker.Number)?.let { append(it.number).append(it.delimiter) }
            inline(block.text)
        }
        is MarkdownBlock.Quote -> block.blocks.forEach { said(it) }
        MarkdownBlock.Rule, is MarkdownBlock.Figures -> Unit
        is MarkdownBlock.Table -> (block.header + block.rows.flatten()).forEach { inline(it) }
    }
}

/** One list a line may sit within: where its latest item's marker and text start, and its next number. */
private data class ListLevel(val markerIndent: Int, val contentIndent: Int, val kind: Char, val next: Int)

/** The block a reader has open, which the lines that follow may extend. */
private sealed interface Leaf {
    data object None : Leaf
    data object Paragraph : Leaf
    data class Item(val depth: Int, val marker: ListMarker) : Leaf

    /** Fenced code, closed by [length] or more of [fence]; its lines lose up to [indent] leading spaces. */
    data class Code(
        val depth: Int,
        val fence: Char,
        val length: Int,
        val indent: Int,
        val text: BlockText = BlockText.Empty,
        val breaks: Int = 0,
        val language: String = "",
        val cut: Boolean = false,
    ) : Leaf
    data class Quote(val depth: Int, val reader: BlockReader) : Leaf

    /** Lines starting with a pipe, a table once its second line is a delimiter row. */
    data class Table(val depth: Int) : Leaf
}

/** A line that starts a list item. */
private class ItemStart(val indent: Int, val contentIndent: Int, val kind: Char, val start: Int?, val content: String) {
    /** Whether it may end a paragraph outside a list, which CommonMark lets only a non-empty bullet or a 1 do. */
    val interrupts: Boolean get() = content.isNotBlank() && (start == null || start == 1)
}

/** The text of a quote line and whether it continued without a `>`. */
private data class QuoteLine(val text: String, val lazy: Boolean)

/**
 * Display math still open, which [first], a line of prose, began after
 * [before], and the [lines] since: all are read again if it proves to be none.
 */
private class MathLines(val math: OpenMath, val before: Prose, val first: String, private val last: MathLine? = null) {
    val lines: List<String> get() = generateSequence(last) { it.before }.map { it.text }.toList().asReversed()

    fun and(line: String, math: OpenMath) = MathLines(math, before, first, MathLine(line, last))
}

/** A line and those before it: linked, so that a preview shares them and a further one copies none. */
private class MathLine(val text: String, val before: MathLine?)

/** After so many, lines without a blank one between them open no more math: each time, they are all read again. */
private const val MOST_MISREAD = 8

internal class ParseWork(var lines: Int = 0, var characters: Long = 0)

/**
 * Each open quote has its own reader, with its completed blocks and current
 * leaf. [ending] previews the physical last line without committing it at
 * any level, then presents the open leaves alongside the completed blocks.
 */
private class BlockReader private constructor(
    /** The lists the open block sits within, outermost first. */
    private val levels: MutableList<ListLevel>,
    private var leaf: Leaf,
    /** Table lines, with indentation removed. */
    private var lines: MutableList<String>,
    private var prose: Prose,
    /** Whether the last line was blank, which ends a paragraph's lazy continuation. */
    private var afterBlank: Boolean,
    private val work: ParseWork?,
    private val preview: Boolean,
    private val unfinished: Boolean,
    private val math: Boolean,
    /** Display math the open block's prose leaves open. */
    private var openMath: MathLines?,
    /** How often such math proved to be none since the last blank line, which none of it goes past. */
    private var misread: Int,
) {
    constructor(work: ParseWork? = null, math: Boolean = true) :
        this(mutableListOf(), Leaf.None, mutableListOf(), Prose(), false, work, false, false, math, null, 0)

    /** The blocks closed so far. */
    private val closed = mutableListOf<MarkdownBlock>()

    private var quoteTail: QuoteLine? = null

    fun line(line: String, lazy: Boolean = false) = read(line, closed, lazy)

    /**
     * The blocks of the text read, ending with [last], a line with no line
     * break after it. Leaves this reader as it was, for the text to go on.
     */
    fun ending(last: String? = null, unfinished: Boolean = false, lazy: Boolean = false): List<MarkdownBlock> {
        val open = ArrayList<MarkdownBlock>(2)
        if (last == null && openMath == null) {
            emit(open)
        } else {
            // Only table lines share a mutable buffer. Closing a table replaces it.
            val lineCount = lines.size
            val rest = BlockReader(levels.toMutableList(), leaf, lines, prose, afterBlank, work, true, unfinished, math, openMath, misread)
            try {
                if (last != null) rest.read(last, open, lazy)
                rest.emit(open)
            } finally {
                if (lines.size > lineCount) lines.subList(lineCount, lines.size).clear()
            }
        }
        return if (closed.isEmpty()) open else BlockSnapshot(closed, open)
    }

    private fun read(line: String, out: MutableList<MarkdownBlock>, lazy: Boolean) {
        work?.let {
            it.lines++
            it.characters += line.length
        }
        openMath?.let { open ->
            when (val step = if (lazy) OpenMath.Step.Not else open.math.line(line, arriving = preview && unfinished)) {
                is OpenMath.Step.Open -> {
                    openMath = open.and(line, step.math)
                    prose = prose.mathLine(line, work)
                    return
                }
                OpenMath.Step.Closed -> {
                    openMath = null
                    prose = prose.line(line, work)
                    return
                }
                OpenMath.Step.Not -> {
                    // Those lines may have opened other math, which this one goes on with.
                    readAgain(open, out)
                    return read(line, out, lazy)
                }
            }
        }
        if (lazy && inProse()) {
            val quote = leaf as? Leaf.Quote
            if (quote == null) prose = prose.line(line, work) else quoteLine(quote, line, lazy = true)
            return
        }
        (leaf as? Leaf.Code)?.let { code ->
            // Code within a list item ends, with the item, at a line less indented than the item's text.
            val leavesItem = code.depth > 0 && line.isNotBlank() && indentOf(line) < levels[code.depth - 1].contentIndent
            if (!leavesItem) {
                if (closesFence(line, code)) {
                    close(out)
                } else {
                    val text = line.dropIndent(code.indent)
                    // Keep blank lines pending so the fence's last newlines stay invisible.
                    leaf = if (text.isEmpty()) code.copy(breaks = code.breaks + 1)
                    else code.copy(text = code.text.append(text, '\n', code.breaks, work), breaks = 1)
                }
                return
            }
            close(out)
        }
        if (line.isBlank()) {
            close(out)
            afterBlank = true
            misread = 0
            return
        }
        val blankBefore = afterBlank
        afterBlank = false
        val indent = indentOf(line)
        val trimmed = line.trimStart()

        if (leaf is Leaf.Table && trimmed.startsWith('|')) {
            lines += trimmed
            return
        }
        val quote = leaf as? Leaf.Quote
        if (quote != null && trimmed.startsWith('>')) {
            quoteLine(quote, unquoted(trimmed))
            return
        }
        fenceOf(trimmed)?.let { (fence, length) ->
            close(out)
            val info = trimmed.substring(length).trim()
            val language = info.substringBefore(' ').substringBefore('{').substringBefore(',').trim()
            leaf = Leaf.Code(keepLevelsFor(indent), fence, length, indent, language = language, cut = language != info)
            return
        }
        if (isHeading(trimmed)) {
            close(out)
            keepLevelsFor(indent)
            out += heading(trimmed)
            return
        }
        // A line of = or - under prose makes the prose a heading.
        if (leaf == Leaf.Paragraph && indent < 4 && setextUnderline.matches(trimmed)) {
            // Unless it is the start of a list item still arriving: until
            // the line says which, the prose shows as it was.
            if (unfinished && trimmed[0] == '-' && trimmed.count { it == '-' } < 3) return
            out += MarkdownBlock.Heading(if (trimmed[0] == '=') 1 else 2, prose.visible)
            leaf = Leaf.None
            prose = Prose()
            return
        }
        if (thematicBreak.matches(trimmed)) {
            close(out)
            keepLevelsFor(indent)
            out += MarkdownBlock.Rule
            return
        }
        val item = itemStart(trimmed, indent)
        if (item != null && (blankBefore || !inProse() || item.interrupts || continuesList(item))) {
            close(out)
            startItem(item)
            return
        }
        if (trimmed.startsWith('|') || trimmed.startsWith('>')) {
            close(out)
            val depth = keepLevelsFor(indent)
            if (trimmed[0] == '|') {
                leaf = Leaf.Table(depth)
                lines += trimmed
            } else {
                val opened = Leaf.Quote(depth, BlockReader(work, math))
                leaf = opened
                quoteLine(opened, unquoted(trimmed))
            }
            return
        }
        // A line straight after prose carries it on, however indented; after
        // a quote, only if what the quote ends with is prose.
        if (!blankBefore && endsInProse()) {
            if (quote == null) proseLine(line) else quoteLine(quote, line, lazy = true)
            return
        }
        close(out)
        val depth = keepLevelsFor(indent)
        leaf = if (depth == 0) Leaf.Paragraph else Leaf.Item(depth - 1, ListMarker.None)
        proseLine(line)
    }

    /** Adds [line] to the prose, which may open display math. */
    private fun proseLine(line: String) {
        val opened = if (math && misread < MOST_MISREAD) OpenMath.of(line) else null
        when {
            opened != null -> {
                openMath = MathLines(opened, prose, line)
                prose = prose.mathLine(line, work)
            }
            math && OpenMath.isWhole(line) -> prose = prose.broken().mathLine(line, work)
            else -> prose = prose.line(line, work)
        }
    }

    /** Reads the lines of [open], which was no math, as any others. */
    private fun readAgain(open: MathLines, out: MutableList<MarkdownBlock>) {
        openMath = null
        misread++
        prose = open.before.line(open.first, work)
        for (line in open.lines) read(line, out, lazy = false)
    }

    private fun quoteLine(quote: Leaf.Quote, text: String, lazy: Boolean = false) {
        if (preview) quoteTail = QuoteLine(text, lazy) else quote.reader.line(text, lazy)
    }

    /** Whether what this reader has open is prose, within any quotes it has open. */
    private fun endsInProse(): Boolean = when (val open = leaf) {
        Leaf.Paragraph, is Leaf.Item -> true
        is Leaf.Quote -> open.reader.endsInProse()
        else -> false
    }

    /** Whether the open block is prose that a following line may carry on. */
    private fun inProse() = leaf == Leaf.Paragraph || leaf is Leaf.Item || leaf is Leaf.Quote

    /**
     * Whether [item] is the next item of a list already open, which may
     * follow prose directly; a list's first item must [ItemStart.interrupts].
     */
    private fun continuesList(item: ItemStart): Boolean {
        val list = levels.lastOrNull { item.indent >= it.markerIndent } ?: return false
        return item.indent < list.contentIndent && list.kind == item.kind
    }

    private fun emit(out: MutableList<MarkdownBlock>) {
        // Nothing more is coming to close it.
        while (!unfinished) readAgain(openMath ?: break, out)
        val visible = openMath?.let { prose.asWritten(it.before.visible.length) } ?: prose.visible
        when (val open = leaf) {
            Leaf.None -> Unit
            Leaf.Paragraph -> if (visible.length > 0) out += MarkdownBlock.Paragraph(visible)
            is Leaf.Item -> out += MarkdownBlock.ListItem(open.depth, open.marker, visible)
            is Leaf.Code -> out += MarkdownBlock.Code(open.text, open.depth, open.language, open.cut)
            is Leaf.Quote -> {
                val tail = quoteTail
                val blocks = open.reader.ending(tail?.text, unfinished, tail?.lazy == true)
                if (blocks.isNotEmpty()) out += MarkdownBlock.Quote(blocks, open.depth)
            }
            is Leaf.Table -> out += table(lines, open.depth)
                // Not a table after all: the lines as written.
                ?: lines.joinToString("\n").let {
                    if (open.depth == 0) MarkdownBlock.Paragraph(it) else MarkdownBlock.ListItem(open.depth - 1, ListMarker.None, it)
                }
        }
    }

    private fun close(out: MutableList<MarkdownBlock>) {
        emit(out)
        leaf = Leaf.None
        if (lines.isNotEmpty()) lines = mutableListOf()
        prose = Prose()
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
        proseLine(item.content)
    }

    private fun closesFence(line: String, code: Leaf.Code): Boolean {
        val trimmed = line.trimStart()
        val run = trimmed.takeWhile { it == code.fence }.length
        return run >= code.length && trimmed.substring(run).isBlank()
    }
}

/** A fixed-size view of append-only completed blocks followed by one preview's blocks. */
private class BlockSnapshot(
    private val closed: List<MarkdownBlock>,
    private val open: List<MarkdownBlock>,
) : AbstractList<MarkdownBlock>(), RandomAccess {
    private val stableSize = closed.size
    override val size = stableSize + open.size

    override fun get(index: Int): MarkdownBlock =
        if (index < stableSize) closed[index] else open[index - stableSize]
}

/**
 * An immutable prefix and one appended piece. Open blocks can publish a preview
 * without copying their text or changing any preview already handed to a reader.
 * Materialize the string when the UI needs it for text layout.
 */
internal class BlockText private constructor(
    private val prefix: BlockText?,
    private val text: String,
    private val separator: Char,
    private val separators: Int,
    private val work: ParseWork?,
) {
    constructor(text: String) : this(null, text, ' ', 0, null)

    val length: Int = (prefix?.length ?: 0) + separators + text.length

    fun append(text: String, separator: Char, separators: Int, work: ParseWork?): BlockText {
        if (text.isEmpty() && separators == 0) return this
        work?.let { it.characters += text.length + 1 }
        return BlockText(this, text, separator, separators, work)
    }

    override fun toString(): String {
        if ((prefix?.length ?: 0) == 0 && separators == 0) return text
        work?.let { it.characters += length }
        val chars = CharArray(length)
        var part: BlockText? = this
        while (part != null) {
            val textStart = part.length - part.text.length
            part.text.toCharArray(chars, destinationOffset = textStart)
            chars.fill(part.separator, textStart - part.separators, textStart)
            part = part.prefix
        }
        return chars.concatToString()
    }

    override fun equals(other: Any?): Boolean {
        if (other !is BlockText || length != other.length) return false
        var left: BlockText? = this
        var right: BlockText? = other
        while (left !== right) {
            if (left == null || right == null || left.text.length != right.text.length || left.separators != right.separators) {
                // A snapshot constructed from a String can have different piece boundaries.
                return toString() == other.toString()
            }
            if ((left.separators > 0 && left.separator != right.separator) || left.text != right.text) return false
            left = left.prefix
            right = right.prefix
        }
        return true
    }

    override fun hashCode(): Int = toString().hashCode()

    companion object {
        val Empty = BlockText("")
    }
}

/** A trailing backslash is visible until the prose continues on another line. */
private class Prose(
    val visible: BlockText = BlockText.Empty,
    private val continued: BlockText = BlockText.Empty,
    private val separator: Char = ' ',
) {
    fun line(line: String, work: ParseWork?): Prose {
        val text = line.trim()
        val separators = if (continued.length > 0 && text.isNotEmpty()) 1 else 0
        val visible = continued.append(text, separator, separators, work)
        // Two are one that is escaped.
        val backslash = text.takeLastWhile { it == '\\' }.length % 2 == 1
        val continued = if (backslash) continued.append(text.dropLast(1).trimEnd(), separator, separators, work) else visible
        val nextSeparator = if (backslash || line.endsWith("  ")) '\n' else ' '
        return Prose(visible, continued, nextSeparator)
    }

    /** With [line], of display math that goes on: its line break stays, and a backslash is TeX's. */
    fun mathLine(line: String, work: ParseWork?): Prose {
        val text = line.trim()
        val all = continued.append(text, separator, if (continued.length > 0 && text.isNotEmpty()) 1 else 0, work)
        return Prose(all, all, '\n')
    }

    /** With what comes next on a line of its own. */
    fun broken() = Prose(visible, continued, '\n')

    /** What shows while math from [start] on is open: its backslashes too, which only a formula's end makes TeX's. */
    fun asWritten(start: Int): BlockText {
        val text = visible.toString()
        val from = start.coerceAtMost(text.length)
        return BlockText(text.substring(0, from) + text.substring(from).replace("\\", "\\\\"))
    }
}

/** The fence character and its count, when [trimmed] opens fenced code. */
internal fun fenceOf(trimmed: String): Pair<Char, Int>? {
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
private val setextUnderline = Regex("""(=+|-+)[ \t]*""")
private val thematicBreak = Regex("""([-*_])[ \t]*(\1[ \t]*){2,}""")

/** A quoted line's text, without its > and the space after it. */
private fun unquoted(trimmed: String): String = trimmed.drop(1).let { if (it.startsWith(' ')) it.drop(1) else it }

/** [lines] as a table, when the second is a delimiter row with a cell for each of the first's. */
private fun table(lines: List<String>, depth: Int): MarkdownBlock.Table? {
    if (lines.size < 2) return null
    val header = cells(lines[0])
    val delimiters = cells(lines[1])
    if (delimiters.size != header.size || !delimiters.all { delimiterCell.matches(it) }) return null
    val alignments = delimiters.map {
        when {
            it.startsWith(':') && it.endsWith(':') -> CellAlignment.Center
            it.endsWith(':') -> CellAlignment.End
            else -> CellAlignment.Start
        }
    }
    // A row with too few cells is filled out, and one with too many cut short, as GitHub does.
    val written = lines.drop(2).map { cells(it) }
    val rows = written.map { it.take(header.size) + List(maxOf(0, header.size - it.size)) { "" } }
    return MarkdownBlock.Table(header, alignments, rows, depth, cut = written.any { it.size > header.size })
}

private val delimiterCell = Regex(""":?-+:?""")

/** A table row's cells: split at each pipe that isn't escaped, without the outer pipes. */
private fun cells(row: String): List<String> {
    val cells = mutableListOf<String>()
    val cell = StringBuilder()
    var i = 0
    while (i < row.length) {
        val c = row[i]
        when {
            c == '\\' && i + 1 < row.length && row[i + 1] == '|' -> { cell.append('|'); i++ }
            c == '|' -> { cells += cell.toString().trim(); cell.clear() }
            else -> cell.append(c)
        }
        i++
    }
    cells += cell.toString().trim()
    // The pipes that open and close the row bound no cells.
    if (row.trimStart().startsWith('|')) cells.removeAt(0)
    if (cells.size > 1 && row.trimEnd().let { it.endsWith('|') && !it.endsWith("\\|") }) cells.removeAt(cells.lastIndex)
    return cells
}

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
 * [markdownBlocks] for text that grows, as an answer streams. The parser
 * commits each whole line once at each quote level. The last line is
 * speculative. Text whose committed prefix changes is read from the start.
 */
internal class IncrementalMarkdown {
    private val work = ParseWork()
    internal val parsedLines: Int get() = work.lines
    internal val characterWork: Long get() = work.characters
    private var reader = BlockReader(work)
    private var text = ""
    private var appendOrigin: Any? = null

    /** How much of [text] [reader] has read: whole lines, as [String.lines] has them. */
    private var read = 0

    /** How far the line-ending scan reached, including the speculative last line. */
    private var scanned = 0

    /** Whether the last committed line ended in a lone \r, which a \n may yet join. */
    private var lastEndedInReturn = false

    /**
     * The blocks of [new], the text so far. A shared [appendOrigin] means both
     * strings were built by appending to the same source, including when the UI
     * skipped some intermediate updates. A replacement has no such guarantee.
     */
    fun blocks(new: String, finished: Boolean = false, appendOrigin: Any? = null): List<MarkdownBlock> {
        val knownPrefix = new === text || (appendOrigin != null && appendOrigin === this.appendOrigin)
        if (new.length < read || (!knownPrefix && !matchesCommittedPrefix(new))) {
            reader = BlockReader(work)
            read = 0
            scanned = 0
            lastEndedInReturn = false
        }
        text = new
        this.appendOrigin = appendOrigin
        if (lastEndedInReturn && new.getOrNull(read) == '\n') {
            read++
            lastEndedInReturn = false
        }
        var start = read
        var i = if (knownPrefix) scanned.coerceIn(read, new.length) else read
        work.characters += new.length - i
        while (i < new.length) {
            val c = new[i]
            if (c == '\n' || c == '\r') {
                reader.line(new.substring(start, i))
                val crlf = c == '\r' && new.getOrNull(i + 1) == '\n'
                lastEndedInReturn = c == '\r' && !crlf
                i += if (crlf) 2 else 1
                start = i
            } else {
                i++
            }
        }
        read = start
        scanned = new.length
        return reader.ending(new.substring(read), unfinished = !finished)
    }

    private fun matchesCommittedPrefix(new: String): Boolean {
        work.characters += read
        return new.regionMatches(0, text, 0, read)
    }
}

/** A stretch of a block's text set one way. */
internal data class InlineRun(
    val text: String,
    val code: Boolean = false,
    val bold: Boolean = false,
    val emphasis: Boolean = false,
    /** Where it leads, when it is a link: as written, so not always a web address. */
    val link: String? = null,
    /** The formula it is; [text] is that as written, for where none is drawn. */
    val math: MathSource? = null,
)

/**
 * [text] as the runs it is set in, without the marks that say how. With
 * [stars], those of bold and emphasis stay, and backslashes and math are as
 * written: nothing it says is passed over. Without [lines], [text] is only
 * part of a line, as a table's cell is.
 */
internal fun inlineRuns(text: String, stars: Boolean = false, lines: Boolean = true): List<InlineRun> = buildList {
    val atoms = if (stars) null else atomsOf(text, lines)
    inlineRuns(atoms?.text ?: text, InlineRun(""), stars, atoms)
}

private fun MutableList<InlineRun>.inlineRuns(text: String, set: InlineRun, stars: Boolean, atoms: AtomText?) {
    fun plain(from: Int, to: Int) {
        val said = StringBuilder()
        fun flush() {
            if (said.isNotEmpty()) add(set.copy(text = said.toString()))
            said.clear()
        }
        for (i in from until to) {
            val atom = atoms?.atom(text[i])
            if (atom == null || (!atom.code && atom.math == null)) {
                if (atom == null) said.append(text[i]) else said.append(atom.text)
                continue
            }
            flush()
            add(set.copy(text = atom.text, code = atom.code, math = atom.math))
        }
        flush()
    }
    fun starred(inner: String, mark: String, set: InlineRun) {
        if (stars) add(set.copy(text = mark))
        inlineRuns(inner, set, stars, atoms)
        if (stars) add(set.copy(text = mark))
    }
    var last = 0
    // Links don't nest, and a web address within one is its text.
    val pattern = if (set.link == null) inlinePattern else inlineWithoutLinks
    for (match in pattern.findAll(text)) {
        plain(last, match.range.first)
        last = match.range.last + 1
        val groups = match.groupValues
        when {
            groups[1].isNotEmpty() -> add(set.copy(text = groups[1], code = true))
            groups[2].isNotEmpty() -> starred(groups[2], "**", set.copy(bold = true))
            groups[3].isNotEmpty() -> starred(groups[3], "*", set.copy(emphasis = true))
            groups.size > 4 && groups[4].isNotEmpty() -> {
                val address = groups[5].removeSurrounding("<", ">")
                inlineRuns(groups[4], set.copy(link = atoms?.plain(address) ?: address), stars, atoms)
            }
            else -> {
                val address = match.value.withoutStop()
                add(set.copy(text = address, link = address))
                last = match.range.first + address.length
            }
        }
    }
    plain(last, text.length)
}

/** A web address without the end of the sentence it closes, which isn't part of it. */
private fun String.withoutStop(): String = trimEnd('.', ',', ';', ':', '!', '?')

/** Where [text] holds a web address, whatever Markdown makes of the rest. */
internal fun webAddresses(text: String): List<IntRange> = webAddress.findAll(text)
    .map { it.range.first until it.range.first + it.value.withoutStop().length }
    .toList()

/** How long the web address at [at] in [text] is, or null when none starts there. */
internal fun addressAt(text: String, at: Int): Int? = webAddress.matchAt(text, at)?.value?.length

private const val CODE_OR_EMPHASIS = """`([^`]+)`|\*\*(?=\S)(.+?)\*\*|(?<![\w*])\*([^*\s][^*]*)\*(?![\w*])"""
// A picture that isn't drawn is its name, leading where the picture is; its mark goes.
private const val LINK = """(?:(?<![\w!])!)?\[((?:[^\[\]`]|`[^`]*`)+)\]\((<[^>]*>|(?:[^\s()]|\([^\s()]*\))+)(?:\s+"[^"]*")?\)"""
private const val WEB_ADDRESS = """\bhttps?://[^\s<>"'`\[\]()|*\uE000-\uF8FF]+(?:\([^\s()]*\)[^\s<>"'`\[\]()|*\uE000-\uF8FF]*)*"""
private val inlinePattern = Regex("$CODE_OR_EMPHASIS|$LINK|$WEB_ADDRESS")
private val inlineWithoutLinks = Regex(CODE_OR_EMPHASIS)
private val webAddress = Regex(WEB_ADDRESS)
