package dev.cagents.mobile.android.ui

import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class ProseTest {
    @Test
    fun aWideFormulaGetsRoomInAScrollingTable() {
        val scale = formulaScale(width = 40f, room = 14f, canScroll = true)
        assertEquals(0.75f, scale)
        val formula = (40 * scale).toInt()
        assertContentEquals(intArrayOf(30, 4), fitColumns(intArrayOf(formula, 10), intArrayOf(formula, 4), 24))
        assertEquals(0.35f, formulaScale(width = 40f, room = 14f, canScroll = false))
    }

    @Test
    fun aWideFormulaCanShareARowWithAVeryTallCell() {
        val formula = cellConstraints(width = 10_400, height = 70_000)
        assertEquals(10_400, formula.minWidth)
        assertEquals(10_400, formula.maxWidth)
        assertTrue(formula.maxHeight in 1..70_000)
        val neighbor = cellConstraints(width = 120, height = 70_000)
        assertEquals(70_000, neighbor.minHeight)
        assertEquals(70_000, neighbor.maxHeight)
    }

    @Test
    fun aFormulaThatFitsKeepsItsSizeOrShrinksJustEnough() {
        assertEquals(1f, formulaScale(width = 6f, room = 14f, canScroll = true))
        assertEquals(0.875f, formulaScale(width = 16f, room = 14f, canScroll = true))
    }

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
