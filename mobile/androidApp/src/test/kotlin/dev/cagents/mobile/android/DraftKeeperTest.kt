package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.time.Duration.Companion.milliseconds

private const val DESK = "desk"
private const val LAPTOP = "laptop"
private const val S = "session"

/** The draft's life on one screen and the next, as sends, leaving and a change of computer race each other. */
@OptIn(ExperimentalCoroutinesApi::class)
class DraftKeeperTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private var computer = DESK

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    private fun TestScope.drafts() =
        Drafts(DraftStore(dir), this, known = { it == computer }, writer = StandardTestDispatcher(testScheduler))

    private fun TestScope.screen(drafts: Drafts, on: String = DESK) = DraftKeeper(drafts, on, S, this, listening = backgroundScope)

    private fun kept(on: String = DESK) = DraftStore(dir).load(on, S)

    @Test
    fun aDraftIsWrittenOnceTypingPauses() = runTest {
        val screen = screen(drafts())
        screen.restore()
        screen.edited(Draft("h"))
        screen.edited(Draft("hello"))
        advanceTimeBy(399.milliseconds)
        assertNull(kept())
        advanceUntilIdle()
        assertEquals(Draft("hello"), kept())
    }

    @Test
    fun aMessageDeliveredAfterItsChatMovedIsNoDraftThereEither() = runTest {
        val drafts = drafts()
        val screen = screen(drafts)
        screen.restore()
        screen.keep(Draft("hello"))
        drafts.move(DESK, S, "next")
        advanceUntilIdle()
        assertNull(kept())
        assertEquals(Draft("hello"), DraftStore(dir).load(DESK, "next"))
        screen.delivered(Draft("hello"))
        advanceUntilIdle()
        assertNull(DraftStore(dir).load(DESK, "next"))
    }

    @Test
    fun nothingIsWrittenBeforeTheKeptDraftIsRead() = runTest {
        val drafts = drafts()
        screen(drafts).apply { restore(); keep(Draft("from before")) }
        advanceUntilIdle()
        val next = screen(drafts)
        next.keep(Draft(""))
        advanceUntilIdle()
        assertEquals(Draft("from before"), kept())
    }

    @Test
    fun aSentMessageWrittenAsItWentIsForgottenOnceDelivered() = runTest {
        val screen = screen(drafts())
        screen.restore()
        // Sent within the pause, and the screen left while it is on its way:
        // both the pause's write and the leaving one hold the sent text.
        screen.edited(Draft("hello"))
        advanceTimeBy(500.milliseconds)
        screen.keep(Draft("hello"))
        advanceUntilIdle()
        assertEquals(Draft("hello"), kept())
        screen.delivered(Draft("hello"))
        advanceUntilIdle()
        assertNull(kept())
    }

    @Test
    fun aSendLostOnTheWayKeepsTheDraft() = runTest {
        val screen = screen(drafts())
        screen.restore()
        screen.keep(Draft("hello"))
        // Never delivered: the send failed, or Android ended the app first.
        advanceUntilIdle()
        assertEquals(Draft("hello"), kept())
    }

    @Test
    fun aDeliveryAfterItsScreenWentLeavesTheNextScreensDraft() = runTest {
        val drafts = drafts()
        val first = screen(drafts)
        first.restore()
        first.keep(Draft("hello"))
        advanceUntilIdle()

        val second = screen(drafts)
        assertEquals(Draft("hello"), second.restore())
        second.keep(Draft("hello again"))
        first.delivered(Draft("hello"))
        advanceUntilIdle()
        assertEquals(Draft("hello again"), kept())
    }

    @Test
    fun theScreenClearsItsDraftOnceDeliveredWithoutWritingItAgain() = runTest {
        val screen = screen(drafts())
        screen.restore()
        screen.keep(Draft("hello"))
        screen.delivered(Draft("hello"))
        screen.edited(Draft())
        advanceUntilIdle()
        assertNull(kept())
        screen.keep(Draft("next"))
        advanceUntilIdle()
        assertEquals(Draft("next"), kept())
    }

    @Test
    fun aScreenStillOpenForARemovedComputerWritesNothingBack() = runTest {
        val drafts = drafts()
        val screen = screen(drafts)
        screen.restore()
        screen.keep(Draft("for the desk"))
        advanceUntilIdle()

        computer = LAPTOP
        drafts.forgetAll(DESK)
        screen.edited(Draft("for the desk, more"))
        screen.keep(Draft("for the desk, still more"))
        advanceUntilIdle()
        assertNull(kept(DESK))
        assertNull(kept(LAPTOP))
    }

    @Test
    fun aDraftReopenedWhileItsSendIsOnTheWayIsLetGoOnDelivery() = runTest {
        val drafts = drafts()
        val first = screen(drafts)
        first.restore()
        // Sent, and the screen left before the computer answered.
        first.keep(Draft("hello"))
        advanceUntilIdle()
        val second = screen(drafts)
        assertEquals(Draft("hello"), second.restore())
        runCurrent()

        first.delivered(Draft("hello"))
        // Deliveries are heard in the background, which advanceUntilIdle doesn't wait for.
        runCurrent()
        advanceUntilIdle()
        assertNull(kept())
        // What the screen shows once it lets the sent text go is nothing to write.
        second.keep(Draft())
        advanceUntilIdle()
        assertNull(kept())
    }

    @Test
    fun aDraftDeliveredAsItIsReadBackIsNotShown() = runTest {
        val drafts = drafts()
        val first = screen(drafts)
        first.restore()
        first.keep(Draft("hello"))
        advanceUntilIdle()

        // The next screen's read is already on its way when delivery forgets the draft.
        val second = screen(drafts)
        val restored = async(start = CoroutineStart.UNDISPATCHED) { second.restore() }
        first.delivered(Draft("hello"))
        runCurrent()
        advanceUntilIdle()
        assertEquals(Draft(), restored.await())
        assertNull(kept())
    }

    @Test
    fun whatIsWrittenWhileAMessageIsOnItsWayIsTheDraftOnceItIsDelivered() = runTest {
        for (since in listOf("and the tests", "hello")) {
            val drafts = drafts()
            val screen = screen(drafts)
            screen.restore()
            val sent = Draft("hello")
            screen.keep(sent)
            screen.edited(sent.followedBy(Draft(since)))
            advanceUntilIdle()
            // As the app would find it, had it ended now.
            assertEquals(Draft("hello\n\n$since"), kept())

            screen.delivered(sent)
            screen.keep(Draft(since))
            runCurrent()
            advanceUntilIdle()
            assertEquals(Draft(since), kept(), "the same words can be sent twice on purpose")
            screen.keep(Draft())
            advanceUntilIdle()
            assertNull(kept())
        }
    }

    @Test
    fun aWriteDueAsTheDraftIsDeliveredIsNotLeftBehind() = runTest {
        val screen = screen(drafts())
        screen.restore()
        screen.edited(Draft("hel"))
        advanceTimeBy(500.milliseconds)
        assertEquals(Draft("hel"), kept())
        // "hello" is sent before its pause is over; the screen clears and keeps at once.
        screen.edited(Draft("hello"))
        screen.delivered(Draft("hello"))
        screen.keep(Draft())
        advanceUntilIdle()
        assertNull(kept())
    }
}
