package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.RemoteError
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.plus
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

private const val DESK = "desk"
private const val SAVED = "claude/system:a"
private const val MESSAGE = "Now round the totals."

/** A message to go on with a saved conversation, as its sheet closes, sends it, or finds the conversation open. */
@OptIn(ExperimentalCoroutinesApi::class)
class ResumeMessagesTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()

    private var minted = 0

    /** The key each message went out under. */
    private val keys = mutableListOf<String>()

    private fun refused(code: ErrorCode) = RequestFailed(RemoteError(code, "No."))

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    /** One life of the app, which ending it cancels. */
    private inner class App(private val test: TestScope) {
        private val scope = CoroutineScope(test.coroutineContext + Job()) + StandardTestDispatcher(test.testScheduler)
        private val drafts = Drafts(DraftStore(dir), test, known = { it == DESK }, writer = StandardTestDispatcher(test.testScheduler))
        val messages = ResumeMessages(drafts, scope, { "key ${++minted}" }) { DESK }

        fun sheet(conversation: String = SAVED) = messages.open(conversation).also { test.advanceUntilIdle() }

        fun type(text: String) {
            sheet().input = TextFieldValue(text)
            Snapshot.sendApplyNotifications()
            test.advanceUntilIdle()
        }

        /** Sends [message], which the computer takes or [failure] ends. */
        suspend fun send(failure: Exception? = null, message: String = MESSAGE) {
            runCatching {
                messages.send(SAVED, message) { key ->
                    keys += key
                    if (failure != null) throw failure
                }
            }
            Snapshot.sendApplyNotifications()
            test.advanceUntilIdle()
        }

        fun cancel() = scope.cancel()
    }

    private fun kept(session: String) = DraftStore(dir).load(DESK, session)

    @Test
    fun aMessageNotSentIsThereWhenItsSheetOpensAgain() = runTest {
        val app = App(this)
        app.sheet().input = TextFieldValue(MESSAGE)
        // Closed at once, before typing has paused.
        app.messages.close()
        advanceUntilIdle()
        assertEquals("", app.sheet("claude/system:b").text)
        assertEquals(MESSAGE, app.sheet().text)
        app.cancel()

        // Nor does the app being ended lose it.
        val next = App(this)
        assertEquals(MESSAGE, next.sheet().text)
        next.cancel()
    }

    @Test
    fun aMessageThatStartedAnAgentIsNotKept() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        app.send()
        // The computer hasn't listed the agent yet, so the sheet still shows.
        assertEquals("", app.sheet().text)
        app.messages.opened(SAVED, "session")
        advanceUntilIdle()
        assertNull(kept("session"))
        assertEquals("", app.sheet().text)
        app.cancel()
    }

    @Test
    fun aMessageNotSentGoesOnInTheSessionThatHasTheConversation() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        app.messages.opened(SAVED, "session")
        advanceUntilIdle()
        assertEquals(Draft(MESSAGE), kept("session"))
        assertEquals("", app.sheet().text)

        // It never takes the place of what is being written there.
        app.type("Something else")
        app.messages.opened(SAVED, "session")
        advanceUntilIdle()
        assertEquals(Draft(MESSAGE), kept("session"))
        assertTrue(app.messages.staysBehind(SAVED, "session"))
        assertEquals("Something else", app.sheet().text)
        app.cancel()
    }

    @Test
    fun aMessageThatMayHaveBeenSentIsNotOfferedToTheSessionAgain() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        app.send(ConnectionLost("Gone."))
        app.messages.opened(SAVED, "session")
        advanceUntilIdle()
        assertNull(kept("session"))
        assertEquals(MESSAGE, app.sheet().text)
        app.cancel()

        // Nor once the app was ended.
        val next = App(this)
        assertTrue(next.messages.staysBehind(SAVED, "session"))
        assertNull(kept("session"))
        assertTrue(next.sheet().mayBeSent)
        next.cancel()
    }

    @Test
    fun aMessageWhoseAnswerNeverCameGoesOutAgainUnderItsKeyAfterTheAppEnded() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        val going = launch { app.messages.send<Unit>(SAVED, MESSAGE) { key -> keys += key; awaitCancellation() } }
        advanceUntilIdle()
        // Ended as it waits: what is on the disk is all there is.
        going.cancel()
        app.cancel()

        val next = App(this)
        next.sheet()
        // A refusal now says nothing about the first try.
        next.send(refused(ErrorCode.Unavailable))
        next.send()
        assertEquals(listOf("key 1", "key 1", "key 1"), keys)
        assertEquals("", next.sheet().text)
        assertNull(kept("saved/$SAVED"))
        // The same words again, once that agent was closed, start another.
        next.type(MESSAGE)
        next.send()
        assertEquals("key 2", keys.last())
        next.cancel()
    }

    @Test
    fun aMessageThatWasRefusedOrFailedToStartIsAnotherStart() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        app.send(refused(ErrorCode.BadRequest))
        assertEquals(Draft(MESSAGE), kept("saved/$SAVED"))
        app.send(ConnectionLost("Gone."))
        app.send(refused(ErrorCode.StartFailed))
        assertEquals(Draft(MESSAGE), kept("saved/$SAVED"))
        app.send()
        assertEquals(listOf("key 1", "key 2", "key 2", "key 3"), keys)
        app.cancel()
    }

    @Test
    fun anotherMessageIsAnotherStart() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        app.send(ConnectionLost("Gone."))
        app.type("$MESSAGE And the tax.")
        assertFalse(app.sheet().mayBeSent)
        app.send(ConnectionLost("Gone."), "$MESSAGE And the tax.")
        assertEquals(listOf("key 1", "key 2"), keys)
        app.cancel()
    }
}
