package dev.cagents.mobile.android.math

import android.content.res.AssetManager
import android.graphics.Paint
import android.graphics.Typeface
import java.text.Normalizer

/** KaTeX's fonts, which RaTeX brings as assets, each read when a formula first needs it. Used by one thread. */
class MathFonts(private val assets: AssetManager) {
    private val read = HashMap<String, Typeface?>()
    private val paint = Paint()

    /**
     * The font to draw [text] in, which RaTeX set in the one it calls [name];
     * null when the phone has nothing that draws it. The phone's own fonts
     * stand behind each of KaTeX's for what that lacks.
     */
    fun drawing(name: String, text: String): Typeface? {
        // RaTeX leaves these to the phone's fonts.
        val font = if (name.startsWith("CJK") || name.startsWith("Emoji")) Typeface.DEFAULT else named(name)
        paint.typeface = font ?: return null
        return font.takeIf { paint.hasGlyph(text) }
    }

    private fun named(name: String): Typeface? = read.getOrPut(name) {
        if (!name.all { it.isLetterOrDigit() || it == '-' }) return@getOrPut null
        try {
            Typeface.createFromAsset(assets, "fonts/KaTeX_$name.ttf")
        } catch (_: RuntimeException) {
            null
        }
    }

    companion object {
        /** [character] as KaTeX's fonts have it: a letter Unicode has bold, or in script, is a plain one in the font that is so. */
        fun lettersOf(character: Int): String {
            val text = String(Character.toChars(character))
            return if (character in 0x1D400..0x1D7FF) Normalizer.normalize(text, Normalizer.Form.NFKC) else text
        }
    }
}
