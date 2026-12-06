package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.ConversationView
import dev.cagents.mobile.android.ui.updateHint
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Welcome
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ConversationFeaturesTest {
    private fun view(welcome: Welcome?) = ConversationView.of(RemoteState(welcome = welcome), "s")

    @Test
    fun detailsAndPhotosAppearOnlyForAComputerThatServesThem() {
        assertFalse(view(null).details)
        assertFalse(view(Welcome(api = 1, serverVersion = "0.1.0", host = "old")).details)
        assertFalse(view(Welcome(api = 1, serverVersion = "9", features = setOf("teleport"))).details)
        assertTrue(view(Welcome(api = 1, serverVersion = "0.2.0", features = setOf("conversation_details"))).details)
        assertTrue(view(Welcome(api = 1, serverVersion = "0.1.3", conversationDetails = true)).details)
    }

    @Test
    fun onlyAComputerThatAnsweredWithoutDetailsNeedsAnUpdate() {
        // Not yet answered: nothing is known to be missing.
        assertFalse(view(null).detailsNeedUpdate)
        assertTrue(view(Welcome(api = 1, serverVersion = "0.1.0")).detailsNeedUpdate)
        assertFalse(view(Welcome(api = 1, serverVersion = "0.2.0", features = setOf("conversation_details"))).detailsNeedUpdate)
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
        assertNull(updateHint(ItemBody.Command(command = "ls", output = "a"), "desk"))
        assertNull(updateHint(ItemBody.Text(text = "Done"), "desk"))
    }
}
