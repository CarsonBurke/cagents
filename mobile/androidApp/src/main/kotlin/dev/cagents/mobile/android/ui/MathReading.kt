package dev.cagents.mobile.android.ui

// ---------------------------------------------------------------------------
// What in an answer's text is math, and what is a dollar sign, a price or an
// escaped bracket: the desktop's rules (cagents-ui-kit's markdown_source.rs,
// and the parser it hands the text to), so that both read an answer alike.
// ---------------------------------------------------------------------------

/** Math as an answer has it: its [tex], without the delimiters it is [written] in. */
internal data class MathSource(val tex: String, val display: Boolean, val written: String) {
    /** [written] on one line, as text laid out around a formula has to be. */
    val onOneLine: String get() = written.replace('\n', ' ')

    /**
     * What shows when no typesetter knows it: its source, or null where that
     * is the text it is without math, brackets that were only escaped.
     */
    val undrawn: InlineRun
        get() = if (written.startsWith('\\') && '\n' !in written) InlineRun(unescaped(written)) else InlineRun(written, code = true)
}

/** [text] without the backslashes that only escape. */
private fun unescaped(text: String) = buildString {
    var at = 0
    while (at < text.length) {
        if (text[at] == '\\' && text.getOrNull(at + 1)?.isMark() == true) at++
        append(text[at++])
    }
}

/** What closes math. */
internal enum class MathEnd { Dollars, Parenthesis, Bracket }

/** TeX read up to what closes it: braces balanced, and no dollar sign or backtick inside. [depth] braces are open where it starts. */
internal class Tex(depth: Int = 0) {
    var depth = depth
        private set
    var valid = true
        private set
    val balanced: Boolean get() = valid && depth == 0

    /** Where in [text], from [start], [end] begins; null when [text] doesn't hold it. */
    fun read(text: String, start: Int, end: MathEnd): Int? {
        var at = start
        val stop = minOf(text.length, start + LONGEST_MATH)
        while (at < stop && valid) {
            when (text[at]) {
                '\\' -> {
                    val next = text.getOrNull(at + 1)
                    if ((end == MathEnd.Parenthesis && next == ')') || (end == MathEnd.Bracket && next == ']')) return at
                    if (next != null && next.isMark()) at++
                }
                '$' -> if (end == MathEnd.Dollars && text.getOrNull(at + 1) == '$') return at else valid = false
                '`' -> valid = false
                '{' -> depth++
                '}' -> if (depth == 0) valid = false else depth--
            }
            at++
        }
        return null
    }
}

/** Whether a backslash before this escapes it. */
private fun Char.isMark(): Boolean = this in '!'..'/' || this in ':'..'@' || this in '['..'`' || this in '{'..'~'

/** A piece of a block's text that means one thing, whatever Markdown makes of the characters in it. */
internal data class Atom(val text: String, val code: Boolean = false, val math: MathSource? = null)

/**
 * A block's text with each code span, formula and escaped character in it
 * replaced by one private-use character, for the patterns that look for
 * emphasis and links to pass over. [atoms] holds what each stands for.
 */
internal class AtomText(val text: String, private val atoms: List<Atom>) {
    fun atom(c: Char): Atom? = if (c in FIRST_ATOM..LAST_ATOM) atoms.getOrNull(c - FIRST_ATOM) else null

    /** [part] of [text] as it was written, but for the backslashes that only escape. */
    fun plain(part: String): String =
        if (part.none { it in FIRST_ATOM..LAST_ATOM }) part else buildString { part.forEach { c -> append(atom(c)?.text ?: c) } }
}

internal const val FIRST_ATOM = '\uE000'
internal const val LAST_ATOM = '\uF8FF'

/** Reads [text]'s code spans, math and escapes; null when it has none. With [lines], a bracket that starts and ends [text] does so for a line. */
internal fun atomsOf(text: String, lines: Boolean = true): AtomText? {
    if (text.none { it == '\\' || it == '$' || it == '`' || it in FIRST_ATOM..LAST_ATOM }) return null
    val out = StringBuilder(text.length)
    val atoms = ArrayList<Atom>()
    val words = Words(text)
    fun put(atom: Atom) {
        if (atoms.size <= LAST_ATOM - FIRST_ATOM) {
            out.append(FIRST_ATOM + atoms.size)
            atoms += atom
        } else {
            out.append(atom.text)
        }
    }
    // Whether a dollar sign before this one is still without another to pair with.
    var dollar = false
    // The end of a pair that was no math, which opens none either.
    var spent = -1
    var at = 0
    while (at < text.length) {
        val c = text[at]
        val next = text.getOrNull(at + 1)
        when {
            c == '\\' && (next == '(' || next == '[') -> {
                val end = if (dollar) null else bracketed(text, at, lines, words)
                if (end != null) {
                    put(Atom(text.substring(at, end), math = MathSource(text.substring(at + 2, end - 2), next == '[', text.substring(at, end))))
                    at = end
                } else {
                    put(Atom(next.toString()))
                    at += 2
                }
            }
            c == '\\' && next != null && next.isMark() -> {
                put(Atom(next.toString()))
                at += 2
            }
            c == '`' -> {
                val run = text.runOf('`', at)
                val end = closingRun(text, at + run, run)
                put(if (end == null) Atom(text.substring(at, at + run)) else Atom(codeIn(text.substring(at + run, end)), code = true))
                at = if (end == null) at + run else end + run
            }
            c == '$' -> {
                val display = next == '$'
                val end = if (at == spent) null else dollars(text, at, display)
                val mark = if (display) 2 else 1
                when {
                    at == spent -> {
                        out.append(c)
                        at++
                    }
                    end == null -> {
                        out.append(c)
                        dollar = !dollar
                        at++
                    }
                    !display && priceOrVariable(text, at, end) -> {
                        out.append(c)
                        spent = end
                        at++
                    }
                    else -> {
                        val written = text.substring(at, end + mark)
                        val tex = text.substring(at + mark, end)
                        put(Atom(written, math = if (tex.isBlank()) null else MathSource(tex, display, written)))
                        at = end + mark
                    }
                }
            }
            // What stands for itself, so that no other character is taken for an atom.
            c in FIRST_ATOM..LAST_ATOM -> {
                put(Atom(c.toString()))
                at++
            }
            // An address keeps its dollar signs, and its backslashes unless it is a link's.
            c == 'h' && text.startsWith("http", at) -> {
                val end = at + (addressAt(text, at) ?: 1)
                val linked = text.startsWith("](", at - 2) || text.startsWith("](<", at - 3)
                while (at < end) {
                    val escaped = linked && text[at] == '\\' && at + 1 < end && text[at + 1].isMark()
                    if (escaped) put(Atom(text[++at].toString())) else out.append(text[at])
                    at++
                }
            }
            else -> {
                out.append(c)
                at++
            }
        }
    }
    return AtomText(out.toString(), atoms)
}

// A brace or parenthesis begins another shell expansion, except for a
// single-letter function followed by its argument, as in "$f$(x)".
private fun priceOrVariable(text: String, start: Int, end: Int): Boolean {
    return when (val next = text.getOrNull(end + 1)) {
        null -> false
        '{', '_' -> true
        '(' -> {
            val first = text.codePointAt(start + 1)
            !Character.isLetter(first) || start + 1 + Character.charCount(first) != end
        }
        else -> next.isLetterOrDigit()
    }
}

/** Where the math a dollar sign at [at] opens closes, or null when it opens none. */
private fun dollars(text: String, at: Int, display: Boolean): Int? {
    val start = at + if (display) 2 else 1
    if (start >= text.length || (!display && text[start].isWhitespace())) return null
    var depth = 0
    var i = start
    val stop = minOf(text.length, start + LONGEST_MATH)
    while (i < stop) {
        when (text[i]) {
            '\\' -> if (text.getOrNull(i + 1)?.isMark() == true) i++
            // Code is read before the math it would cut in two.
            '`' -> return null
            '{' -> depth++
            '}' -> if (depth-- == 0) return null
            '$' -> if (depth == 0) {
                val closes = if (display) text.getOrNull(i + 1) == '$' else !text[i - 1].isWhitespace()
                return i.takeIf { closes }
            }
        }
        i++
    }
    return null
}

/**
 * Where the math that `\(` or `\[` at [at] opens has ended, or null where the
 * backslash only escapes: those are also how Markdown writes a bracket, as
 * around a citation or in prose about a regular expression.
 */
private fun bracketed(text: String, at: Int, lines: Boolean, words: Words): Int? {
    if (!isFree(text, at, words)) return null
    val end = if (text[at + 1] == '(') MathEnd.Parenthesis else MathEnd.Bracket
    val read = Tex()
    val close = read.read(text, at + 2, end)?.takeIf { read.balanced } ?: return null
    val after = text.getOrNull(close + 2)
    if (after != null && (after.isLetterOrDigit() || after == '(' || after == '[')) return null
    val tex = text.substring(at + 2, close)
    if (tex.none { it.isLetterOrDigit() }) return null
    val math = when (end) {
        MathEnd.Parenthesis -> !isWords(tex) && patterns.none { it in tex }
        // Over several lines, or alone on its own, it is math whatever it holds.
        else -> '\n' in tex || (tex.any { it in "\\^_=+<>" } && !isOption(tex)) ||
            (lines && (at == 0 || text[at - 1] == '\n') && (after == null || after == '\n'))
    }
    return if (math) close + 2 else null
}

/** Whether a delimiter at [at] stands apart from what is before it, and isn't in a link's address. */
private fun isFree(text: String, at: Int, words: Words): Boolean {
    val last = text.getOrNull(at - 1) ?: return true
    return (last.isWhitespace() || last in "([{\"'*“‘") && !words.addressed(at)
}

/** The words of [text], read once however often one is asked about. */
private class Words(private val text: String) {
    private var read = 0
    private var addressed = false

    /** Whether the word up to [at], which only ever goes on, has a link's address in it. */
    fun addressed(at: Int): Boolean {
        while (read < at) {
            if (text[read].isWhitespace()) addressed = false
            read++
            if (!addressed) addressed = addressMarks.any { text.startsWith(it, read - it.length) }
        }
        return addressed
    }
}

/** What a word with a link's address in it has. */
private val addressMarks = listOf("](", "]:", "://")

/** Whether [tex] is nothing but words, at least one of them longer than TeX's usual names. */
private fun isWords(tex: String): Boolean =
    tex.all { it in 'a'..'z' || it in 'A'..'Z' || it == ' ' } && tex.split(' ').any { it.length > 2 }

/**
 * Whether [tex] reads as what a command's usage puts in brackets, such as
 * `--output=FILE` or `<path>`: it has two dashes together, or a word longer than
 * TeX's usual names outside braces, and neither a superscript nor a command.
 * An equation in words, as `Profit = Revenue - Cost`, has space around its signs,
 * which an option's value is joined by.
 */
private fun isOption(tex: String): Boolean {
    if ('^' in tex || tex.zipWithNext().any { (c, next) -> c == '\\' && (next in 'a'..'z' || next in 'A'..'Z') }) return false
    if ("--" in tex) return true
    if (" = " in tex || " + " in tex) return false
    var depth = 0
    var letters = 0
    for (c in tex) {
        if (c == '{') depth++ else if (c == '}') depth--
        letters = if (depth <= 0 && c.isLetter()) letters + 1 else 0
        if (letters > 2) return true
    }
    return false
}

/** What a regular expression has and TeX doesn't. */
private val patterns = listOf("[^", ".*", ".+", "]+", "]*", "]?", ")+", ")*")

private fun String.runOf(c: Char, at: Int): Int {
    var end = at
    while (end < length && this[end] == c) end++
    return end - at
}

/** Where the run of exactly [run] backticks that closes a code span starts, from [from] on. */
private fun closingRun(text: String, from: Int, run: Int): Int? {
    var at = text.indexOf('`', from)
    while (at >= 0) {
        val length = text.runOf('`', at)
        if (length == run) return at
        at = text.indexOf('`', at + length)
    }
    return null
}

/** A code span's text: a space at both ends only sets a backtick apart from the marks. */
private fun codeIn(text: String): String =
    if (text.length > 1 && text.startsWith(' ') && text.endsWith(' ') && text.isNotBlank()) text.substring(1, text.length - 1) else text

/** The most of an answer looked through for the end of math, as the desktop has it. */
private const val LONGEST_MATH = 4096

/**
 * Display math that a line of a paragraph opened and left open. Until a later
 * line of the paragraph closes it, nothing says that it is math.
 */
internal class OpenMath private constructor(private val end: MathEnd, private val depth: Int, private val length: Int) {
    /** What a further line makes of it. */
    sealed interface Step {
        /** It goes on. */
        data class Open(val math: OpenMath) : Step
        /** The line closed it, so all its lines are math. */
        data object Closed : Step
        /** It was no math. */
        data object Not : Step
    }

    /** What [line] makes of it; one still [arriving] may yet have more to it. */
    fun line(line: String, arriving: Boolean): Step {
        if (arriving && line.isBlank()) return Step.Open(this)
        // Half of what closes it.
        val half = arriving && end == MathEnd.Dollars && line.endsWith('$') && !line.endsWith("$$")
        val text = line.trim().let { if (half) it.dropLast(1) else it }
        val length = length + line.length + 1
        if ((text.isEmpty() && !half) || text.startsWith('>') || fenceOf(text) != null || length > LONGEST_MATH) return Step.Not
        val tex = Tex(depth)
        val close = tex.read(text, 0, end)
        return when {
            !tex.valid -> Step.Not
            close == null -> Step.Open(OpenMath(end, tex.depth, length))
            !tex.balanced -> Step.Not
            end == MathEnd.Bracket && text.getOrNull(close + 2)?.let { it.isLetterOrDigit() || it == '(' || it == '[' } == true -> Step.Not
            else -> Step.Closed
        }
    }

    companion object {
        /** The math [line], a line of prose, leaves open: `$$` that starts it, or a `\[` that ends it. */
        fun of(line: String): OpenMath? {
            val text = line.trim()
            if (text.startsWith("$$") && text.getOrNull(2) != '$') {
                val tex = Tex()
                val inside = text.substring(2)
                return if (tex.read(inside, 0, MathEnd.Dollars) == null && tex.valid) OpenMath(MathEnd.Dollars, tex.depth, text.length) else null
            }
            if (!text.endsWith("\\[")) return null
            val at = text.length - 2
            val before = text.substring(0, at)
            val apart = isFree(text, at, Words(text)) && before.takeLastWhile { it == '\\' }.length % 2 == 0
            // A dollar sign or a backtick before it could pair with what is in it.
            return if (apart && '$' !in before && '`' !in before) OpenMath(MathEnd.Bracket, 0, text.length) else null
        }

        /** Whether [line] is display math in brackets and nothing else. */
        fun isWhole(line: String): Boolean {
            val text = line.trim()
            return text.startsWith("\\[") && text.endsWith("\\]") && bracketed(text, 0, lines = true, Words(text)) == text.length
        }
    }
}
