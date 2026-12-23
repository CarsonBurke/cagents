package dev.cagents.mobile

import dev.cagents.mobile.client.LocalClock
import dev.cagents.mobile.client.accountStatus
import dev.cagents.mobile.client.limitNotice
import dev.cagents.mobile.client.outOfUsage
import dev.cagents.mobile.client.problemText
import dev.cagents.mobile.client.startWarning
import dev.cagents.mobile.client.windowLeft
import dev.cagents.mobile.client.windowReset
import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.LimitWait
import dev.cagents.mobile.protocol.LimitWaitChange
import dev.cagents.mobile.protocol.LimitWaitState
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.SessionLimit
import dev.cagents.mobile.protocol.UsageWindow
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Instant

/** How usage limits and their resets read, on the phone's own clock. */
class UsageWordsTest {
    private fun at(text: String) = Instant.parse(text).toEpochMilliseconds()

    /** A phone [hours] ahead of UTC. */
    private fun clock(now: String, hours: Int = 0, hours24: Boolean = true) = LocalClock(at(now), hours24) { hours * HOUR }

    @Test
    fun aResetPastMidnightNamesItsDayInThePhonesZone() {
        val reset = at("2026-11-30T23:30:00Z")
        assertEquals("Out of usage until 23:30", outOfUsage(reset, clock("2026-11-30T21:00:00Z")))
        // The same moment is Tuesday already in Berlin, and Monday afternoon in New York.
        assertEquals("Out of usage until Tue 00:30", outOfUsage(reset, clock("2026-11-30T21:00:00Z", hours = 1)))
        assertEquals("Out of usage until 18:30", outOfUsage(reset, clock("2026-11-30T21:00:00Z", hours = -5)))
        assertEquals("Out of usage until 6:30 PM", outOfUsage(reset, clock("2026-11-30T21:00:00Z", hours = -5, hours24 = false)))
        assertEquals("tomorrow at 00:30", clock("2026-11-30T21:00:00Z", hours = 1).inSentence(reset))
        assertEquals("Usage is due back", outOfUsage(reset, clock("2026-11-30T23:30:00Z")))
        assertEquals("Out of usage", outOfUsage(null, clock("2026-11-30T21:00:00Z")))
    }

    @Test
    fun aClockChangeBeforeTheResetIsCounted() {
        // Berlin leaves summer time at 01:00 UTC on 25 October 2026.
        val change = at("2026-10-25T01:00:00Z")
        val berlin = LocalClock(at("2026-10-24T20:00:00Z")) { if (it < change) 2 * HOUR else HOUR }
        assertEquals("Sun 02:30", berlin.moment(at("2026-10-25T00:30:00Z")))
        assertEquals("Sun 02:30", berlin.moment(at("2026-10-25T01:30:00Z")))
        assertEquals("tomorrow at 09:00", berlin.inSentence(at("2026-10-25T08:00:00Z")))
    }

    @Test
    fun farMomentsAreNamedByTheirDate() {
        val clock = clock("2026-11-30T09:00:00Z")
        assertEquals("Fri 16:00", clock.moment(at("2026-12-04T16:00:00Z")))
        // A week on, "Mon" could be today.
        assertEquals("Dec 7", clock.moment(at("2026-12-07T08:00:00Z")))
        assertEquals("on Fri at 16:00", clock.inSentence(at("2026-12-04T16:00:00Z")))
        assertEquals("on Mon Dec 7 at 16:00", clock.inSentence(at("2026-12-07T16:00:00Z")))
        assertEquals("on Mon Jan 4, 2027 at 08:00", clock.inSentence(at("2027-01-04T08:00:00Z")))
        assertEquals("yesterday at 16:00", clock.inSentence(at("2026-11-29T16:00:00Z")))
        assertEquals("Feb 29", LocalClock(at("2028-02-01T00:00:00Z")) { 0 }.moment(at("2028-02-29T12:00:00Z")))
    }

    @Test
    fun aWindowSaysWhatIsLeftAndWhenItResets() {
        val clock = clock("2026-11-30T09:00:00Z")
        val read = at("2026-11-30T08:55:00Z")
        val soon = UsageWindow("5-hour", 12, resetsAt = at("2026-11-30T11:05:00Z"))
        assertEquals("12% left", windowLeft(soon, read, clock))
        assertEquals("resets in 2h 05m, at 11:05", windowReset(soon, read, clock))
        assertEquals("resets Wed 18:00", windowReset(UsageWindow("Weekly", 40, at("2026-12-02T18:00:00Z")), read, clock))
        assertNull(windowReset(UsageWindow("Weekly", 40), read, clock))
        // Reset while the screen was open: what was left then is old.
        val later = clock("2026-11-30T11:06:00Z")
        assertEquals("Refilled", windowLeft(soon, read, later))
        assertEquals("since the last check", windowReset(soon, read, later))
    }

    @Test
    fun anAccountSaysPlainlyWhyItCannotWork() {
        val clock = clock("2026-11-30T09:00:00Z")
        val claude = AccountProvider("claude", "Claude Code")
        fun status(account: AccountUsage) = accountStatus(account, claude, clock)
        assertEquals("Signed out", status(AccountUsage("Work", state = AccountState.SignedOut)))
        assertEquals("Not read yet", status(AccountUsage("Work", state = AccountState.Unread)))
        assertEquals("Out of usage until 11:05", status(AccountUsage("Work", state = AccountState.Limited, backAt = at("2026-11-30T11:05:00Z"))))
        assertEquals("No limits", status(AccountUsage("Work", state = AccountState.Ok)))
        assertNull(status(AccountUsage("Work", state = AccountState.Ok, windows = listOf(UsageWindow("Weekly", 40)))))
        assertEquals("Usage not reported", accountStatus(AccountUsage("Work", state = AccountState.Ok), claude.copy(unreported = true), clock))
    }

    @Test
    fun aLimitedSessionSaysUntilWhenRatherThanWhatItsProviderSaid() {
        val clock = clock("2026-11-30T09:00:00Z")
        val session = Session("s", failure = "Session limit reached", limit = SessionLimit(at("2026-11-30T11:05:00Z")))
        assertEquals("Out of usage until 11:05", problemText(session, clock))
        assertEquals("Session limit reached", problemText(session.copy(limit = null), clock))
        assertNull(problemText(session.copy(failure = null), clock))
    }

    @Test
    fun aStoppedConversationOffersTheOneAccountWithUsageLeftByName() {
        val clock = clock("2026-11-30T09:00:00Z")
        val wait = LimitWait(LimitWaitState.Ended, until = at("2026-11-30T11:05:00Z"), account = "Work", ready = listOf("Home"))
        val notice = limitNotice(wait, "Claude Code", allowed = true, clock)
        assertEquals("This conversation ran out of usage. Home has usage left. This conversation won’t continue by itself.", notice.text)
        assertEquals(listOf("Carry on with Home", "Continue by itself again"), notice.offers.map { it.label })
        assertEquals(LimitWaitChange.Start, notice.offers.first().change)
        val warning = startWarning(wait, "Fix the totals", "Claude Code")
        assertTrue(warning.startsWith("“Fix the totals” moves to Home, and the same conversation goes on there."), warning)
        assertFalse("already" in warning)
        assertTrue("already" in startWarning(wait, "Fix the totals", "Claude Code", unsure = true))
        // Several are for the computer to choose among, so none is promised.
        val two = wait.copy(ready = listOf("Home", "Side"))
        assertEquals("Start now", limitNotice(two, "Claude Code", allowed = true, clock).offers.first().label)
        assertTrue("Home or Side" in startWarning(two, "Fix the totals", "Claude Code"))
    }

    @Test
    fun aWaitingConversationSaysWhenItGoesOn() {
        val wait = LimitWait(LimitWaitState.Waiting, until = at("2026-11-30T23:30:00Z"), account = "Work")
        val berlin = clock("2026-11-30T21:00:00Z", hours = 1)
        assertEquals(
            "Every Codex account is out of usage. Continues by itself tomorrow at 00:30, when Work resets.",
            limitNotice(wait, "Codex", allowed = true, berlin).text,
        )
        // A phone that isn't told the accounts can't say every one is out, nor change anything.
        val told = limitNotice(wait.copy(account = null), "Codex", allowed = false, berlin)
        assertEquals("This conversation ran out of usage. Continues by itself tomorrow at 00:30, when it resets.", told.text)
        assertTrue(told.offers.isEmpty())
        // The reset came while the notice showed.
        assertEquals(
            "Usage is due back. Continues by itself in a moment.",
            limitNotice(wait, "Codex", allowed = true, clock("2026-11-30T23:31:00Z")).text,
        )
    }

    private companion object {
        const val HOUR = 3_600_000
    }
}
