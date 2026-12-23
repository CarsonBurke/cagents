package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.ResumeKey
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.RemoteError
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFails

/** Which key each message to go on with a conversation is sent under. */
class ResumeKeyTest {
    private var minted = 0
    private val keys = ResumeKey { "key ${++minted}" }
    private val sent = mutableListOf<String>()

    private suspend fun send(conversation: String = "a", prompt: String = "go on", failure: Exception? = null) {
        val send: suspend () -> Unit = {
            keys.under(conversation, prompt) { key ->
                sent += key
                failure?.let { throw it }
            }
        }
        if (failure == null) send() else assertFails { send() }
    }

    private fun refused(code: ErrorCode) = RequestFailed(RemoteError(code, "No."))

    @Test
    fun aMessageWhoseAnswerWasLostKeepsItsKeyUntilAnAgentStarted() = runTest {
        send(failure = ConnectionLost("Gone."))
        send(failure = refused(ErrorCode.Unavailable))
        send()
        // The same words again, once that agent was closed, start another.
        send()
        assertEquals(listOf("key 1", "key 1", "key 1", "key 2"), sent)
    }

    @Test
    fun aStartThatFailedIsTriedAgainUnderANewKey() = runTest {
        send(failure = refused(ErrorCode.StartFailed))
        send()
        assertEquals(listOf("key 1", "key 2"), sent)
    }

    @Test
    fun anotherMessageOrConversationIsAnotherStart() = runTest {
        send(failure = ConnectionLost("Gone."))
        send(prompt = "go on, but slower", failure = ConnectionLost("Gone."))
        send(conversation = "b", prompt = "go on, but slower")
        assertEquals(listOf("key 1", "key 2", "key 3"), sent)
    }
}
