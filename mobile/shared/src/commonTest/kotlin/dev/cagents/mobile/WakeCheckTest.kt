package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.Glance
import dev.cagents.mobile.client.WakeCheck
import dev.cagents.mobile.client.WakeKind
import dev.cagents.mobile.client.WakeLedger
import dev.cagents.mobile.client.WakeLedgerStore
import dev.cagents.mobile.client.glance
import dev.cagents.mobile.client.onOwnConnection
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Welcome
import kotlinx.coroutines.async
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds

class WakeCheckTest {
    @Test
    fun aWakeSaysOnlyItsKind() {
        assertEquals(WakeKind.Needed, WakeKind.of("n:Zm9v"))
        assertEquals(WakeKind.Finished, WakeKind.of("d:YmFy"))
        assertEquals(WakeKind.Cleared, WakeKind.of("c:YmF6"))
        assertEquals(null, WakeKind.of("x:later"))
        assertEquals(null, WakeKind.of(""))
    }

    @Test
    fun theLedgerRemembersWhetherAWakeSinceTheLastCheckNeedsYou() {
        val needed = WakeLedger().woken(WakeKind.Needed).woken(WakeKind.Finished)
        assertTrue(needed.pending)
        assertTrue(needed.needsYou)

        val checked = needed.checked(through = 1)
        assertTrue(checked.pending)
        // The wake that needed you was checked; the one since only says something finished.
        assertFalse(checked.needsYou)
        assertFalse(checked.checked(through = 2).pending)
        // An older check finishing late doesn't undo a newer one.
        assertEquals(2, checked.checked(through = 2).checked(through = 1).checkedThrough)
    }

    @Test
    fun checksKeepTheirDistance() {
        val ledger = WakeLedger(lastCheckAt = 1_000)
        assertEquals(Duration.ZERO, WakeLedger().waitBeforeCheck(now = 1_000, gap = 10.seconds))
        assertEquals(7.seconds, ledger.waitBeforeCheck(now = 4_000, gap = 10.seconds))
        assertEquals(Duration.ZERO, ledger.waitBeforeCheck(now = 11_000, gap = 10.seconds))
        // A clock set back doesn't hold checks off.
        assertEquals(Duration.ZERO, ledger.waitBeforeCheck(now = 500, gap = 10.seconds))
    }

    private class Ledger(var value: WakeLedger = WakeLedger()) : WakeLedgerStore {
        override fun update(change: (WakeLedger) -> WakeLedger): WakeLedger = change(value).also { value = it }
    }

    private val welcome = Welcome(api = 1, serverVersion = "0.2.3")
    private val glanced = Glance(welcome, emptyList(), emptyList())

    /** A [WakeCheck] on a fake clock that [sleep] moves. */
    private class Rig(val ledger: Ledger, var foreground: Boolean = false, var live: Boolean = true) {
        var clock = 100_000L
        val slept = mutableListOf<Duration>()
        var looks = 0
        var shown = 0
        var unknown = 0
        var unknownInApp = 0
        var shownLive = 0
        var onLook: (Int) -> Unit = {}
        var fails = false
        var failure: Exception = ConnectFailure.Network("unreachable")

        /** Whether the app's live connection still is by the time what it holds is shown. */
        var holds = true

        fun check(glance: Glance, retrying: Boolean = false) = WakeCheck(
            ledger = ledger,
            look = {
                looks++
                onLook(looks)
                clock += 2_000
                if (fails) throw failure
                glance
            },
            show = { shown++ },
            showUnknown = { inApp -> if (inApp) unknownInApp++ else unknown++ },
            showLive = { holds.also { if (it) shownLive++ } },
            inForeground = { foreground },
            live = { live },
            now = { clock },
            sleep = { slept += it; clock += it.inWholeMilliseconds },
            retrying = retrying,
        )
    }

    @Test
    fun aWakeIsCheckedOnce() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)))
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(1, rig.looks)
        assertEquals(1, rig.shown)
        assertFalse(rig.ledger.value.pending)
        assertEquals(100_000L, rig.ledger.value.lastCheckAt)
    }

    @Test
    fun aWakeDuringACheckIsCheckedAgainAfterTheGap() = runTest {
        val ledger = Ledger(WakeLedger().woken(WakeKind.Finished))
        val rig = Rig(ledger)
        rig.onLook = { look -> if (look == 1) ledger.update { it.woken(WakeKind.Needed) } }
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(2, rig.looks)
        // The first check took two seconds; the second waits out the rest of the ten.
        assertEquals(listOf(8.seconds), rig.slept)
        assertFalse(ledger.value.pending)
    }

    @Test
    fun wakesThatKeepComingRunAgainLaterRatherThanBeDropped() = runTest {
        val ledger = Ledger(WakeLedger().woken(WakeKind.Needed))
        val rig = Rig(ledger)
        rig.onLook = { ledger.update { it.woken(WakeKind.Needed) } }
        val outcome = rig.check(glanced).run()
        assertEquals(3, rig.looks)
        assertEquals(WakeCheck.Outcome.Later(8.seconds), outcome)
        assertTrue(ledger.value.pending)
    }

    @Test
    fun aCheckTooSoonAfterTheLastWaitsOutTheGap() = runTest {
        val rig = Rig(Ledger(WakeLedger(lastCheckAt = 97_000).woken(WakeKind.Needed)))
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(listOf(7.seconds), rig.slept)
        assertEquals(1, rig.looks)
        // Another run the same burst queued finds nothing left, and queues none.
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(1, rig.looks)
    }

    @Test
    fun theAppInTheForegroundChecksNothing() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), foreground = true)
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(0, rig.looks)
        assertFalse(rig.ledger.value.pending)
    }

    @Test
    fun theOpenAppThatCantReachTheComputerStillChecks() = runTest {
        // Retrying from a network that can't reach the computer, the app
        // shows nothing current: a wake marked checked here would be lost.
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), foreground = true, live = false)
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(1, rig.looks)
        assertEquals(1, rig.shown)
        assertFalse(rig.ledger.value.pending)
    }

    @Test
    fun aFailedCheckAfterAWakeThatNeedsYouSaysSoWithoutDetail() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), live = false).apply { fails = true }
        assertEquals(WakeCheck.Outcome.Failed, rig.check(glanced).run())
        assertEquals(1, rig.unknown)
        assertEquals(0, rig.shown)
        assertTrue(rig.ledger.value.pending)

        // Trying again says it no more, until it finds which.
        assertEquals(WakeCheck.Outcome.Failed, rig.check(glanced, retrying = true).run())
        assertEquals(1, rig.unknown)
        rig.fails = false
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced, retrying = true).run())
        assertEquals(1, rig.shown)
        assertFalse(rig.ledger.value.pending)
    }

    @Test
    fun aFailedCheckAfterSomethingFinishedOrWasDealtWithIsTriedAgain() = runTest {
        for (kind in listOf(WakeKind.Finished, WakeKind.Cleared)) {
            val rig = Rig(Ledger(WakeLedger().woken(kind)), live = false).apply { fails = true }
            assertEquals(WakeCheck.Outcome.Failed, rig.check(glanced).run())
            assertEquals(0, rig.unknown + rig.shown)
            rig.fails = false
            assertEquals(WakeCheck.Outcome.Done, rig.check(glanced, retrying = true).run())
            assertEquals(1, rig.shown)
            // And only until it has worked.
            assertEquals(WakeCheck.Outcome.Done, rig.check(glanced, retrying = true).run())
            assertEquals(2, rig.looks)
        }
    }

    @Test
    fun aBurstOfWakesFailsOnce() = runTest {
        val ledger = Ledger(WakeLedger().woken(WakeKind.Needed).woken(WakeKind.Cleared))
        val rig = Rig(ledger, live = false).apply { fails = true }
        assertEquals(WakeCheck.Outcome.Failed, rig.check(glanced).run())
        // The check the second wake queued has nothing to add.
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(1, rig.looks)

        // One that comes later is checked itself, and doesn't say again that an agent needs you.
        ledger.update { it.woken(WakeKind.Cleared) }
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced, retrying = true).run())
        assertEquals(1, rig.looks)
        assertEquals(WakeCheck.Outcome.Failed, rig.check(glanced).run())
        assertEquals(2, rig.looks)
        assertEquals(1, rig.unknown)
    }

    @Test
    fun aFailureOnlyThePersonCanMendIsntTriedAgain() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), live = false).apply { fails = true }
        rig.failure = ConnectFailure.Unauthorized("refused")
        assertEquals(WakeCheck.Outcome.Done, rig.check(glanced).run())
        assertEquals(1, rig.unknown)
        assertFalse(rig.ledger.value.pending)
    }

    @Test
    fun aLiveConnectionThatClosesBeforeItShowsIsNone() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), live = true).apply { fails = true }
        rig.holds = false
        assertEquals(WakeCheck.Outcome.Failed, rig.check(glanced).run())
        assertEquals(1, rig.unknown)
    }

    @Test
    fun aFailedCheckWhileTheOpenAppCantReachTheComputerSaysSoForTheOpenApp() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), foreground = true, live = false)
        rig.fails = true
        rig.check(glanced).run()
        assertEquals(0, rig.unknown)
        assertEquals(1, rig.unknownInApp)
    }

    @Test
    fun aFailedCheckShowsWhatTheAppsLiveConnectionHolds() = runTest {
        // In the background, still connected for a while: what the app holds is current.
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), live = true).apply { fails = true }
        rig.check(glanced).run()
        assertEquals(1, rig.shownLive)
        assertEquals(0, rig.unknown + rig.unknownInApp)
    }

    @Test
    fun aCheckThatFailsAsTheOpenAppConnectsLeavesItToTheApp() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Needed)), foreground = true, live = false)
        rig.onLook = { rig.live = true }
        rig.fails = true
        rig.check(glanced).run()
        assertEquals(0, rig.shownLive + rig.unknown + rig.unknownInApp)
    }

    @Test
    fun aFailedCheckAfterAFinishedRunStaysQuiet() = runTest {
        val rig = Rig(Ledger(WakeLedger().woken(WakeKind.Finished))).apply { fails = true }
        rig.check(glanced).run()
        assertEquals(0, rig.unknown)
    }

    @Test
    fun aCallOnItsOwnConnectionFollowsTheWelcomeAndHangsUp() = runTest {
        val bridge = FakeBridge()
        val calling = async {
            onOwnConnection(bridge, "cagents-android", "1.0") { welcome, call ->
                call(Call.Ping)
                welcome.serverVersion
            }
        }
        val connection = bridge.acceptWelcomed()
        val request = connection.next()
        assertEquals("ping", request.op)
        connection.ok(request)
        assertEquals("0.2.3", calling.await())
        assertTrue(connection.isClosedByClient())
        assertEquals(1, bridge.opens)
    }

    @Test
    fun aCallTheComputerNeverAnswersFails() = runTest {
        val bridge = FakeBridge()
        val calling = async {
            runCatching { onOwnConnection(bridge, "cagents-android", "1.0") { _, call -> call(Call.Ping) } }
        }
        val connection = bridge.acceptWelcomed()
        connection.next()
        connection.hangUp()
        assertIs<ConnectionLost>(calling.await().exceptionOrNull())

        val silent = FakeBridge().apply { hangs = 1 }
        assertFailsWith<ConnectFailure.Network> {
            onOwnConnection(silent, "cagents-android", "1.0", timeout = 500.milliseconds) { _, call -> call(Call.Ping) }
        }
    }

    @Test
    fun aGlanceReadsTheListsOnItsOwnConnectionAndHangsUp() = runTest {
        val bridge = FakeBridge()
        val looking = async { glance(bridge, "cagents-android", "1.0") }
        val connection = bridge.acceptWelcomed()
        connection.ok(connection.expect("sessions.watch"))
        connection.send("""{"type":"event","event":"sessions","data":{"sessions":[{"id":"s1","activity":"waiting"}]}}""")
        connection.ok(connection.expect("notifications.watch"))
        connection.send("""{"type":"event","event":"notifications","data":{"notices":[{"id":"n1","kind":"failed","session":"s1"}]}}""")
        val seen = looking.await()
        assertEquals("0.2.3", seen.welcome.serverVersion)
        assertEquals(listOf(Activity.Waiting), seen.sessions.map { it.activity })
        assertEquals(listOf("n1"), seen.notices.map { it.id })
        assertTrue(connection.isClosedByClient())
        assertEquals(1, bridge.opens)
    }

    @Test
    fun aGlanceSurvivesATransportThatThrowsOnceItHangsUp() = runTest {
        val bridge = FakeBridge()
        val looking = async { glance(bridge, "cagents-android", "1.0") }
        val connection = bridge.acceptWelcomed().apply { closingFailsReads = true }
        connection.ok(connection.expect("sessions.watch"))
        connection.send("""{"type":"event","event":"sessions","data":{"sessions":[{"id":"s1","activity":"waiting"}]}}""")
        connection.ok(connection.expect("notifications.watch"))
        connection.send("""{"type":"event","event":"notifications","data":{"notices":[]}}""")
        assertEquals(listOf("s1"), looking.await().sessions.map { it.id })
        assertTrue(connection.isClosedByClient())
    }

    @Test
    fun aGlanceTheComputerHangsUpOnFails() = runTest {
        val bridge = FakeBridge()
        val looking = async { runCatching { glance(bridge, "cagents-android", "1.0") } }
        val connection = bridge.acceptWelcomed()
        connection.expect("sessions.watch")
        connection.hangUp()
        assertTrue(looking.await().isFailure)
    }

    @Test
    fun aGlanceGivesUpOnASilentComputer() = runTest {
        val bridge = FakeBridge().apply { hangs = 1 }
        assertFailsWith<ConnectFailure.Network> { glance(bridge, "cagents-android", "1.0", timeout = 500.milliseconds) }
    }
}
