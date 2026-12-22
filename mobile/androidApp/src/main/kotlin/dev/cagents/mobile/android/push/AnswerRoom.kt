package dev.cagents.mobile.android.push

import android.content.Context
import android.graphics.Typeface
import android.text.TextPaint
import android.util.TypedValue

/**
 * Whether a notification that pops up shows all of a request beside its
 * answers. Popped up it has one line for the request, cut off where the line
 * ends, with the answers beneath it: an "Allow once" there would approve a
 * command whose end nobody saw. Expanded in the shade it shows everything,
 * but the same buttons serve both.
 */
internal object AnswerRoom {
    /** Android shows no more actions than this. */
    private const val MOST = 3

    /** What a notification keeps of the screen's width beside its text, in dp: margins, its icon and its expand button. */
    private const val BESIDE = 144f

    /** The widest the text may count on, in dp, as where a large screen's notifications don't fill it. */
    private const val WIDEST = 411f

    /** The room around each action's label, in dp. */
    private const val AROUND_LABEL = 28f

    /** Makers' fonts and layouts differ, so it leaves some room over. */
    private const val SURE = 0.9f

    /** Whether [request] and all of [labels] show on a screen [screen] dp wide, each text as wide as [width] says, in dp. */
    fun fits(request: String, labels: List<String>, screen: Float, width: (String) -> Float): Boolean {
        val room = (minOf(screen, WIDEST) - BESIDE) * SURE
        return labels.size in 1..MOST && request.isNotBlank() && request.none { it == '\n' || it == '\r' } &&
            width(request) <= room && labels.sumOf { (width(it) + AROUND_LABEL).toDouble() } <= room
    }

    /** As [fits], in this phone's font and size. */
    fun fits(context: Context, request: String, labels: List<String>): Boolean {
        val resources = context.resources
        val metrics = resources.displayMetrics
        val paint = TextPaint().apply {
            typeface = Typeface.DEFAULT
            textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 14f, metrics)
        }
        return fits(request, labels, resources.configuration.smallestScreenWidthDp.toFloat()) { paint.measureText(it) / metrics.density }
    }
}
