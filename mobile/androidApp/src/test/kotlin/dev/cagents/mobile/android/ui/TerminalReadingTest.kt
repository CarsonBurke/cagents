package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.TerminalHistory
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** What is asked for, and what shows, as a person reads up a terminal and comes back. */
class TerminalReadingTest {
    private class Asked(val above: String?, val read: (TerminalHistory) -> Unit, val refused: (String, Boolean) -> Unit)

    private val asked = mutableListOf<Asked>()
    private val reading = TerminalReading { above, read, refused -> asked += Asked(above, read, refused) }

    private fun page(line: String, above: String?) = TerminalHistory(80, listOf(line), above)

    @Test
    fun readsUpAPageAtATimeUntilThereIsNoMore() {
        reading.up()
        reading.up()
        assertEquals(listOf(null), asked.map { it.above })
        assertFalse(reading.paused)
        asked[0].read(page("screen", above = "screen"))
        assertTrue(reading.paused)

        reading.up()
        asked[1].read(page("first", above = null))
        assertEquals(listOf("screen", "first"), reading.pages.map { it.lines.single() })
        reading.up()
        assertEquals(listOf(null, "screen"), asked.map { it.above })
    }

    @Test
    fun aPageStillOnItsWayDoesNotLeaveTheLatest() {
        reading.up()
        reading.latest()
        asked[0].read(page("late", above = "late"))
        assertFalse(reading.paused)
        assertFalse(reading.loading)

        reading.up()
        assertEquals(listOf<String?>(null, null), asked.map { it.above })
    }

    @Test
    fun aPageThatFailedCanBeAskedForAgain() {
        reading.up()
        asked[0].refused("Not now.", false)
        assertEquals("Not now.", reading.failure)
        // Nothing was read yet, so trying again starts over.
        reading.up()
        assertNull(reading.failure)
        asked[1].read(page("screen", above = "screen"))

        reading.up()
        asked[2].refused("It was interrupted.", false)
        assertEquals(listOf("screen"), reading.pages.map { it.lines.single() })
        reading.up()
        assertNull(reading.failure)
        assertEquals("screen", asked[3].above)
        asked[3].refused("It changed.", false)
        reading.followed()
        assertNull(reading.failure)
        reading.up()
        assertEquals("screen", asked[4].above)
        asked[4].refused("It is gone.", true)
        // Asking again couldn't work, so only going back is left.
        assertFalse(reading.more)
        reading.followed()
        assertEquals("It is gone.", reading.failure)
        reading.up()
        assertEquals(5, asked.size)
        reading.latest()
        assertNull(reading.failure)
    }

    @Test
    fun itsRowsAreReadOutAFewAtATimeFromTheNewest() {
        reading.up()
        asked[0].read(TerminalHistory(80, (31..75).map { "$it" }, above = "31"))
        reading.up()
        asked[1].read(TerminalHistory(80, (1..30).map { "$it" }))
        assertEquals(listOf(56, 36, 31, 11, 1), reading.blocks.map { it.lineSequence().first().toInt() })
        assertEquals((1..75).map { "$it" }, reading.blocks.asReversed().flatMap { it.lines() })
    }
}
