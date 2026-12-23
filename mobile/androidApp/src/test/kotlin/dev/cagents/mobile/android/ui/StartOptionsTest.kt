package dev.cagents.mobile.android.ui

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
    private val options = StartOptions(
        CoroutineScope(Dispatchers.Unconfined),
        { project, worktree -> CompletableDeferred<WorkOptions>().also { asked += OptionsPlace(project, worktree) to it }.await() },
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

    @Test
    fun aNewChatStartsWhereTheLastOneDid() {
        assertEquals("blog", projectToStartIn("blog", listOf("shop", "blog")))
        // Closed on the computer since, or none yet: only an only one is taken for granted.
        assertNull(projectToStartIn("gone", listOf("shop", "blog")))
        assertEquals("shop", projectToStartIn("gone", listOf("shop")))
        assertNull(projectToStartIn(null, listOf("shop", "blog")))
        assertNull(projectToStartIn("shop", emptyList()))
    }
}
