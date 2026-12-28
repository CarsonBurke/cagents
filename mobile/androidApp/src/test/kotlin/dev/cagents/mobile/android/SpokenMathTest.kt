package dev.cagents.mobile.android

import dev.cagents.mobile.android.math.isTypesettable
import dev.cagents.mobile.android.ui.inlineRuns
import dev.cagents.mobile.android.ui.spoken
import dev.cagents.mobile.android.ui.spokenMath
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class SpokenMathTest {
    @Test
    fun aFormulaIsSaidInWords() {
        for ((tex, words) in listOf(
            "E = mc^2" to "E = m c squared",
            "\\frac{a+1}{2}" to "a + 1 over 2",
            "\\sqrt{x_i} \\leq \\alpha" to "square root of x sub i less than or equal to alpha",
            "\\sqrt[3]{x}" to "root 3 of x",
            "x^{n-1} \\cdot 3.14" to "x to the n minus 1 times 3.14",
            "x^\\frac{1}{2}" to "x to the 1 over 2",
            "\\text{loss} = -\\log p" to "loss = minus log p",
            "\\left( A^\\top \\right)" to "( A transpose )",
            "\\begin{aligned} a &= b \\\\ c &= d \\end{aligned}" to "a = b , c = d",
        )) {
            assertEquals(words, spokenMath(tex), tex)
        }
        assertEquals("So x squared holds in f()", spoken(inlineRuns("So \$x^2\$ holds in `f()`")))
    }

    @Test
    fun unfinishedTexIsSaidAsFarAsItGoes() {
        for (tex in listOf("", "\\", "\\frac", "\\frac{a", "x^", "x_{", "\\sqrt[", "\\text{ab", "\\begin", "}}")) spokenMath(tex)
        assertEquals("a", spokenMath("{a"))
    }

    @Test
    fun whatCouldRunAwayIsNotTypeset() {
        assertTrue(isTypesettable("\\frac{a}{b}"))
        assertFalse(isTypesettable("x".repeat(5000)))
        assertFalse(isTypesettable("\\def\\a{\\a\\a}\\a"))
        assertFalse(isTypesettable("\\newcommand{\\a}{\\a}\\a"))
    }
}
