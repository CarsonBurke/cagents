package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Picture
import kotlin.math.max
import kotlin.math.roundToInt

// ---------------------------------------------------------------------------
// The pictures in an agent's answer: which of its Markdown images show as
// pictures, which of them belong together, and how large each is drawn.
// ---------------------------------------------------------------------------

/** A picture where an answer shows it, under the words that say what it is. */
internal data class Figure(val caption: String, val picture: Picture)

/**
 * [blocks] with each image that is one of [pictures] as a picture of its own,
 * between the words around it. Images next to each other belong together, and
 * so do those of one table row, named by their columns. An image that isn't
 * among them, such as one on the web, stays a link: loading it would tell its
 * host about the conversation.
 */
internal fun withFigures(blocks: List<MarkdownBlock>, pictures: List<Picture>): List<MarkdownBlock> {
    val known = pictures.associateBy { it.address }
    val shown = blocks.flatMap { block ->
        val made: List<MarkdownBlock>? = when (block) {
            is MarkdownBlock.Paragraph -> block.text.parts(known)?.map { part ->
                part.figures?.let { MarkdownBlock.Figures(it) } ?: MarkdownBlock.Paragraph(part.words)
            }
            is MarkdownBlock.ListItem -> block.text.parts(known)?.mapIndexed { index, part ->
                part.figures?.let { MarkdownBlock.Figures(it, block.depth + 1) }
                    ?: MarkdownBlock.ListItem(block.depth, if (index == 0) block.marker else ListMarker.None, part.words)
            }
            is MarkdownBlock.Quote -> listOf(MarkdownBlock.Quote(withFigures(block.blocks, pictures), block.depth))
            is MarkdownBlock.Table -> block.figures(known)
            else -> null
        }
        made ?: listOf(block)
    }
    // Paragraphs of nothing but a picture, one right after the other.
    val together = ArrayList<MarkdownBlock>(shown.size)
    for (block in shown) {
        val before = together.lastOrNull()
        if (block is MarkdownBlock.Figures && before is MarkdownBlock.Figures && block.depth == before.depth &&
            !block.row && !before.row
        ) {
            together[together.lastIndex] = before.copy(figures = before.figures + block.figures)
        } else {
            together += block
        }
    }
    return together
}

/** Every picture [blocks] show, in order. */
internal fun figuresIn(blocks: List<MarkdownBlock>): List<Figure> = blocks.flatMap { block ->
    when (block) {
        is MarkdownBlock.Figures -> block.figures
        is MarkdownBlock.Quote -> figuresIn(block.blocks)
        else -> emptyList()
    }
}

/** Whether [text] names an image that isn't on the web. */
internal fun namesPicture(text: String): Boolean =
    "![" in text && image.findAll(text).any { it.groupValues[2].isNotEmpty() && !it.address().startsWith("http", ignoreCase = true) }

/** Words, or the [figures] that stand between them. */
private class Part(val words: String, val figures: List<Figure>? = null)

/** The text's words and pictures in order; null when it has no image. */
private fun String.parts(known: Map<String, Picture>): List<Part>? {
    if ("![" !in this) return null
    val parts = ArrayList<Part>()
    val words = StringBuilder()
    fun endWords() {
        if (words.isNotBlank()) parts += Part(words.toString().trim())
        words.clear()
    }
    var last = 0
    var found = false
    for (match in image.findAll(this)) {
        // Code, which shows an image's source as written.
        if (match.groupValues[2].isEmpty()) continue
        found = true
        // A picture opens at full size, not where it leads.
        val linked = if (getOrNull(match.range.first - 1) == '[') linkEnd.matchAt(this, match.range.last + 1) else null
        words.append(this, last, if (linked != null) match.range.first - 1 else match.range.first)
        last = (linked ?: match).range.last + 1
        val alt = match.groupValues[1].unescaped().trim()
        val picture = known[match.address()]
        if (picture == null) {
            words.append('[').append(match.groupValues[1].trim().ifEmpty { "Picture" }).append("](").append(match.groupValues[2]).append(')')
            continue
        }
        endWords()
        val figure = Figure(alt, picture)
        val before = parts.lastOrNull()?.figures
        if (before == null) parts += Part("", listOf(figure)) else parts[parts.lastIndex] = Part("", before + figure)
    }
    if (!found) return null
    words.append(this, last, length)
    endWords()
    return parts
}

/** The table's rows as pictures under their columns' names, and what else they say; null when no cell is a picture. */
private fun MarkdownBlock.Table.figures(known: Map<String, Picture>): List<MarkdownBlock>? {
    val read = (listOf(header) + rows).map { row -> row.map { it.parts(known) ?: listOf(Part(it)) } }
    fun List<List<Part>>.pictured() = any { cell -> cell.any { it.figures != null } }
    if (read.none { it.pictured() }) return null
    val out = ArrayList<MarkdownBlock>()
    // Pictures in the header are named by the row of words beneath them, if there is one.
    val headed = read.first().pictured()
    val names = if (headed) read.getOrNull(1)?.takeIf { !it.pictured() } else read.first()
    read.forEachIndexed { index, row ->
        if (row === names) return@forEachIndexed
        val over = names?.takeIf { index == 0 || !headed }
        val figures = ArrayList<Figure>()
        val words = ArrayList<String>()
        row.forEachIndexed { column, cell ->
            val name = over?.getOrNull(column)?.joinToString(" ") { it.words }.orEmpty().plain()
            for (part in cell) {
                part.figures?.forEach { figures += if (name.isEmpty()) it else it.copy(caption = name) }
                    ?: part.words.takeIf { it.isNotBlank() }?.let { words += it }
            }
        }
        if (words.isNotEmpty()) out += MarkdownBlock.Paragraph(words.joinToString(" · "))
        if (figures.isNotEmpty()) out += MarkdownBlock.Figures(figures, depth, row = true)
    }
    return out
}

/** Words without the marks that only set them. */
private fun String.plain(): String = inlineRuns(this).joinToString("") { it.text }.trim()

private fun MatchResult.address(): String = groupValues[2].removeSurrounding("<", ">").unescaped()

private fun String.unescaped(): String = replace(escaped, "$1")

private val escaped = Regex("""\\([!-/:-@\[-`{-~])""")

/** What follows an image that is itself a link. */
private val linkEnd = Regex("""\]\([^\s()]*\)""")

/** An image, its words and address; or code, which holds none. */
private val image = Regex(
    """`+[^`]+`+|!\[((?:[^\[\]\\]|\\.)*)\]\(\s*(<[^<>\n]*>|(?:[^\s()<>]|\([^\s()]*\))+)(?:\s+(?:"[^"]*"|'[^']*'))?\s*\)""",
)

/** How large a picture is drawn, in dp; [cropped], only its top shows. */
internal data class Drawn(val width: Float, val height: Float, val cropped: Boolean = false)

/**
 * [picture] in [room] of width: as wide as the chat, without blowing up a
 * small one. A tall one gives up width to stay within [tallest], and one so
 * tall that it would end up a strip shows its top instead.
 */
internal fun drawn(picture: Picture, room: Float, tallest: Float = TALLEST): Drawn {
    if (picture.width <= 0 || picture.height <= 0) return Drawn(room, minOf(room * 0.75f, tallest))
    val shape = picture.height.toFloat() / picture.width
    val width = minOf(room, picture.width.toFloat())
    if (width * shape <= tallest) return Drawn(width, max(width * shape, 1f))
    val narrowed = tallest / shape
    return if (narrowed >= width * STRIP) Drawn(narrowed, tallest) else Drawn(width, tallest, cropped = true)
}

/**
 * Whether [figures] show side by side in [room] of width: two, each still
 * large enough there to judge. Phone screens are; two wide screenshots on a
 * phone are not, and go one above the other.
 */
internal fun besideEachOther(figures: List<Figure>, room: Float): Boolean {
    if (figures.size != 2) return false
    val each = (room - FIGURE_GAP) / 2
    return each >= NARROWEST_BESIDE && figures.all { (_, picture) ->
        picture.unavailable == null && picture.width > 0 && picture.height > 0 && drawn(picture, each).height >= LOWEST_BESIDE
    }
}

/** The tallest a picture is drawn in the chat, in dp. */
private const val TALLEST = 560f

/** The least of its width a tall picture keeps before it shows its top instead. */
private const val STRIP = 0.5f

/** The gap between two pictures side by side, in dp. */
internal const val FIGURE_GAP = 8f
private const val NARROWEST_BESIDE = 140f
private const val LOWEST_BESIDE = 200f

/**
 * By what power of two to reduce a [width] by [height] picture as it is
 * decoded, to be drawn [shown] pixels wide: never below that, except to stay
 * within what a screen can hold.
 */
internal fun sampleFor(width: Int, height: Int, shown: Int): Int {
    var sample = 1
    while (width / (sample * 2) >= max(shown, 1)) sample *= 2
    while (width.toLong() * height / sample / sample > MOST_PIXELS || max(width, height) / sample > LONGEST_EDGE) sample *= 2
    return sample
}

private const val MOST_PIXELS = 12_000_000L

/** The longest edge every phone's graphics can draw. */
private const val LONGEST_EDGE = 8192

/** Where a zoomed picture stands: its [scale], and how far its centre is from the screen's, in pixels. */
internal data class Zoom(val scale: Float = 1f, val x: Float = 0f, val y: Float = 0f) {
    /**
     * After fingers around a point [atX], [atY] from the screen's centre moved
     * by [panX], [panY] and spread by [by], on a screen of [width] by
     * [height]: what is under them stays under them, and no edge comes inside
     * the screen's.
     */
    fun moved(atX: Float, atY: Float, panX: Float, panY: Float, by: Float, width: Int, height: Int): Zoom {
        val next = (scale * by).coerceIn(1f, DEEPEST_ZOOM)
        val grown = next / scale
        val reachX = width * (next - 1) / 2
        val reachY = height * (next - 1) / 2
        return Zoom(
            next,
            ((x - atX) * grown + atX + panX).coerceIn(-reachX, reachX),
            ((y - atY) * grown + atY + panY).coerceIn(-reachY, reachY),
        )
    }
}

private const val DEEPEST_ZOOM = 10f

/** The closer look a double tap takes. */
internal const val CLOSER = 3f

/** [room] in dp at [density] as whole pixels. */
internal fun pixels(room: Float, density: Float): Int = (room * density).roundToInt()
