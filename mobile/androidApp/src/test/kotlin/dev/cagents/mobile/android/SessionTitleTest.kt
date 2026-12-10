package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.sessionTitle
import dev.cagents.mobile.android.ui.titleNamesProvider
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class SessionTitleTest {
    private val terminal = Session(
        id = "s1",
        providerLabel = "Claude Code",
        project = "journal",
        directory = "/home/me/projects/journal/tools",
    )

    @Test
    fun aNamedSessionGoesByItsName() {
        val named = terminal.copy(title = "Offline-mode cleanup")
        assertEquals("Offline-mode cleanup", sessionTitle(named))
        assertFalse(titleNamesProvider(named))
    }

    @Test
    fun anUnnamedSessionGoesByItsProviderAndFolder() {
        assertEquals("Claude Code in tools", sessionTitle(terminal))
        assertEquals("Claude Code in tools", sessionTitle(terminal.copy(title = "  ", directory = "/home/me/projects/journal/tools/")))
        assertTrue(titleNamesProvider(terminal))
    }

    @Test
    fun aWorktreeGoesByItsProjectRatherThanItsBranchFolder() {
        val worktree = terminal.copy(worktree = "fix-sync", directory = "/home/me/projects/journal/.worktrees/fix-sync")
        assertEquals("Claude Code in journal", sessionTitle(worktree))
    }

    @Test
    fun whatIsMissingIsLeftOut() {
        assertEquals("Claude Code in journal", sessionTitle(terminal.copy(directory = null)))
        assertEquals("Claude Code in journal", sessionTitle(terminal.copy(directory = "/")))
        assertEquals("Claude Code", sessionTitle(terminal.copy(directory = null, project = null)))
        assertEquals("Untitled session in tools", sessionTitle(terminal.copy(providerLabel = null)))
        assertFalse(titleNamesProvider(terminal.copy(providerLabel = null)))
        assertEquals("Untitled session", sessionTitle(Session(id = "s2")))
    }
}
