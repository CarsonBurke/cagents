package dev.cagents.mobile

import dev.cagents.mobile.client.AccountsWatch
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.resetsIn
import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.Accounts
import dev.cagents.mobile.protocol.UsageLimit
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue

private const val NOW = 1_000_000_000L
private const val MINUTE = 60_000L

/** What each account has left, while the person looks. */
@OptIn(ExperimentalCoroutinesApi::class) // runCurrent
class AccountsWatchTest {
    private val reads = mutableListOf<CompletableDeferred<Accounts>>()
    private val checks = mutableListOf<Pair<String, CompletableDeferred<Accounts>>>()

    private fun TestScope.watch() = AccountsWatch(
        backgroundScope,
        now = { NOW },
        read = { CompletableDeferred<Accounts>().also { reads += it }.await() },
        check = { id -> CompletableDeferred<Accounts>().also { checks += id to it }.await() },
    )

    private fun account(id: String, minutesOld: Long?, vararg limits: UsageLimit) =
        AccountUsage(id, label = id, limits = limits.toList(), readAt = minutesOld?.let { NOW - it * MINUTE })

    private fun accounts(vararg all: AccountUsage) = Accounts(listOf(AccountProvider("claude", "Claude Code", accounts = all.toList())))

    @Test
    fun asksAgainOnlyAboutWhatIsOldAndOneAccountAtATime() = runTest {
        val watch = watch()
        watch.refresh()
        // Asked twice, as on turning the phone, it reads once.
        watch.refresh()
        runCurrent()
        assertTrue(watch.shown.value.reading)
        val fresh = account("fresh", 2, UsageLimit("Weekly", 40))
        val known = accounts(
            fresh,
            account("old", 6, UsageLimit("Weekly", 40)),
            account("reset", 1, UsageLimit("5-hour")),
            account("never", null),
        )
        reads.single().complete(known)
        runCurrent()
        assertEquals(known, watch.shown.value.accounts)
        assertFalse(watch.shown.value.reading)
        assertEquals(listOf("old"), checks.map { it.first })
        assertEquals("old", watch.shown.value.checking)

        val newer = accounts(fresh, account("old", 0, UsageLimit("Weekly", 31)))
        checks[0].second.complete(newer)
        runCurrent()
        assertEquals(newer, watch.shown.value.accounts)
        assertEquals("reset", watch.shown.value.checking)

        // One that can't be read keeps what was known, says why, and doesn't hold up the rest.
        checks[1].second.completeExceptionally(ConnectionLost("gone"))
        runCurrent()
        assertIs<ConnectionLost>(watch.shown.value.problems["reset"])
        assertEquals("never", watch.shown.value.checking)
        checks[2].second.complete(newer)
        runCurrent()
        assertNull(watch.shown.value.checking)
        assertEquals(listOf("old", "reset", "never"), checks.map { it.first })
    }

    @Test
    fun leavingAsksForNothingMoreAndComingBackReadsAgain() = runTest {
        val watch = watch()
        watch.refresh()
        runCurrent()
        val known = accounts(account("old", 60), account("older", 90))
        reads.single().complete(known)
        runCurrent()
        watch.stop()
        runCurrent()
        assertEquals(1, checks.size)
        assertNull(watch.shown.value.checking)
        assertEquals(known, watch.shown.value.accounts)

        watch.refresh()
        runCurrent()
        reads[1].completeExceptionally(ConnectionLost("gone"))
        runCurrent()
        // What was known stays, beside why it couldn't be read again.
        assertEquals(known, watch.shown.value.accounts)
        assertIs<ConnectionLost>(watch.shown.value.failure)
    }

    @Test
    fun aLimitSaysWhenItResets() {
        assertEquals("Resets in 4 min", resetsIn(NOW + 4 * MINUTE, NOW))
        assertEquals("Resets in 3 h", resetsIn(NOW + 180 * MINUTE, NOW))
        assertEquals("Has reset", resetsIn(NOW, NOW))
        assertNull(resetsIn(null, NOW))
    }
}
