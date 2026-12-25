package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.coroutines.CompletableDeferred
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
import kotlin.test.assertNotNull

private const val DESK = "desk"
private const val S = "session"

/** A chat's message box as its message goes, with the phone's drafts beneath it. */
@OptIn(ExperimentalCoroutinesApi::class)
class ChatDraftTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private val outgoing = OutgoingMessages()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    private inner class Screen(private val test: TestScope, drafts: Drafts) {
        private val scope = CoroutineScope(test.coroutineContext + Job()) + StandardTestDispatcher(test.testScheduler)
        val draft = ChatDraft(outgoing, drafts, DESK, S, scope)

        init {
            test.advanceUntilIdle()
        }

        fun type(text: String) {
            draft.input = TextFieldValue(text)
            settle()
        }

        fun settle() {
            Snapshot.sendApplyNotifications()
            test.advanceUntilIdle()
        }

        fun close() {
            draft.close()
            scope.cancel()
            test.advanceUntilIdle()
        }
    }

    private fun TestScope.drafts() =
        Drafts(DraftStore(dir), this, known = { it == DESK }, writer = StandardTestDispatcher(testScheduler))

    private fun kept() = DraftStore(dir).load(DESK, S)

    /** Sends from one screen, and writes on in another opened since; what that shows once sending is over. */
    private fun TestScope.reopenedMeanwhile(delivered: Boolean): String {
        val drafts = drafts()
        val first = Screen(this, drafts)
        first.type("Look at the log")
        val sent = assertNotNull(first.draft.begin(null))
        assertEquals("", first.draft.text)
        first.close()

        val second = Screen(this, drafts)
        assertEquals("", second.draft.text)
        second.type("And the tests")
        assertEquals(Draft("Look at the log\n\nAnd the tests"), kept())

        first.draft.ended(sent, delivered)
        second.settle()
        val shown = second.draft.text
        assertEquals(Draft(shown), kept())
        second.close()
        return shown
    }

    @Test
    fun aMessageThatFailsOnceItsChatWasReopenedComesBackAheadOfWhatWasWrittenSince() = runTest {
        assertEquals("Look at the log\n\nAnd the tests", reopenedMeanwhile(delivered = false))
    }

    @Test
    fun aMessageDeliveredOnceItsChatWasReopenedLeavesWhatWasWrittenSince() = runTest {
        assertEquals("And the tests", reopenedMeanwhile(delivered = true))
    }

    @Test
    fun twoScreensOfOneChatWriteOneDraft() = runTest {
        val drafts = drafts()
        val screens = CoroutineScope(coroutineContext + Job())
        val open = OpenChatDrafts(screens) { computer, session, scope -> ChatDraft(outgoing, drafts, computer, session, scope) }
        val settle = {
            Snapshot.sendApplyNotifications()
            advanceUntilIdle()
        }
        val chat = open.open(DESK, S)
        settle()
        val sheet = open.open(DESK, S)
        sheet.input = TextFieldValue("Half a comment")
        settle()
        open.close(DESK, S)
        settle()
        assertEquals("Half a comment", chat.text)
        chat.input = TextFieldValue("Half a comment, and the rest")

        // Dismissed while a photo is read, the last screen leaves it in the draft.
        val photo = ImageAttachment("photo.png", "photo")
        val ready = CompletableDeferred<ImageAttachment>()
        chat.attached.addPhotos(listOf(photo), limit = 1, done = {}) { ready.await() }
        settle()
        open.close(DESK, S)
        settle()
        assertEquals(Draft("Half a comment, and the rest"), kept())
        ready.complete(photo)
        settle()
        // It became ready in the settling, which is heard of next.
        settle()
        assertEquals("Half a comment, and the rest", kept()?.text)
        assertEquals(listOf(photo), kept()?.images)

        // Opened again, it is read back rather than the one closed.
        val again = open.open(DESK, S)
        settle()
        assertEquals("Half a comment, and the rest", again.text)
        screens.cancel()
    }

    @Test
    fun aPhotoThatCameBackIsNotReplacedByTheOneBeingMadeReady() = runTest {
        val sent = ImageAttachment("sent.png", "sent")
        val next = ImageAttachment("next.png", "next")
        val attached = Attachments(drafts(), this) { true }
        val ready = CompletableDeferred<ImageAttachment>()
        attached.addPhotos(listOf(next), limit = 1, done = {}) { ready.await() }
        advanceUntilIdle()
        attached.replace(Draft(images = listOf(sent)))
        ready.complete(next)
        advanceUntilIdle()
        assertEquals(listOf(sent, next), attached.images)

        // Picked with nothing on its way back, one takes the place of what is there.
        attached.addPhotos(listOf(next), limit = 1, done = {}) { it }
        advanceUntilIdle()
        assertEquals(listOf(next), attached.images)
    }
}
