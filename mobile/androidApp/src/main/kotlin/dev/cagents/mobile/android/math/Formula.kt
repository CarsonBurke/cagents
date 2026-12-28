package dev.cagents.mobile.android.math

import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.graphics.Typeface
import android.os.Parcel
import io.ratex.DisplayItem
import io.ratex.DisplayList
import io.ratex.PathCommand
import io.ratex.RaTeXColor
import kotlin.math.abs

/** A formula's em as a multiple of the size of the text around it, as on the desktop: KaTeX's fonts are small beside an interface's. */
const val MATH_SCALE = 1.2f

/**
 * A formula set by RaTeX, in em: its [width], how far it reaches above the
 * baseline ([height]) and below ([depth]), and what it draws. Colors are the
 * text's, except where the TeX sets one.
 */
class Formula private constructor(val width: Float, val height: Float, val depth: Float, private val marks: List<Mark>) {
    private sealed interface Mark {
        val color: Int?

        class Glyph(val font: Typeface, val text: String, val x: Float, val y: Float, val scale: Float, override val color: Int?) : Mark
        class Rule(val left: Float, val y: Float, val right: Float, val thickness: Float, override val color: Int?) : Mark
        class Box(val left: Float, val top: Float, val right: Float, val bottom: Float, override val color: Int?) : Mark
        class Outline(val path: Path, val fill: Boolean, override val color: Int?) : Mark
    }

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.SUBPIXEL_TEXT_FLAG or Paint.LINEAR_TEXT_FLAG)

    /** Draws it with its left edge at [x] and its baseline at [baseline], [em] pixels to the em. On one thread at a time. */
    fun draw(canvas: Canvas, x: Float, baseline: Float, em: Float, color: Int) {
        canvas.save()
        canvas.translate(x, baseline - height * em)
        for (mark in marks) {
            paint.color = mark.color ?: color
            paint.style = Paint.Style.FILL
            when (mark) {
                is Mark.Glyph -> {
                    paint.typeface = mark.font
                    paint.textSize = em * mark.scale
                    canvas.drawText(mark.text, mark.x * em, mark.y * em, paint)
                }
                // A fraction's bar is never thinner than a pixel, or it would fade.
                is Mark.Rule -> {
                    val half = maxOf(mark.thickness * em, 1f) / 2
                    canvas.drawRect(mark.left * em, mark.y * em - half, mark.right * em, mark.y * em + half, paint)
                }
                is Mark.Box -> canvas.drawRect(mark.left * em, mark.top * em, mark.right * em, mark.bottom * em, paint)
                is Mark.Outline -> {
                    canvas.save()
                    canvas.scale(em, em)
                    if (!mark.fill) {
                        paint.style = Paint.Style.STROKE
                        paint.strokeWidth = OUTLINE
                    }
                    canvas.drawPath(mark.path, paint)
                    canvas.restore()
                }
            }
        }
        canvas.restore()
    }

    companion object {
        /**
         * The formula [write] wrote; null when it is out of bounds or needs a
         * character [fonts] can't draw. What wrote it read an agent's text,
         * so nothing in it is taken on trust.
         */
        fun read(parcel: Parcel, fonts: MathFonts): Formula? {
            fun number(): Float = parcel.readFloat().also { require(it.isFinite() && abs(it) < FARTHEST) }
            fun color(): Int? = parcel.readInt().takeIf { it != BLACK }
            val width = number()
            val height = number()
            val depth = number()
            if (width <= 0 || width > WIDEST || maxOf(abs(height), abs(depth), height + depth) > TALLEST) return null
            val count = parcel.readInt()
            require(count in 0..MOST_MARKS)
            val marks = ArrayList<Mark>(count)
            repeat(count) {
                marks += when (val kind = parcel.readInt()) {
                    GLYPH -> {
                        val name = parcel.readString().orEmpty()
                        val character = parcel.readInt()
                        require(Character.isValidCodePoint(character))
                        val text = MathFonts.lettersOf(character)
                        val font = fonts.drawing(name, text) ?: return null
                        Mark.Glyph(font, text, number(), number(), number(), color())
                    }
                    RULE -> Mark.Rule(number(), number(), number(), number(), color())
                    BOX -> Mark.Box(number(), number(), number(), number(), color())
                    OUTLINE_PATH -> {
                        val path = Path()
                        val steps = parcel.readInt()
                        require(steps in 0..MOST_STEPS)
                        repeat(steps) {
                            when (parcel.readInt()) {
                                MOVE -> path.moveTo(number(), number())
                                LINE -> path.lineTo(number(), number())
                                QUAD -> path.quadTo(number(), number(), number(), number())
                                CUBIC -> path.cubicTo(number(), number(), number(), number(), number(), number())
                                else -> path.close()
                            }
                        }
                        Mark.Outline(path, parcel.readInt() != 0, color())
                    }
                    else -> throw IllegalArgumentException("no mark $kind")
                }
            }
            return Formula(width, height, depth, marks)
        }

        /** Writes [list] for [read], in another process. */
        internal fun write(list: DisplayList, parcel: Parcel) {
            fun number(vararg numbers: Double) = numbers.forEach { parcel.writeFloat(it.toFloat()) }
            fun color(color: RaTeXColor) = parcel.writeInt(color.toArgb())
            require(list.items.size <= MOST_MARKS)
            number(list.width, list.height, list.depth)
            parcel.writeInt(list.items.size)
            for (item in list.items) {
                when (item) {
                    is DisplayItem.GlyphPath -> {
                        parcel.writeInt(GLYPH)
                        parcel.writeString(item.font)
                        parcel.writeInt(item.charCode)
                        number(item.x, item.y, item.scale)
                        color(item.color)
                    }
                    is DisplayItem.Line -> {
                        parcel.writeInt(RULE)
                        number(item.x, item.y, item.x + item.width, item.thickness)
                        color(item.color)
                    }
                    is DisplayItem.Rect -> {
                        parcel.writeInt(BOX)
                        number(item.x, item.y, item.x + item.width, item.y + item.height)
                        color(item.color)
                    }
                    is DisplayItem.Path -> {
                        parcel.writeInt(OUTLINE_PATH)
                        parcel.writeInt(item.commands.size)
                        val (x, y) = item.x to item.y
                        for (step in item.commands) {
                            when (step) {
                                is PathCommand.MoveTo -> { parcel.writeInt(MOVE); number(x + step.x, y + step.y) }
                                is PathCommand.LineTo -> { parcel.writeInt(LINE); number(x + step.x, y + step.y) }
                                is PathCommand.QuadTo -> { parcel.writeInt(QUAD); number(x + step.x1, y + step.y1, x + step.x, y + step.y) }
                                is PathCommand.CubicTo -> {
                                    parcel.writeInt(CUBIC)
                                    number(x + step.x1, y + step.y1, x + step.x2, y + step.y2, x + step.x, y + step.y)
                                }
                                PathCommand.Close -> parcel.writeInt(CLOSE)
                            }
                        }
                        parcel.writeInt(if (item.fill) 1 else 0)
                        color(item.color)
                    }
                }
            }
        }

        private const val GLYPH = 0
        private const val RULE = 1
        private const val BOX = 2
        private const val OUTLINE_PATH = 3
        private const val MOVE = 0
        private const val LINE = 1
        private const val QUAD = 2
        private const val CUBIC = 3
        private const val CLOSE = 4

        /** What RaTeX sets text in that the TeX gives no color. */
        private const val BLACK = 0xFF000000.toInt()

        /** An outline's stroke, in em: TeX's rule. */
        private const val OUTLINE = 0.04f

        // The desktop's bounds, past which no screen shows a formula legibly.
        private const val WIDEST = 400f
        private const val TALLEST = 120f
        private const val FARTHEST = 1e4f
        private const val MOST_MARKS = 8192
        private const val MOST_STEPS = 1 shl 16
    }
}
