package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.Capabilities
import dev.cagents.mobile.android.ui.ConversationView
import dev.cagents.mobile.android.ui.SessionName
import dev.cagents.mobile.android.ui.sessionName
import dev.cagents.mobile.android.ui.sessionTitle
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class SessionTitleTest {
    private val terminal = Session(
        id = "s1",
        providerLabel = "Claude Code",
        project = "journal",
        directory = "/home/me/projects/journal/tools",
    )

    @Test
    fun aNamedSessionGoesByItsName() {
        val named = sessionName(terminal.copy(title = "Offline-mode cleanup"))
        assertEquals(SessionName("Offline-mode cleanup"), named)
        // Nothing beside it is left out.
        assertEquals("Claude Code", named.besideIt("Claude Code"))
        assertEquals("journal", named.placeBesideIt("journal"))
    }

    @Test
    fun anUnnamedSessionGoesByItsProviderAndProjectAsOnTheDesktop() {
        val name = sessionName(terminal)
        // Not by the subfolder it was started in.
        assertEquals(SessionName("Claude Code in journal", provider = "Claude Code", folder = "journal"), name)
        assertEquals("Claude Code in journal", sessionTitle(terminal.copy(title = "  ", worktree = "fix-sync", directory = "/home/me/projects/journal/.worktrees/fix-sync")))
        // What the name says isn't said again beside it.
        assertNull(name.besideIt("Claude Code"))
        assertNull(name.placeBesideIt("journal"))
    }

    @Test
    fun outsideEveryProjectItGoesByItsFolder() {
        val loose = terminal.copy(project = " ")
        assertEquals(SessionName("Claude Code in tools", provider = "Claude Code", folder = "tools"), sessionName(loose))
        assertEquals("Claude Code in tools", sessionTitle(loose.copy(directory = "/home/me/projects/journal/tools/")))
        assertEquals("Claude Code in tools", sessionTitle(loose.copy(directory = "C:\\Users\\me\\journal\\tools\\")))
    }

    @Test
    fun whatIsMissingIsLeftOut() {
        assertEquals("Claude Code in journal", sessionTitle(terminal.copy(directory = null)))
        assertEquals("Claude Code in journal", sessionTitle(terminal.copy(directory = "/")))
        assertEquals(SessionName("Claude Code", provider = "Claude Code"), sessionName(terminal.copy(directory = null, project = null)))
        assertEquals(SessionName("Untitled session in journal", folder = "journal"), sessionName(terminal.copy(providerLabel = " ")))
        assertEquals(SessionName("Untitled session in tools", folder = "tools"), sessionName(terminal.copy(providerLabel = " ", project = null)))
        assertEquals(SessionName("Untitled session"), sessionName(Session(id = "s2")))
        assertNull(SessionName("Untitled session").besideIt(" "))
    }

    @Test
    fun theHeaderSaysTheProviderUnlessItsTitleDoes() {
        fun view(listed: Session?) = ConversationView(
            null, listed?.let(::sessionName), listed?.providerLabel, listed?.directory,
            ConnectionState.Connected, Capabilities(), live = true, lastHeard = null,
        )
        // Beneath the listed name, which says it.
        assertNull(view(terminal).providerBeside(ownTitle = null))
        // Beneath the conversation's own title, which doesn't.
        assertEquals("Claude Code", view(terminal).providerBeside(ownTitle = "Tidy the changelog"))
        assertEquals("Claude Code", view(terminal.copy(title = "Offline-mode cleanup")).providerBeside(ownTitle = null))
        assertNull(view(null).providerBeside(ownTitle = null))
    }
}
