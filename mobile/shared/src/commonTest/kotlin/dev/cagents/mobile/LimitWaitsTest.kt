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
    private var now: LimitWait? = LimitWait(LimitWaitState.Ended)
    private var reads = 0
    private var offline = false
    private val decided = mutableListOf<Pair<LimitWaitChange, CompletableDeferred<LimitWait?>>>()

    private fun TestScope.waits() = LimitWaits(
        backgroundScope,
        ask = { if (offline) throw ConnectionLost("offline", unsent = true) else now.also { reads++ } },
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
            now = LimitWait(LimitWaitState.Ended)
            val waits = waits()
            waits.read()
            runCurrent()
            val before = reads
            waits.change(LimitWaitChange.Start)
            runCurrent()
            decided.single().second.completeExceptionally(lost)
            runCurrent()
            assertEquals(LimitWaitChange.Start, waits.state.value.unsure)
            assertNull(waits.state.value.changing)
            assertEquals(before + 1, reads, "it looks at what became of it")
            assertEquals(1, decided.size)

            // It did go on.
            now = null
            waits.read()
            runCurrent()
            assertNull(waits.state.value.unsure)
            assertNull(waits.state.value.wait)
        }
    }

    /** Lost on the way back, a change was made as well as not: only looking again tells. */
    @Test
    fun aLostChangeIsUnknownUntilTheComputerSaysHowItStands() = runTest {
        val waits = waits()
        now = LimitWait(LimitWaitState.Waiting)
        waits.read()
        runCurrent()
        waits.change(LimitWaitChange.Stop)
        runCurrent()
        // The computer took it, and the connection went with its answer.
        now = LimitWait(LimitWaitState.Ended)
        offline = true
        decided.single().second.completeExceptionally(ConnectionLost("gone"))
        runCurrent()
        assertEquals(LimitWaitChange.Stop, waits.state.value.unsure)
        assertNull(waits.state.value.refused, "it wasn't refused")
        assertEquals(LimitWaitState.Waiting, waits.state.value.wait?.state)

        offline = false
        waits.read()
        runCurrent()
        assertNull(waits.state.value.unsure)
        assertEquals(LimitWaitState.Ended, waits.state.value.wait?.state)
        assertEquals(1, decided.size, "nor is it asked for again")
    }

    @Test
    fun beingOfflineIsNoLongerSaidOnceTheComputerAnswers() = runTest {
        val waits = waits()
        waits.read()
        runCurrent()
        offline = true
        waits.change(LimitWaitChange.Again)
        runCurrent()
        decided.single().second.completeExceptionally(ConnectionLost("offline", unsent = true))
        runCurrent()
        assertIs<ConnectionLost>(waits.state.value.refused)
        assertNull(waits.state.value.unsure)
        offline = false
        waits.read()
        runCurrent()
        assertNull(waits.state.value.refused)
    }

    @Test
    fun aRefusalIsSaidUntilItNoLongerHolds() = runTest {
        fun refuse(waits: LimitWaits, found: LimitWait) {
            decided.clear()
            now = LimitWait(LimitWaitState.Ended)
            waits.read()
            runCurrent()
            waits.change(LimitWaitChange.Again)
            runCurrent()
            // How it goes on had changed before it was asked, which is why it was refused.
            now = found
            decided.single().second.completeExceptionally(RequestFailed(RemoteError(ErrorCode.Unavailable, "Not now.")))
            runCurrent()
            assertEquals(found, waits.state.value.wait)
            assertIs<RequestFailed>(waits.state.value.refused)
        }

        val changed = waits()
        refuse(changed, LimitWait(LimitWaitState.Overdue))
        changed.read()
        runCurrent()
        assertIs<RequestFailed>(changed.state.value.refused, "nothing changed yet")
        now = LimitWait(LimitWaitState.Waiting)
        changed.read()
        runCurrent()
        assertNull(changed.state.value.refused)

        val old = waits()
        refuse(old, LimitWait(LimitWaitState.Ended))
        advanceTimeBy(1.minutes)
        old.read()
        runCurrent()
        assertNull(old.state.value.refused)
    }

    @Test
    fun aRefusalOrAnUnsentStartWasNotCarriedOut() = runTest {
        for (failure in listOf(ConnectionLost("offline", unsent = true), RequestFailed(RemoteError(ErrorCode.Unavailable, "Not now.")))) {
            decided.clear()
            offline = false
            val waits = waits()
            waits.read()
            runCurrent()
            waits.change(LimitWaitChange.Start)
            runCurrent()
            offline = failure is ConnectionLost
            decided.single().second.completeExceptionally(failure)
            runCurrent()
            assertNull(waits.state.value.unsure)
            assertIs<Exception>(waits.state.value.refused)
            assertEquals(now, waits.state.value.wait)
        }
    }
}
