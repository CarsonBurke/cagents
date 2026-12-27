package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.StewardState
import dev.cagents.mobile.protocol.Stewarding
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

@OptIn(ExperimentalCoroutinesApi::class)
class WorkStewardingTest {
    private val out = Stewarding(canMark = true)
    private val queued = Stewarding(StewardState.Queued, "Steward: Queued 1", listOf("“Nightly” takes it when its turn comes"), canRemove = true)
    private val asked = mutableListOf<Pair<Call, CompletableDeferred<Stewarding>>>()
    private val told = mutableListOf<String>()

    private fun TestScope.stewarding() = WorkStewarding(
        "item", backgroundScope,
        ask = { call -> CompletableDeferred<Stewarding>().also { asked += call to it }.await() },
        explain = { it.message.orEmpty() },
        tell = { told += it },
    )

    private fun TestScope.answer(said: Stewarding) {
        asked.last().second.complete(said)
        runCurrent()
    }

    @Test
    fun `marking says how it stands then and taking it off that it is gone`() = runTest {
        val steward = stewarding()
        steward.mark()
        steward.mark()
        runCurrent()
        assertEquals(listOf<Call>(Call.StewardWork("item")), asked.map { it.first })
        assertTrue(steward.changing)
        answer(queued)
        assertEquals(queued, steward.said)
        assertFalse(steward.changing)
        steward.remove()
        runCurrent()
        answer(out)
        assertEquals(out, steward.said)
        assertEquals(listOf("Steward: Queued 1", "Taken off the queue"), told)
    }

    @Test
    fun `a read begun before a change says nothing after it`() = runTest {
        val steward = stewarding()
        steward.read()
        runCurrent()
        val before = asked.last().second
        steward.mark()
        runCurrent()
        answer(queued)
        before.complete(out)
        runCurrent()
        assertEquals(queued, steward.said)
    }

    @Test
    fun `a change that failed is told and how it stands read again`() = runTest {
        val steward = stewarding()
        steward.mark()
        runCurrent()
        asked.last().second.completeExceptionally(ConnectionLost("Lost.", unsent = false))
        runCurrent()
        assertEquals(listOf("Lost."), told)
        assertEquals(Call.ReadStewarding("item"), asked.last().first)
        answer(queued)
        assertEquals(queued, steward.said)
        assertFalse(steward.changing)
    }
}
