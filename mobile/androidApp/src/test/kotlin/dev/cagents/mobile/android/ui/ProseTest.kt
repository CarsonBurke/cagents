package dev.cagents.mobile.android.ui

import kotlin.test.Test
import kotlin.test.assertEquals

class ProseTest {
    @Test
    fun whatClosesAFormulaStaysWithIt() {
        assertEquals(",", closingPunctuation(", so dividing by"))
        assertEquals(").", closingPunctuation(")."))
        assertEquals("。", closingPunctuation("。所以"))
        assertEquals("", closingPunctuation(" , then"))
        assertEquals("", closingPunctuation("-norm"))
        assertEquals("", closingPunctuation("(see below)"))
    }

    @Test
    fun aWordIsNotSplit() {
        assertEquals("", closingPunctuation("'s value"))
        assertEquals("", closingPunctuation("’s value"))
        assertEquals(",'", closingPunctuation(",' it says"))
    }
}
