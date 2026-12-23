package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.matching
import dev.cagents.mobile.android.ui.shareTargets
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class SharedInTest {
    @Test
    fun aPageIsSharedWithItsTitle() {
        assertEquals(Shared("Release notes\nhttps://example.com/notes"), Shared.of("Release notes", " https://example.com/notes ", emptyList()))
        assertEquals(Shared("Release notes: https://example.com"), Shared.of("Release notes", "Release notes: https://example.com", emptyList()))
        assertEquals(Shared("Only a subject"), Shared.of("Only a subject", null, emptyList()))
    }

    @Test
    fun filesComeWithoutWhatTheOtherAppCallsTheSharing() {
        assertEquals(Shared(files = listOf("content://photos/1")), Shared.of("Sharing 1 item", null, listOf("content://photos/1")))
        assertEquals(Shared("Look", listOf("content://photos/1")), Shared.of(null, "Look", listOf("content://photos/1")))
        assertNull(Shared.of(" ", null, emptyList()))
    }

    /** Another app can't have this one read, and send, a file that only this one can. */
    @Test
    fun onlyAnotherAppsProvidersAreRead() {
        fun readable(scheme: String?, authority: String?) = Shared.readable(scheme, authority, "dev.cagents.mobile")
        assertTrue(readable("content", "media"))
        assertTrue(readable("content", "10@com.example.files"))
        assertTrue(readable("content", "dev.cagents.mobileviewer"))
        assertFalse(readable("file", ""))
        assertFalse(readable("content", null))
        assertFalse(readable(null, "media"))
        assertFalse(readable("content", "dev.cagents.mobile"))
        assertFalse(readable("content", "dev.cagents.mobile.photos"))
        assertFalse(readable("content", "0@dev.cagents.mobile.photos"))
    }

    @Test
    fun whatIsSharedGoesOnceToTheChatChosenOnItsComputer() {
        val shared = SharedIn()
        val words = Shared("words")
        shared.offer(words)
        assertEquals(words, shared.offered.value)
        shared.give(words, "workstation", "a")
        assertNull(shared.offered.value)
        // The same session ID on another computer is another chat.
        assertEquals(emptyList(), shared.take("laptop", "a"))
        assertEquals(listOf(words), shared.take("workstation", "a"))
        assertEquals(emptyList(), shared.take("workstation", "a"))
    }

    @Test
    fun aNewerShareIsNotSettledWithTheOlderOne() {
        val shared = SharedIn()
        shared.offer(Shared("first"))
        shared.offer(Shared("second"))
        shared.settled(Shared("first"))
        assertEquals(Shared("second"), shared.offered.value)
    }

    @Test
    fun onlyOpenChatsAreOfferedTheLastActiveFirst() {
        fun session(id: String, at: Long, surface: Surface = Surface.Chat, exited: Boolean = false, project: String = "ferry") =
            Session(id, surface = surface, title = "Chat $id", project = project, activeAt = at, exited = exited, watchable = true)
        val tree = AgentsTree.of(
            listOf(session("a", 1), session("b", 3), session("c", 2, project = "harbour"), session("ended", 9, exited = true), session("shell", 8, Surface.Terminal)),
            null,
        )
        val targets = shareTargets(tree)
        assertEquals(listOf("b", "c", "a"), targets.map { it.session.id })
        assertEquals("harbour", targets[1].place)
        assertEquals(listOf("c"), matching(targets, " HARB ").map { it.session.id })
        assertEquals(targets, matching(targets, " "))
    }
}
