package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WorkOptions
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class StartOptionsTest {
    /** Each load asked for, to answer in whatever order the test needs. */
    private val asked = mutableListOf<Pair<OptionsPlace, CompletableDeferred<WorkOptions>>>()

    /** The slower loads that follow, once the computer has read its models again. */
    private val renewals = mutableListOf<Pair<OptionsPlace, CompletableDeferred<WorkOptions>>>()
    private val options = StartOptions(
        CoroutineScope(Dispatchers.Unconfined),
        { project, worktree, fresh ->
            CompletableDeferred<WorkOptions>().also { (if (fresh) renewals else asked) += OptionsPlace(project, worktree) to it }.await()
        },
        { it.message.orEmpty() },
    )
    private val state get() = options.state.value
    private val shop = WorkOptions(worktrees = listOf("fix-totals"))

    @Test
    fun anotherProjectNeverShowsTheLastOnesOptions() {
        options.load("shop", null)
        asked[0].second.complete(shop)
        assertTrue(state.answers("shop", null))
        options.load("blog", null)
        assertNull(state.options)
        assertFalse(state.answers("blog", null))
        assertFalse(state.answers("shop", null))
        // The first answers after the switch: it is no longer asked for.
        options.load("shop", null)
        asked[1].second.complete(WorkOptions())
        assertNull(state.options)
        asked[2].second.complete(shop)
        assertEquals(OptionsState(OptionsPlace("shop", null), shop), state)
    }

    @Test
    fun theComputersOldListStandsUntilItHasReadANewOne() {
        val newer = shop.copy(defaultProvider = "claude")
        options.load("shop", null)
        asked[0].second.complete(shop)
        assertTrue(state.answers("shop", null))
        assertEquals(shop, state.options)
        renewals[0].second.complete(newer)
        assertEquals(OptionsState(OptionsPlace("shop", null), newer), state)
        // One it can't read changes nothing, and is no failure of the list shown.
        options.reload()
        asked[1].second.complete(shop)
        renewals[1].second.completeExceptionally(IllegalStateException("Busy"))
        assertEquals(OptionsState(OptionsPlace("shop", null), shop), state)
        // Once connected again, only the list it missed is asked for, once.
        options.load("shop", null)
        options.load("shop", null)
        assertEquals(2 to 3, asked.size to renewals.size)
        assertTrue(state.answers("shop", null))
        renewals[2].second.complete(newer)
        assertEquals(newer, state.options)
        options.load("shop", null)
        assertEquals(2 to 3, asked.size to renewals.size)
    }

    @Test
    fun anotherCheckoutKeepsTheListWhileItsOwnLoadsButCannotStartOnIt() {
        options.load("shop", null)
        asked[0].second.complete(shop)
        options.load("shop", "fix-totals")
        assertEquals(shop, state.options)
        assertFalse(state.answers("shop", "fix-totals"))
        // The worktree is gone: what it couldn't say is not the main checkout's.
        asked[1].second.completeExceptionally(IllegalStateException("The project has no worktree of that name."))
        assertEquals("The project has no worktree of that name.", state.error)
        assertFalse(state.answers("shop", "fix-totals"))
        options.load("shop", null)
        asked[2].second.complete(shop)
        assertTrue(state.answers("shop", null))
    }

    @Test
    fun onlyAFailureOrAskingAgainLoadsTheSamePlaceTwice() {
        options.load("shop", null)
        options.load("shop", null)
        assertEquals(1, asked.size)
        asked[0].second.completeExceptionally(IllegalStateException("Lost"))
        options.load("shop", null)
        assertEquals(2, asked.size)
        asked[1].second.complete(shop)
        options.load("shop", null)
        assertEquals(2, asked.size)
        options.load("shop", null, again = true)
        assertEquals(listOf("shop", "shop", "shop"), asked.map { it.first.project })
        assertFalse(state.answers("shop", null))
    }

    private fun project(id: String) = Project(id, id.substringAfterLast('/'))

    private fun session(project: String?, activity: Activity = Activity.Idle, name: String? = null, exited: Boolean = false) =
        Session("s", project = name, projectId = project, activity = activity, exited = exited)

    @Test
    fun aFirstChatStartsWhereAnAgentIsAtWork() {
        val desk = OpenWork("desk", listOf(project("site"), project("shop"), project("blog")), listOf(session("closed", Activity.Working), session("shop"), session("blog", Activity.Waiting)))
        val laptop = OpenWork("laptop", listOf(project("notes")), listOf(session("notes", Activity.Working)))
        // Of two alike, the computer used last has it.
        assertEquals(PlacedProject("desk", "blog"), projectToBeginIn(listOf(laptop, desk), "desk"))
        assertEquals(PlacedProject("laptop", "notes"), projectToBeginIn(listOf(desk, laptop), "laptop"))
        val quiet = OpenWork("desk", desk.projects, listOf(session("shop"), session("blog", Activity.Working, exited = true)))
        assertEquals(PlacedProject("laptop", "notes"), projectToBeginIn(listOf(quiet, laptop), "desk"))
        assertEquals(PlacedProject("desk", "shop"), projectToBeginIn(listOf(quiet), "desk"))
        // An older computer says only its project's name.
        val old = OpenWork("old", listOf(project("blog"), project("/work/shop")), listOf(session(null, name = "shop")))
        assertEquals(PlacedProject("old", "/work/shop"), projectToBeginIn(listOf(old), "old"))
    }

    @Test
    fun withNoChatsAFirstOneStartsInTheFirstProject() {
        val desk = OpenWork("desk", listOf(project("shop"), project("blog")), emptyList())
        assertEquals(PlacedProject("desk", "shop"), projectToBeginIn(listOf(OpenWork("laptop", listOf(project("notes")), emptyList()), desk), "desk"))
        assertEquals(PlacedProject("desk", "shop"), projectToBeginIn(listOf(OpenWork("laptop", emptyList(), emptyList()), desk), "laptop"))
        assertNull(projectToBeginIn(emptyList(), "desk"))
    }
}
