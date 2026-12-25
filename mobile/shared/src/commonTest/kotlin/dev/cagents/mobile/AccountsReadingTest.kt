package dev.cagents.mobile

import dev.cagents.mobile.client.AccountsReading
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.DefaultChoice
import dev.cagents.mobile.client.LocalClock
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.defaultChoices
import dev.cagents.mobile.client.defaultMade
import dev.cagents.mobile.client.undone
import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.Accounts
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.RemoteError
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** Choosing the account new agents start on. */
@OptIn(ExperimentalCoroutinesApi::class) // runCurrent
class AccountsReadingTest {
    private val work = AccountUsage("Work", id = "codex/work", default = true, state = AccountState.Ok)
    private val side = AccountUsage("Side", id = "codex/side", state = AccountState.Ok)
    private val codex = AccountProvider("codex", "Codex", shells = true, accounts = listOf(work, side))

    private fun accounts(provider: AccountProvider, revision: Long? = 7) = Accounts(NOW, revision, listOf(provider))

    private var now = accounts(codex)
    private var reads = 0
    private val asked = mutableListOf<Pair<DefaultChoice, CompletableDeferred<Accounts?>>>()

    private fun TestScope.reading() = AccountsReading(
        backgroundScope,
        decide = { choice -> CompletableDeferred<Accounts?>().also { asked += choice to it }.await() },
        ask = { now.also { reads++ } },
    )

    @Test
    fun aChoiceIsOfferedForEveryAccountButTheOneChosen() {
        assertEquals(listOf(null, side), now.defaultChoices(codex).map { it.account })
        // While the computer picks, any account can be chosen to start on first.
        val automatic = codex.copy(automatic = true, accounts = listOf(work.copy(default = false), side))
        assertEquals(listOf("Work", "Side"), accounts(automatic).defaultChoices(automatic).map { it.account?.name })
        // Nothing to choose between, or from.
        val one = codex.copy(accounts = listOf(work))
        assertTrue(accounts(one).defaultChoices(one).isEmpty())
        assertTrue(accounts(codex, revision = null).defaultChoices(codex).isEmpty())
    }

    @Test
    fun whatAChoiceChangedIsSaidOnceItIsMade() {
        val clock = LocalClock(NOW) { 0 }
        val choice = DefaultChoice(codex, side, 7)
        assertEquals("New Codex chats, agents and shell terminals on desktop start with Side.", defaultMade(choice, "desktop", clock))
        val out = choice.copy(account = side.copy(state = AccountState.Limited, backAt = NOW + 60_000))
        assertTrue("It is out of usage now, until ${clock.moment(NOW + 60_000)}, so they start with another account meanwhile." in defaultMade(out, "desktop", clock))
        // An account can be back by now: no moment that has passed is named.
        val due = choice.copy(account = side.copy(state = AccountState.Limited, backAt = NOW - 1))
        assertTrue("It is out of usage now, so" in defaultMade(due, "desktop", clock))
        val gone = choice.copy(account = side.copy(state = AccountState.SignedOut))
        assertTrue("until you sign in again on desktop." in defaultMade(gone, "desktop", clock))
        val automatic = DefaultChoice(codex.copy(shells = false), null, 7)
        assertEquals("New Codex chats and agents on desktop each start with the account cagents picks.", defaultMade(automatic, "desktop", clock))
    }

    @Test
    fun undoingPutsBackWhatWasThereAndNothingElse() {
        val choice = DefaultChoice(codex, side, 7)
        val chosen = codex.copy(accounts = listOf(work.copy(default = false), side.copy(default = true)))
        // From the accounts as they are by then, which the computer checks.
        val undo = choice.undone(accounts(chosen, revision = 9))
        assertEquals("codex/work" to 9L, undo?.account?.id to undo?.revision)
        // Back to the computer picking.
        val picked = DefaultChoice(codex.copy(automatic = true, accounts = listOf(work.copy(default = false), side)), side, 7)
        val automatic = picked.undone(accounts(chosen, revision = 8))
        assertEquals(8L, automatic?.revision)
        assertNull(automatic?.account)
        // And from the computer picking to the account chosen before.
        val left = DefaultChoice(codex, null, 7)
        assertEquals("codex/work", left.undone(accounts(codex.copy(automatic = true), revision = 8))?.account?.id)
        // Someone else signed in to either since: that is another account.
        val signedIn = chosen.copy(accounts = chosen.accounts.map { if (it.id == "codex/work") it.copy(login = "other") else it })
        assertNull(choice.undone(accounts(signedIn, revision = 9)))
        val replaced = chosen.copy(accounts = chosen.accounts.map { if (it.default) it.copy(login = "other") else it })
        assertNull(choice.undone(accounts(replaced, revision = 9)))
        // Changed again since, or the account is gone: nothing to put back.
        assertNull(choice.undone(accounts(codex, revision = 9)))
        assertNull(choice.undone(accounts(chosen.copy(accounts = chosen.accounts.drop(1)), revision = 9)))
        assertNull(choice.undone(accounts(chosen, revision = null)))
    }

    @Test
    fun aChoiceIsMadeOnceAndShowsAsTheComputerThenHasIt() = runTest {
        val reading = reading()
        reading.read()
        runCurrent()
        val choice = now.defaultChoices(codex).last()
        val done = mutableListOf<Boolean>()
        launch { done += reading.choose(choice) }
        launch { done += reading.choose(choice) }
        runCurrent()
        assertEquals(choice, reading.shown.value.choosing)
        // Looking meanwhile doesn't take back that it was pressed.
        reading.read()
        runCurrent()
        assertEquals(1, reads)
        val (made, answer) = asked.single()
        assertEquals(choice, made)
        val since = accounts(codex.copy(accounts = listOf(work.copy(default = false), side.copy(default = true))), revision = 8)
        answer.complete(since)
        runCurrent()
        assertEquals(since, reading.shown.value.accounts)
        assertNull(reading.shown.value.choosing)
        assertEquals(listOf(false, true), done)
        assertEquals(1, reads)
    }

    @Test
    fun aRefusedOrLostChoiceIsLookedIntoAndNeverRepeated() = runTest {
        for (failure in listOf(ConnectionLost("gone"), RequestFailed(RemoteError(ErrorCode.BadRequest, "Choose again.")))) {
            asked.clear()
            val reading = reading()
            reading.read()
            runCurrent()
            val before = reads
            var said: Exception? = null
            launch {
                try {
                    reading.choose(now.defaultChoices(codex).last())
                } catch (e: Exception) {
                    said = e
                }
            }
            runCurrent()
            asked.single().second.completeExceptionally(failure)
            runCurrent()
            assertEquals(failure::class, said?.let { it::class })
            assertNull(reading.shown.value.choosing)
            assertEquals(before + 1, reads)
            assertEquals(1, asked.size)
        }
    }

    private companion object {
        const val NOW = 1_700_000_000_000
    }
}
