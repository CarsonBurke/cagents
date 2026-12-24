package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Welcome
import kotlin.test.Test
import kotlin.test.assertEquals

/** Where a new chat can be: the projects of every computer, and what the sheet is called for it. */
class ProjectChoicesTest {
    private fun computer(
        id: String,
        vararg projects: Project,
        away: Boolean = false,
        features: Set<String> = setOf("start_work"),
        withheld: Set<String> = emptySet(),
        sessions: List<Session>? = emptyList(),
    ) = Standing(
        id, id.replaceFirstChar(Char::uppercase),
        Link(RemoteState(welcome = Welcome(1, "0.3.0", features = features, withheld = withheld), sessions = sessions, projects = projects.toList())),
        away, MainViewModel.Attention(AttentionInbox(emptyList(), emptyList(), emptyList()), loaded = true, computerChanges = 0),
        working = 0, unseen = false,
    )

    @Test
    fun aProjectOfAnotherComputerSaysWhichOnlyWhereItsNameDoesNot() {
        val choices = projectChoices(
            listOf(
                computer("desk", Project("/home/p/shop/.git", "shop"), Project("/home/p/blog/.git", "blog")),
                computer("laptop", Project("/home/p/notes/.git", "notes"), Project("/work/shop/.git", "Shop")),
            ),
        )
        assertEquals(
            listOf(
                ProjectChoice("desk", "/home/p/shop/.git", "shop", "On Desk"),
                ProjectChoice("laptop", "/work/shop/.git", "Shop", "On Laptop"),
                ProjectChoice("desk", "/home/p/blog/.git", "blog"),
                ProjectChoice("laptop", "/home/p/notes/.git", "notes"),
            ),
            choices,
        )
    }

    @Test
    fun namesakesOnOneComputerSayTheirFolder() {
        val choices = projectChoices(listOf(computer("desk", Project("/a/shop/.git", "shop"), Project("/b/shop/.git", "shop"), Project("/c/.git"))))
        assertEquals(listOf("/a/shop", "/b/shop", "/c"), choices.map { it.detail })
        assertEquals("Untitled project", choices.last().name)
    }

    @Test
    fun aComputerThatCannotStartOneSaysWhy() {
        val shop = Project("/shop/.git", "shop")
        val choices = projectChoices(
            listOf(
                // What it last had can still be written for.
                computer("desk", shop, away = true),
                computer("old", Project("/old/.git", "old"), features = emptySet()),
                computer("shy", Project("/shy/.git", "shy"), features = emptySet(), withheld = setOf("start_work")),
                computer("bare"),
                computer("new", features = emptySet(), sessions = null),
                computer("gone", features = emptySet(), sessions = null, away = true),
            ),
        )
        assertEquals(ProjectChoice("desk", "/shop/.git", "shop", "On Desk, which can’t be reached"), choices.first())
        assertEquals(
            listOf(
                "Old" to "Can’t start chats from the phone",
                "Shy" to "Pair again to start chats there",
                "Bare" to "No projects open",
                "New" to "Connecting…",
                "Gone" to "Can’t be reached",
            ),
            choices.drop(1).map { it.name to it.detail },
        )
        assertEquals(setOf(null), choices.drop(1).map { it.project }.toSet())
    }

    @Test
    fun theSheetIsCalledForWhereTheChatWillBe() {
        assertEquals("New chat in shop", newChatTitle(null, "shop", choosing = false))
        assertEquals("New chat in Fix totals", newChatTitle("Fix totals", "shop", choosing = false))
        assertEquals("New chat in which project?", newChatTitle(null, null, choosing = true))
        // The projects aren't known yet.
        assertEquals("New chat", newChatTitle(null, null, choosing = false))
    }
}
