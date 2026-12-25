package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals

private const val DESK = "desk"
private const val S = "session"

/** Where what was typed towards a question goes once the question is gone. */
@OptIn(ExperimentalCoroutinesApi::class)
class LeftAnswersTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private val said = mutableListOf<String>()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    private fun TestScope.settle() {
        Snapshot.sendApplyNotifications()
        advanceUntilIdle()
    }

    private fun TestScope.drafts(): OpenChatDrafts {
        val kept = Drafts(DraftStore(dir), backgroundScope, known = { it == DESK }, writer = StandardTestDispatcher(testScheduler))
        return OpenChatDrafts(backgroundScope) { computer, session, scope -> ChatDraft(OutgoingMessages(), kept, computer, session, scope) }
    }

    private fun kept() = DraftStore(dir).load(DESK, S)?.text

    @Test
    fun itGoesToAnEmptyMessageBoxAlsoWhenNoScreenShowsIt() = runTest {
        val left = LeftAnswers(backgroundScope, drafts(), { DESK }) { said += it }
        left.leave(S, "Not before Monday")
        settle()
        assertEquals("Not before Monday", kept())
        assertEquals(listOf(LEFT_ANSWER_IN_BOX), said)
        assertEquals(emptyMap(), left.waiting.value)
    }

    @Test
    fun itWaitsBesideAMessageBeingWrittenUntilItIsAdded() = runTest {
        val drafts = drafts()
        val left = LeftAnswers(backgroundScope, drafts, { DESK }) { said += it }
        val box = drafts.open(DESK, S)
        settle()
        box.input = TextFieldValue("Look at the log")
        left.leave(S, "Not before Monday")
        left.leave(S, "In the header")
        settle()
        assertEquals("Look at the log", box.text)
        assertEquals(emptyList(), said)
        left.bringBack(S)
        settle()
        assertEquals("Look at the log\n\nNot before Monday\n\nIn the header", box.text)
        assertEquals(box.text, kept())
        assertEquals(emptyMap(), left.waiting.value)
    }

    @Test
    fun itFollowsAChatToItsNewId() = runTest {
        val drafts = drafts()
        val left = LeftAnswers(backgroundScope, drafts, { DESK }) { said += it }
        drafts.open(DESK, "old").also { settle(); it.input = TextFieldValue("A draft") }
        left.leave("old", "Not before Monday")
        settle()
        left.moved("old", S)
        assertEquals(mapOf(S to "Not before Monday"), left.waiting.value)
    }
}
