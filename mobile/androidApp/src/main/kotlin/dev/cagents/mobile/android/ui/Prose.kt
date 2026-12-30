package dev.cagents.mobile.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.InlineTextContent
import androidx.compose.foundation.text.appendInlineContent
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.drawscope.drawIntoCanvas
import androidx.compose.ui.graphics.nativeCanvas
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.Placeholder
import androidx.compose.ui.text.PlaceholderVerticalAlign
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.LineHeightStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.withLink
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.math.Formula
import dev.cagents.mobile.android.math.MATH_SCALE
import dev.cagents.mobile.android.math.Typeset
import kotlin.math.ceil

// ---------------------------------------------------------------------------
// A block's text as it shows: its words set as [inlineRuns] reads them, its
// formulas drawn among them, and display math on lines of its own.
// ---------------------------------------------------------------------------

/** The least a formula shrinks to fit the screen before it scrolls sideways instead, as on the desktop. */
private const val SMALLEST = 0.75f

/**
 * [text] in full, the web's links opening in the browser. With [blocks],
 * display math, and a formula too wide for a line, stands between the words
 * around it. [whole], all of it stays as written.
 */
@Composable
internal fun Prose(text: String, whole: Boolean, style: TextStyle, color: Color, modifier: Modifier = Modifier, blocks: Boolean = true) {
    val runs = remember(text, whole, blocks) { inlineRuns(text, stars = whole, lines = blocks) }
    if (runs.none { it.math != null }) {
        Text(annotated(runs), style = style, color = color, modifier = modifier)
        return
    }
    val set = typeset(runs, blocks)
    BoxWithConstraints(modifier) {
        val room = maxWidth
        val em = with(LocalDensity.current) { (style.fontSize * MATH_SCALE).toDp() }
        val parts = if (blocks) partsOf(set) { it.width * em.value * SMALLEST > room.value } else listOf(ProsePart.Words(set))
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            parts.forEach { part ->
                when (part) {
                    is ProsePart.Words -> WithFormulas(part.runs, style, color, room)
                    is ProsePart.Display -> DisplayFormula(part.math, part.formula, part.closing, style, color, room)
                }
            }
        }
    }
}

/** A table cell wraps at [room], unless a formula needs more room even at the smallest readable scale. */
@Composable
internal fun CellText(text: String, whole: Boolean, style: TextStyle, room: Dp, textAlign: TextAlign, modifier: Modifier = Modifier) {
    val runs = remember(text, whole) { inlineRuns(text, stars = whole, lines = false) }
    if (runs.none { it.math != null }) {
        Text(annotated(runs), style = style, textAlign = textAlign, modifier = modifier.widthIn(max = room))
    } else {
        WithFormulas(typeset(runs, display = false), style, LocalContentColor.current, room, modifier, textAlign)
    }
}

/** A run, and the formula it is once that is typeset. */
internal data class SetRun(val run: InlineRun, val formula: Formula? = null)

/** Each of [runs] with its formula; without [display], display math is set as math in a line is, as where there is no room for lines of its own. */
@Composable
private fun typeset(runs: List<InlineRun>, display: Boolean): List<SetRun> {
    val typesetter = LocalContext.current.graph.typesetter
    val states = remember(runs, display, typesetter) {
        runs.map { run -> run.math?.let { typesetter.typeset(it.tex, it.display && display && run.link == null) } }
    }
    return runs.zip(states) { run, state ->
        when (val typeset = state?.value) {
            is Typeset.Ready -> SetRun(run, typeset.formula)
            Typeset.Failed -> SetRun(run.math?.undrawn?.let { run.copy(text = it.text, code = it.code, math = null) } ?: run)
            Typeset.Waiting, null -> SetRun(run)
        }
    }
}

private sealed interface ProsePart {
    class Words(val runs: List<SetRun>) : ProsePart
    /** A formula on a line of its own, with the punctuation that closes it. */
    class Display(val math: MathSource, val formula: Formula, val closing: String = "") : ProsePart
}

/** [runs] with display math, and what is [tooWide] for a line, between the words before and after it. */
private fun partsOf(runs: List<SetRun>, tooWide: (Formula) -> Boolean): List<ProsePart> {
    val parts = ArrayList<ProsePart>()
    var words = ArrayList<SetRun>()
    fun endWords() {
        val said = trimmed(words)
        if (said.isNotEmpty()) parts += ProsePart.Words(said)
        words = ArrayList()
    }
    for (set in runs) {
        val math = set.run.math
        if (math != null && set.formula != null && set.run.link == null && (math.display || tooWide(set.formula))) {
            endWords()
            parts += ProsePart.Display(math, set.formula)
            continue
        }
        val display = parts.lastOrNull() as? ProsePart.Display
        if (display == null || words.isNotEmpty() || math != null || set.run.code || set.run.link != null) {
            words += set
            continue
        }
        // What closes the formula stays with it rather than start the next line.
        val closing = closingPunctuation(set.run.text)
        if (closing.isNotEmpty()) parts[parts.lastIndex] = ProsePart.Display(display.math, display.formula, display.closing + closing)
        if (closing.length < set.run.text.length) words += SetRun(set.run.copy(text = set.run.text.substring(closing.length)))
    }
    endWords()
    return parts
}

/** The punctuation [text] starts with that closes what stands before it; none where it is part of a word, as in "'s". */
internal fun closingPunctuation(text: String): String {
    val closing = text.takeWhile { it in CLOSING }
    return if (text.getOrNull(closing.length)?.isLetterOrDigit() == true) closing.trimEnd('\'', '’') else closing
}

private const val CLOSING = ".,;:!?…)]}'\"’”»、。，；：！？）］｝」』】》"

/** [runs] without the white space around them; none when that is all they are. */
private fun trimmed(runs: List<SetRun>): List<SetRun> {
    fun SetRun.isWords() = run.math == null && !run.code
    val shown = runs.dropWhile { it.isWords() && it.run.text.isBlank() }.dropLastWhile { it.isWords() && it.run.text.isBlank() }.toMutableList()
    shown.firstOrNull()?.takeIf { it.isWords() }?.let { shown[0] = SetRun(it.run.copy(text = it.run.text.trimStart())) }
    shown.lastOrNull()?.takeIf { it.isWords() }?.let { shown[shown.lastIndex] = SetRun(it.run.copy(text = it.run.text.trimEnd())) }
    return shown
}

/** A line that can scroll, such as a table's or display math's, need only shrink a formula a little. */
internal fun formulaScale(width: Float, room: Float, canScroll: Boolean): Float =
    (room / width).coerceIn(if (canScroll) SMALLEST else 0f, 1f)

/** Words with formulas on their baseline. In a table, [cellAlignment] says where to set them in the cell. */
@Composable
private fun WithFormulas(
    runs: List<SetRun>,
    style: TextStyle,
    color: Color,
    room: Dp,
    modifier: Modifier = Modifier,
    cellAlignment: TextAlign? = null,
) {
    val linkColor = MaterialTheme.colorScheme.primary
    val middle = middleOf(style)
    val widthOf = widthOfWords(style)
    val content = HashMap<String, InlineTextContent>()
    val density = LocalDensity.current
    val em = with(density) { (style.fontSize * MATH_SCALE).toPx() }
    val width = with(density) { room.toPx() }
    var widest = 0
    runs.forEachIndexed { index, set ->
        val formula = set.formula ?: return@forEachIndexed
        val closing = runs.getOrNull(index + 1)?.run?.takeIf { it.math == null && !it.code }?.let { closingPunctuation(it.text) }.orEmpty()
        // A run of marks as long as a line, such as dot leaders, wraps instead.
        val after = widthOf(closing).takeIf { it < width / 4 } ?: 0
        val fit = formulaScale(formula.width * em, width - after, canScroll = cellAlignment != null)
        if (cellAlignment != null) widest = maxOf(widest, ceil(formula.width * (em * fit)).toInt() + after)
        val ink = if (set.run.link?.let(::isWebAddress) == true) linkColor else color
        content[idOf(index)] = inlineFormula(formula, em * fit, middle, ink)
    }
    // The table asks each cell for its intrinsic widths before it assigns a column.
    // Let words wrap at the usual limit, but keep the widest box and its punctuation together.
    val bounds = if (cellAlignment == null) modifier else {
        val least = with(density) { widest.toDp() }
        modifier.widthIn(min = least, max = maxOf(least, room))
    }
    // Lines keep their height, and only one with a taller formula grows.
    val lines = (style.lineHeightStyle ?: LineHeightStyle.Default).copy(mode = LineHeightStyle.Mode.Minimum)
    Text(
        annotated(runs),
        style = style.copy(lineHeightStyle = lines),
        color = color,
        textAlign = cellAlignment,
        inlineContent = content,
        modifier = bounds.semantics { contentDescription = spoken(runs.map { it.run }) },
    )
}

/** Display math, [closing] after it: centered, shrunk a little where that makes it fit, and else scrolling sideways. */
@Composable
private fun DisplayFormula(math: MathSource, formula: Formula, closing: String, style: TextStyle, color: Color, room: Dp) {
    val scroll = rememberScrollState()
    val density = LocalDensity.current
    val em = with(density) { (style.fontSize * MATH_SCALE).toPx() }
    val free = with(density) { room.toPx() } - widthOfWords(style)(closing)
    val fit = formulaScale(formula.width * em, free, canScroll = true)
    val scrolls = formula.width * em * fit > free + 1
    val background = MaterialTheme.colorScheme.background
    val thumb = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.45f)
    Box(
        Modifier
            .fillMaxWidth()
            .then(if (scrolls) Modifier.sidewaysScrollAffordance(scroll, background, thumb).horizontalScroll(scroll).padding(bottom = 10.dp) else Modifier),
        contentAlignment = Alignment.Center,
    ) {
        // Text, so that it is selected and copied with the words around it, as it was written.
        Text(
            buildAnnotatedString {
                appendInlineContent(idOf(0), math.onOneLine)
                append(closing)
            },
            style = style.copy(lineHeight = TextUnit.Unspecified),
            color = color,
            softWrap = false,
            inlineContent = mapOf(idOf(0) to inlineFormula(formula, em * fit, middleOf(style), color)),
            modifier = Modifier.semantics { contentDescription = spokenMath(math.tex) + closing },
        )
    }
}

private fun idOf(index: Int) = "math$index"

/**
 * [formula] as a box in a line, [em] pixels to the em. Text places a box by
 * its middle, not by a baseline within it, so the box reaches as far below
 * the text's own middle, [middle] above the baseline, as above it.
 */
@Composable
private fun inlineFormula(formula: Formula, em: Float, middle: Float, color: Color): InlineTextContent {
    val half = maxOf(formula.height * em - middle, formula.depth * em + middle, 1f)
    val placeholder = with(LocalDensity.current) {
        Placeholder((formula.width * em).toSp(), (half * 2).toSp(), PlaceholderVerticalAlign.TextCenter)
    }
    return InlineTextContent(placeholder) {
        Box(Modifier.fillMaxSize().drawBehind { drawIntoCanvas { formula.draw(it.nativeCanvas, 0f, half + middle, em, color.toArgb()) } })
    }
}

/** How wide a few words are on one line in [style], in pixels. */
@Composable
private fun widthOfWords(style: TextStyle): (String) -> Int {
    val measurer = rememberTextMeasurer()
    val density = LocalDensity.current
    return remember(style, density, measurer) {
        { words -> if (words.isEmpty()) 0 else measurer.measure(words, style, softWrap = false, density = density).size.width }
    }
}

/** How far above its baseline the middle of [style]'s text is, in pixels. */
@Composable
private fun middleOf(style: TextStyle): Float {
    val measurer = rememberTextMeasurer(cacheSize = 1)
    val density = LocalDensity.current
    return remember(style, density, measurer) {
        val text = measurer.measure("x", style.copy(lineHeight = TextUnit.Unspecified), density = density)
        text.firstBaseline - text.size.height / 2f
    }
}

/** [runs] in their styles, a link to the web opening in the browser; others, as to a file, are only words here. */
@Composable
@JvmName("annotatedRuns")
private fun annotated(runs: List<InlineRun>): AnnotatedString = remember(runs) { runs.map { SetRun(it) } }.let { annotated(it) }

@Composable
private fun annotated(runs: List<SetRun>): AnnotatedString {
    val codeBackground = MaterialTheme.colorScheme.surfaceContainerHigh
    val linkColor = MaterialTheme.colorScheme.primary
    return remember(runs, codeBackground, linkColor) {
        val links = TextLinkStyles(SpanStyle(color = linkColor, textDecoration = TextDecoration.Underline))
        buildAnnotatedString {
            runs.forEachIndexed { index, set ->
                val run = set.run
                val style = SpanStyle(
                    fontFamily = FontFamily.Monospace.takeIf { run.code },
                    background = if (run.code) codeBackground else Color.Unspecified,
                    fontWeight = FontWeight.SemiBold.takeIf { run.bold },
                    fontStyle = FontStyle.Italic.takeIf { run.emphasis },
                )
                val put = {
                    if (set.formula != null && run.math != null) appendInlineContent(idOf(index), run.math.onOneLine)
                    else withStyle(style) { append(run.text) }
                }
                val address = run.link?.takeIf(::isWebAddress)
                if (address == null) put() else withLink(LinkAnnotation.Url(address, links)) { put() }
            }
        }
    }
}
