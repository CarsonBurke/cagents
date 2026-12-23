package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.LimitWaits
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.LimitWait
import dev.cagents.mobile.protocol.LimitWaitChange
import dev.cagents.mobile.protocol.LimitWaitState
import dev.cagents.mobile.protocol.RemoteError
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.testTimeSource
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.minutes

/** Following a conversation that ran out of usage, and having it go on. */
@OptIn(ExperimentalCoroutinesApi::class) // runCurrent, advanceTimeBy, testTimeSource
class LimitWaitsTest {
    private var now: LimitWait? = LimitWait(LimitWaitState.Ended, ready = listOf("Home"))
    private var reads = 0
    private val decided = mutableListOf<Pair<LimitWaitChange, CompletableDeferred<LimitWait?>>>()

    private fun TestScope.waits() = LimitWaits(
        backgroundScope,
        ask = { now.also { reads++ } },
        decide = { change -> CompletableDeferred<LimitWait?>().also { decided += change to it }.await() },
        time = testTimeSource,
    )

    @Test
    fun aStartIsAskedForOnceHoweverOftenItIsPressed() = runTest {
        val waits = waits()
        waits.read()
        runCurrent()
        waits.change(LimitWaitChange.Start)
        waits.change(LimitWaitChange.Start)
        runCurrent()
        waits.change(LimitWaitChange.Stop)
        // Nor does looking meanwhile take back that it was pressed.
        waits.read()
        runCurrent()
        assertEquals(LimitWaitChange.Start, waits.state.value.changing)

        // The computer says it waits until the moment it goes on.
        now = LimitWait(LimitWaitState.Waiting)
        decided.single().second.complete(now)
        runCurrent()
        assertTrue(waits.state.value.starting)
        waits.change(LimitWaitChange.Start)
        waits.read()
        runCurrent()
        assertTrue(waits.state.value.starting)
        assertEquals(1, decided.size)

        // Still waiting later, it didn't go on, and can be tried again.
        advanceTimeBy(1.minutes)
        waits.read()
        runCurrent()
        assertFalse(waits.state.value.starting)
    }

    @Test
    fun aLostAnswerIsShownAsUnknownAndNeverRepeated() = runTest {
        for (lost in listOf(ConnectionLost("gone"), RequestFailed(RemoteError(ErrorCode.OutcomeUnknown, "lost")))) {
            decided.clear()
            now = LimitWait(LimitWaitState.Ended, ready = listOf("Home"))
            val waits = waits()
            waits.read()
            runCurrent()
            val before = reads
            waits.change(LimitWaitChange.Start)
            runCurrent()
            decided.single().second.completeExceptionally(lost)
            runCurrent()
            assertTrue(waits.state.value.unsure)
            assertNull(waits.state.value.changing)
            assertEquals(before + 1, reads, "it looks at what became of it")
            assertEquals(1, decided.size)

            // It did go on.
            now = null
            waits.read()
            runCurrent()
            assertFalse(waits.state.value.unsure)
            assertNull(waits.state.value.wait)
        }
    }

    @Test
    fun aRefusalOrAnUnsentStartWasNotCarriedOut() = runTest {
        for (failure in listOf(ConnectionLost("offline", unsent = true), RequestFailed(RemoteError(ErrorCode.Unavailable, "Not now.")))) {
            decided.clear()
            val waits = waits()
            waits.read()
            runCurrent()
            waits.change(LimitWaitChange.Start)
            runCurrent()
            decided.single().second.completeExceptionally(failure)
            runCurrent()
            assertFalse(waits.state.value.unsure)
            assertIs<Exception>(waits.state.value.refused)
            assertEquals(now, waits.state.value.wait)
        }
    }
}
