package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancel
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
    private val moves = mutableMapOf<String, String>()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    private fun TestScope.settle() {
        Snapshot.sendApplyNotifications()
        advanceUntilIdle()
    }

    /** Runs [test] with a scope that lasts as long as the app. */
    private fun withApp(test: suspend TestScope.(CoroutineScope) -> Unit) = runTest {
        val app = CoroutineScope(coroutineContext + Job())
        test(app)
        app.cancel()
    }

    private fun TestScope.drafts(app: CoroutineScope): OpenChatDrafts {
        val kept = Drafts(DraftStore(dir), app, known = { it == DESK }, writer = StandardTestDispatcher(testScheduler))
        return OpenChatDrafts(app) { computer, session, scope -> ChatDraft(OutgoingMessages(), kept, computer, session, scope) }
    }

    private fun kept() = DraftStore(dir).load(DESK, S)?.text

    @Test
    fun itGoesToAnEmptyMessageBoxAlsoWhenNoScreenShowsIt() = withApp { app ->
        val left = LeftAnswers(app, drafts(app), { DESK }, { moves[it] ?: it }) { said += it }
        left.leave(S, LeftAnswer("Not before Monday"), boxShows = true)
        settle()
        assertEquals("Not before Monday", kept())
        assertEquals(listOf("The question you were answering is no longer open. What you typed is here."), said)
        assertEquals(emptyMap(), left.waiting.value)
    }

    @Test
    fun itWaitsBesideAMessageBeingWrittenUntilItIsAdded() = withApp { app ->
        val drafts = drafts(app)
        val left = LeftAnswers(app, drafts, { DESK }, { moves[it] ?: it }) { said += it }
        val box = drafts.open(DESK, S)
        settle()
        box.input = TextFieldValue("Look at the log")
        left.leave(S, LeftAnswer("Not before Monday"), boxShows = true)
        left.leave(S, LeftAnswer("In the header"), boxShows = true)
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
    fun itFollowsAChatToItsNewId() = withApp { app ->
        val drafts = drafts(app)
        val left = LeftAnswers(app, drafts, { DESK }, { moves[it] ?: it }) { said += it }
        drafts.open(DESK, "old").also { settle(); it.input = TextFieldValue("A draft") }
        left.leave("old", LeftAnswer("Not before Monday"), boxShows = true)
        settle()
        left.moved("old", S)
        assertEquals(mapOf(S to LeftAnswer("Not before Monday")), left.waiting.value)
    }

    @Test
    fun itIsLeftWithTheIdAChatGoesByOnceItsDraftIsThere() = withApp { app ->
        val left = LeftAnswers(app, drafts(app), { DESK }, { moves[it] ?: it }) { said += it }
        left.leave("old", LeftAnswer("Not before Monday"), boxShows = true)
        moves["old"] = S
        settle()
        assertEquals("Not before Monday", kept())
    }

    @Test
    fun awayFromTheMessageBoxItSaysWhereItIs() = withApp { app ->
        val drafts = drafts(app)
        val left = LeftAnswers(app, drafts, { DESK }, { it }) { said += it }
        drafts.open(DESK, S).also { settle(); it.input = TextFieldValue("Look at the log") }
        left.leave(S, LeftAnswer("Not before Monday", inDoubt = true), boxShows = false)
        settle()
        val note = "The question you answered is no longer open, and your answer may have reached the agent. What you typed is kept with its chat."
        assertEquals(listOf(note), said)
        // What may have been sent stays so with more beside it.
        left.leave(S, LeftAnswer("In the header"), boxShows = true)
        settle()
        assertEquals(LeftAnswer("Not before Monday\n\nIn the header", inDoubt = true), left.waiting.value[S])
        assertEquals(1, said.size)
    }
}
