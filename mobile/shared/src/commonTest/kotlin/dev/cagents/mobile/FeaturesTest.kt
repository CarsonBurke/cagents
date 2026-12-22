package dev.cagents.mobile

import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.allowTypingHint
import dev.cagents.mobile.client.diffHint
import dev.cagents.mobile.client.fullOutputHint
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.client.typingHint
import dev.cagents.mobile.client.unknownOpHint
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.Welcome
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class FeaturesTest {
    private fun welcome(vararg features: String, details: Boolean = false) =
        Welcome(api = 1, serverVersion = "0.2.3", host = "workstation", conversationDetails = details, features = features.toSet())

    @Test
    fun aControlWaitsForAComputerThatServesIt() {
        assertFalse(RemoteState().supports(Feature.ConversationDetails))
        assertFalse(RemoteState(welcome = welcome()).supports(Feature.ConversationDetails))
        assertFalse(RemoteState(welcome = welcome("teleport")).supports(Feature.ConversationDetails))
        assertTrue(RemoteState(welcome = welcome("conversation_details")).supports(Feature.ConversationDetails))
    }

    @Test
    fun onlyAComputerThatAnsweredLacksAFeature() {
        assertFalse(RemoteState().lacks(Feature.ConversationDetails))
        assertTrue(RemoteState(welcome = welcome()).lacks(Feature.ConversationDetails))
        assertFalse(RemoteState(welcome = welcome(details = true)).lacks(Feature.ConversationDetails))
    }

    @Test
    fun aComputerFromBeforeFeaturesStillServesDetails() {
        assertTrue(RemoteState(welcome = welcome(details = true)).supports(Feature.ConversationDetails))
    }

    @Test
    fun hintsNameTheComputer() {
        assertEquals("Full output needs a newer cagents on workstation", fullOutputHint("workstation"))
        assertEquals("Diffs need a newer cagents on workstation", diffHint("workstation"))
        assertEquals("Update cagents on workstation to send photos.", photoHint("workstation"))
        assertEquals("Update cagents on this computer to do this.", unknownOpHint(""))
        assertEquals("To type here, update cagents on workstation.", typingHint("workstation"))
        assertEquals("To type here, allow it on workstation, under its phone icon.", allowTypingHint("workstation"))
    }
}
