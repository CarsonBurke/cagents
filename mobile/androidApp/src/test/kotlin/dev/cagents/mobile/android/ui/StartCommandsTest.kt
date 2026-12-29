package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.SlashCommand
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers

class StartCommandsTest {
    /** Each load asked for, to answer in whatever order the test needs. */
    private val asked = mutableListOf<Pair<Call.ReadWorkCommands, CompletableDeferred<Catalog>>>()
    private val commands = StartCommands(CoroutineScope(Dispatchers.Unconfined)) { request ->
        CompletableDeferred<Catalog>().also { asked += request to it }.await()
    }
    private val claude = Call.ReadWorkCommands("shop", null, "claude")
    private val context = Catalog(commands = listOf(SlashCommand("context")))

    @Test
    fun anotherChatNeverOffersTheLastOnesCommands() {
        val others = listOf(
            claude.copy(project = "blog"), claude.copy(worktree = "fix-totals"),
            claude.copy(provider = "codex"), claude.copy(account = "claude/work"),
        )
        for (other in others) {
            commands.load(claude)
            asked.last().second.complete(context)
            assertEquals(context, commands.state.value.of(claude))
            // Shown for what the sheet has now, even before that is asked for.
            assertEquals(Catalog(), commands.state.value.of(other))
            commands.load(other)
            val late = asked.last()
            assertEquals(other, late.first)
            assertEquals(Catalog(), commands.state.value.of(claude))
            // Answered once the sheet has moved on, it is no longer asked for.
            commands.load(claude)
            late.second.complete(Catalog(commands = listOf(SlashCommand("goal"))))
            assertEquals(Catalog(), commands.state.value.of(claude))
            asked.last().second.complete(context)
            assertEquals(context, commands.state.value.of(claude))
        }
        assertEquals(Catalog(), commands.state.value.of(null))
    }

    @Test
    fun onlyAFailureIsAskedAgain() {
        commands.load(claude)
        commands.load(claude)
        assertEquals(1, asked.size)
        asked[0].second.completeExceptionally(IllegalStateException("Busy"))
        assertEquals(Catalog(), commands.state.value.of(claude))
        commands.load(claude)
        assertEquals(2, asked.size)
        asked[1].second.complete(Catalog())
        commands.load(claude)
        assertEquals(2, asked.size)
    }
}
