package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.ConversationView
import dev.cagents.mobile.android.ui.updateHint
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.Welcome
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ConversationFeaturesTest {
    private fun view(welcome: Welcome?) = ConversationView.of(RemoteState(welcome = welcome), "desk", "s")

    private val ConversationView.details get() = capabilities.can(Feature.ConversationDetails)
    private val ConversationView.detailsNeedUpdate get() = capabilities.updateFor(Feature.ConversationDetails) != null

    @Test
    fun detailsAndPhotosAppearOnlyForAComputerThatServesThem() {
        assertFalse(view(null).details)
        assertFalse(view(Welcome(api = 1, serverVersion = "0.1.0", host = "old")).details)
        assertFalse(view(Welcome(api = 1, serverVersion = "9", features = setOf("teleport"))).details)
        assertTrue(view(Welcome(api = 1, serverVersion = "0.2.0", features = setOf("conversation_details"))).details)
        assertTrue(view(Welcome(api = 1, serverVersion = "0.1.3", conversationDetails = true)).details)
    }

    @Test
    fun theOutcomesToReadAreThisChatsAndNoQuestions() {
        val remote = RemoteState(
            notices = listOf(
                Notice("done", NoticeKind.Succeeded, session = "s"),
                Notice("broke", NoticeKind.Failed, session = "s"),
                Notice("asks", NoticeKind.Waiting, session = "s"),
                Notice("elsewhere", NoticeKind.Succeeded, session = "t"),
            ),
        )
        assertEquals(setOf("done", "broke"), ConversationView.of(remote, "desk", "s").outcomes)
    }

    @Test
    fun onlyAComputerThatAnsweredWithoutDetailsNeedsAnUpdate() {
        // Not yet answered: nothing is known to be missing.
        assertFalse(view(null).detailsNeedUpdate)
        assertTrue(view(Welcome(api = 1, serverVersion = "0.1.0")).detailsNeedUpdate)
        assertFalse(view(Welcome(api = 1, serverVersion = "0.2.0", features = setOf("conversation_details"))).detailsNeedUpdate)
        // Ended, there's nothing to update for.
        assertFalse(view(Welcome(api = 1, serverVersion = "0.1.0")).capabilities.none().let { it.updateFor(Feature.ConversationDetails) != null })
    }

    @Test
    fun whatThisPhoneIsNotAllowedIsNoReasonToUpdate() {
        val reader = Welcome(api = 1, serverVersion = "9", features = setOf("conversation_details"), withheld = setOf("pictures"))
        assertNull(view(reader).capabilities.updateFor(Feature.Pictures))
        assertEquals("desk", view(reader).capabilities.allowOn(Feature.Pictures))
        assertNull(view(reader.copy(withheld = emptySet())).capabilities.allowOn(Feature.Pictures))
        assertEquals("desk", view(reader.copy(withheld = emptySet())).capabilities.updateFor(Feature.Pictures))
    }

    @Test
    fun theComputerIsNamedAsThePersonPairedIt() {
        val welcome = Welcome(api = 1, serverVersion = "0.1.0", host = "workstation")
        assertEquals("desk", view(welcome).computer)
        assertEquals("desk", view(welcome).capabilities.updateFor(Feature.ConversationDetails))
    }

    @Test
    fun anItemSaysWhereItsDetailWouldOpen() {
        assertEquals(
            "Full output needs a newer cagents on desk",
            updateHint(ItemBody.Command(command = "make", output = "…", clipped = true), "desk"),
        )
        assertEquals(
            "Full output needs a newer cagents on desk",
            updateHint(ItemBody.Tool(name = "read", output = "…", outputClipped = true), "desk"),
        )
        assertEquals(
            "Diffs need a newer cagents on desk",
            updateHint(ItemBody.Changes(files = listOf(FileChange(path = "a.rs"))), "desk"),
        )
        // Output shown in full has nothing more to open.
        // An older computer marks clipped tool output with `clipped` alone.
        assertEquals(
            "Full output needs a newer cagents on desk",
            updateHint(ItemBody.Tool(name = "read", output = "…", clipped = true), "desk"),
        )
        assertEquals("Images need a newer cagents on desk", updateHint(ItemBody.Image(description = "chart"), "desk"))
        assertNull(updateHint(ItemBody.Command(command = "ls", output = "a"), "desk"))
        assertNull(updateHint(ItemBody.Text(text = "Done"), "desk"))
    }
}
