package dev.cagents.mobile.android

import dev.cagents.mobile.android.math.MathService
import dev.cagents.mobile.android.math.Typeset
import dev.cagents.mobile.android.math.typesetBy
import kotlinx.coroutines.runBlocking
import kotlin.test.Test
import kotlin.test.assertEquals

class TypesetterTest {
    private var now = 0L

    /** What a formula becomes whose first tries end the process after each of [ends], and how many it got. */
    private fun outcome(vararg ends: Long, reached: Boolean = true): Pair<Typeset, Int> = runBlocking {
        var tries = 0
        val typeset = typesetBy({ if (reached) Unit else null }, { now }) {
            now += ends.getOrElse(tries++) { return@typesetBy DRAWN }
            null
        }
        typeset to tries
    }

    @Test
    fun aFormulaWhoseProcessEndedGetsASecond() {
        assertEquals(DRAWN to 1, outcome())
        assertEquals(DRAWN to 2, outcome(5))
        assertEquals(Typeset.Failed to 2, outcome(5, 5))
    }

    @Test
    fun oneThatTookTooLongDoesNotKeepTheOthersWaitingTwice() {
        assertEquals(Typeset.Failed to 1, outcome(MathService.LONGEST_MS))
        assertEquals(Typeset.Failed to 2, outcome(5, MathService.LONGEST_MS))
    }

    @Test
    fun oneNoProcessCanBeReachedForIsAskedForAgainLater() {
        assertEquals(Typeset.Waiting to 0, outcome(reached = false))
    }

    private companion object {
        /** Any answer will do for a drawing, which only a phone can make. */
        val DRAWN: Typeset = Typeset.Waiting
    }
}
