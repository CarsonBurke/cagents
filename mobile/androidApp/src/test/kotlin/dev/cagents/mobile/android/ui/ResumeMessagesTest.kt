package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancel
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
import kotlin.test.assertNull

private const val DESK = "desk"
private const val SAVED = "claude/system:a"
private const val MESSAGE = "Now round the totals."

/** A message to go on with a saved conversation, as its sheet closes, sends it, or finds the conversation open. */
@OptIn(ExperimentalCoroutinesApi::class)
class ResumeMessagesTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    /** One life of the app, which ending it cancels. */
    private inner class App(private val test: TestScope) {
        private val scope = CoroutineScope(test.coroutineContext + Job()) + StandardTestDispatcher(test.testScheduler)
        private val drafts = Drafts(DraftStore(dir), test, current = { DESK }, writer = StandardTestDispatcher(test.testScheduler))
        val messages = ResumeMessages(drafts, scope) { DESK }

        fun sheet(conversation: String = SAVED) = messages.open(conversation).also { test.advanceUntilIdle() }

        fun type(text: String) {
            sheet().input = TextFieldValue(text)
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
        app.messages.delivered(DESK, SAVED, MESSAGE)
        Snapshot.sendApplyNotifications()
        advanceUntilIdle()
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
        assertEquals("Something else", app.sheet().text)
        app.cancel()
    }

    @Test
    fun aMessageThatMayHaveBeenSentIsNotOfferedToTheSessionAgain() = runTest {
        val app = App(this)
        app.type(MESSAGE)
        app.messages.unsure(SAVED, MESSAGE)
        app.messages.opened(SAVED, "session")
        advanceUntilIdle()
        assertNull(kept("session"))
        assertEquals(MESSAGE, app.sheet().text)
        app.cancel()
    }
}
