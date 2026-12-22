package dev.cagents.mobile

import dev.cagents.mobile.client.AnswerLost
import dev.cagents.mobile.client.AnswerTurns
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.answerFailure
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

@OptIn(ExperimentalCoroutinesApi::class)
class AnswerTurnsTest {
    @Test
    fun oneMessageTellsOfEveryAnswerLostWithTheConnection() = runTest {
        val turns = AnswerTurns()
        val connection = CompletableDeferred<Unit>()
        val sent = mutableListOf<String>()
        val first = async {
            assertFailsWith<AnswerLost> {
                turns.take {
                    sent += "first"
                    connection.await()
                }
            }
        }
        val behind = listOf("second", "third").map { name -> async { turns.take { sent += name } } }
        runCurrent()
        connection.completeExceptionally(ConnectionLost("gone"))

        val lost = first.await()
        assertEquals(2, lost.dropped)
        behind.forEach { assertFalse(it.await()) }
        assertEquals(listOf("first"), sent)
        val told = answerFailure(lost, "desk")
        assertTrue("may have been given" in told && "The other 2 you tapped weren't." in told, told)

        // One tapped since is on whatever connection there is now.
        assertTrue(turns.take { sent += "later" })
    }

    @Test
    fun aRefusedAnswerLeavesTheOnesBehindIt() = runTest {
        val turns = AnswerTurns()
        val refusal = CompletableDeferred<Unit>()
        val first = async { assertFailsWith<IllegalStateException> { turns.take { refusal.await() } } }
        val second = async { turns.take {} }
        runCurrent()
        refusal.completeExceptionally(IllegalStateException("Already answered."))
        first.await()
        assertTrue(second.await())
    }

    @Test
    fun oneThatStoppedWaitingIsNotCounted() = runTest {
        val turns = AnswerTurns()
        val connection = CompletableDeferred<Unit>()
        val first = async { assertFailsWith<AnswerLost> { turns.take { connection.await() } } }
        val behind = launch { turns.take {} }
        runCurrent()
        behind.cancel()
        runCurrent()
        connection.completeExceptionally(ConnectionLost("gone"))
        val lost = first.await()
        assertEquals(0, lost.dropped)
        assertTrue(answerFailure(lost, "desk").endsWith("so it may have been given."))
    }
}
