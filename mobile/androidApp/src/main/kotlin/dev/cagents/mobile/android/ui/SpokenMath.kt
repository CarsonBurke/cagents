package dev.cagents.mobile.android.ui

// ---------------------------------------------------------------------------
// A formula as TalkBack says it. Read out as written, one is a string of
// backslashes and braces; this says its symbols by name, in their order.
// ---------------------------------------------------------------------------

/** What [runs] say, their formulas in words. */
internal fun spoken(runs: List<InlineRun>): String = runs.joinToString("") { run -> run.math?.let { spokenMath(it.tex) } ?: run.text }

/** [tex] in words, as far as its commands say what they mean. */
internal fun spokenMath(tex: String): String {
    val said = ArrayList<String>()
    SpokenTex(tex, said).group(end = null)
    return said.joinToString(" ").replace(spaces, " ").trim()
}

private val spaces = Regex("""\s+""")

private class SpokenTex(private val tex: String, private val said: MutableList<String>) {
    private var at = 0

    /** Says everything up to [end], or all of it. */
    fun group(end: Char?) {
        while (at < tex.length) {
            if (tex[at] == end) {
                at++
                return
            }
            token()
        }
    }

    /** Says what a command or a mark takes: a group in braces, or one symbol. */
    private fun argument() {
        while (tex.getOrNull(at) == ' ') at++
        if (tex.getOrNull(at) == '{') {
            at++
            group('}')
        } else if (at < tex.length) {
            token()
        }
    }

    private fun token() {
        val c = tex[at++]
        when (c) {
            '{' -> group('}')
            '}', '&', '~' -> Unit
            '_' -> {
                said += "sub"
                argument()
            }
            '^' -> when (val power = simpleArgument()) {
                "2" -> said += "squared"
                "3" -> said += "cubed"
                "'", "\\prime" -> said += "prime"
                "*" -> said += "star"
                "T", "\\top" -> said += "transpose"
                else -> {
                    said += "to the"
                    if (power != null) SpokenTex(power, said).group(null) else argument()
                }
            }
            '\\' -> command()
            '\'' -> said += "prime"
            '-' -> said += "minus"
            '*' -> said += "star"
            '<' -> said += "less than"
            '>' -> said += "greater than"
            '|' -> said += "bar"
            else -> if (c.isLetterOrDigit() || c == '.') {
                // A number is one word, and so are digits around its point.
                val start = at - 1
                if (c.isDigit()) while (at < tex.length && (tex[at].isDigit() || (tex[at] == '.' && tex.getOrNull(at + 1)?.isDigit() == true))) at++
                said += tex.substring(start, at)
            } else {
                said += c.toString()
            }
        }
    }

    /** What follows when it is one symbol, in braces or not, which this then passes. */
    private fun simpleArgument(): String? {
        val match = simple.matchAt(tex, at) ?: return null
        // One that takes something of its own isn't all of it.
        if (match.groupValues[2].drop(1) in taking) return null
        at = match.range.last + 1
        return match.groupValues[1].ifEmpty { match.groupValues[2] }
    }

    private fun command() {
        val name = tex.substring(at).takeWhile { it in 'a'..'z' || it in 'A'..'Z' }.ifEmpty { tex.getOrNull(at)?.toString().orEmpty() }
        at += name.length
        when (name) {
            "frac", "dfrac", "tfrac", "cfrac" -> {
                argument()
                said += "over"
                argument()
            }
            "sqrt" -> {
                if (tex.getOrNull(at) == '[') {
                    at++
                    said += "root"
                    group(']')
                } else {
                    said += "square root"
                }
                said += "of"
                argument()
            }
            "text", "textbf", "textit", "textrm", "mathrm", "operatorname", "mbox" -> words()
            "begin", "end" -> simple.matchAt(tex, at)?.let { at = it.range.last + 1 } ?: braces()
            "hat", "bar", "tilde", "vec", "dot", "overline" -> {
                argument()
                said += name.replace("overline", "bar")
            }
            "\\" -> said += ","
            in silent -> Unit
            else -> said += names[name] ?: if (name.firstOrNull()?.isLetter() == true) name else name.takeIf { it in "{}|%$#&_" }.orEmpty()
        }
    }

    private fun words() {
        if (tex.getOrNull(at) != '{') return argument()
        val end = tex.indexOf('}', at).let { if (it < 0) tex.length else it }
        said += tex.substring(at + 1, end)
        at = minOf(end + 1, tex.length)
    }

    private fun braces() {
        if (tex.getOrNull(at) == '{') at = tex.indexOf('}', at).let { if (it < 0) tex.length else it + 1 }
    }

    private companion object {
        val simple = Regex("""\{(\\[A-Za-z]+|[^\\{}])\}|(\\[A-Za-z]+|[^\\{}\s])""")
        val taking = setOf(
            "frac", "dfrac", "tfrac", "cfrac", "sqrt", "text", "textbf", "textit", "textrm", "mathrm", "operatorname", "mbox", "begin",
            "hat", "bar", "tilde", "vec", "dot", "overline", "mathbb", "mathbf", "mathcal", "mathfrak", "mathsf", "mathit", "boldsymbol", "bm",
        )
        val silent = setOf(
            "left", "right", "big", "Big", "bigg", "Bigg", "bigl", "bigr", "Bigl", "Bigr", "limits", "nolimits", "displaystyle", "textstyle",
            "mathbb", "mathbf", "mathcal", "mathfrak", "mathsf", "mathit", "boldsymbol", "bm", "quad", "qquad", ",", ";", ":", "!", " ",
        )
        val names = mapOf(
            "leq" to "less than or equal to", "le" to "less than or equal to", "geq" to "greater than or equal to", "ge" to "greater than or equal to",
            "lt" to "less than", "gt" to "greater than", "neq" to "not equal to", "ne" to "not equal to", "approx" to "approximately",
            "cdot" to "times", "pm" to "plus or minus", "div" to "divided by", "infty" to "infinity", "int" to "integral", "prod" to "product",
            "partial" to "partial", "nabla" to "gradient", "to" to "to", "rightarrow" to "to", "Rightarrow" to "implies", "implies" to "implies",
            "iff" to "if and only if", "leftarrow" to "from", "mapsto" to "maps to", "forall" to "for all", "exists" to "there exists",
            "subset" to "subset of", "subseteq" to "subset of", "cup" to "union", "cap" to "intersection", "emptyset" to "empty set",
            "propto" to "proportional to", "sim" to "distributed as", "mid" to "given", "ldots" to "and so on", "dots" to "and so on",
            "cdots" to "and so on", "langle" to "", "rangle" to "", "lfloor" to "floor", "rfloor" to "", "lceil" to "ceiling", "rceil" to "",
            "lVert" to "norm", "rVert" to "", "varepsilon" to "epsilon", "varphi" to "phi", "vartheta" to "theta",
        )
    }
}
