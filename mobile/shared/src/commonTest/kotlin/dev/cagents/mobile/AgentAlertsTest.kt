package dev.cagents.mobile

import dev.cagents.mobile.client.AgentAlert
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AlertKind
import dev.cagents.mobile.client.PostedAlert
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestSummary
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class AgentAlertsTest {
    private fun session(id: String, activity: Activity, at: Long = 0, request: RequestSummary? = null) =
        Session(id = id, lineage = "L$id", activity = activity, activeAt = at, request = request)

    private fun approval(id: String) = RequestSummary(RequestKind.Approval, "Bash: cargo test", id = id, token = "t-$id")

    private fun failed(id: String, session: String) = Notice(id = id, kind = NoticeKind.Failed, title = "Failed", session = session, preview = "tests failed")

    @Test
    fun oneAlertForEachSessionThatNeedsYouAndEachFailedRun() {
        val sessions = listOf(
            session("asks", Activity.Waiting, 3, approval("r1")),
            session("broke", Activity.Idle, 2),
            session("done", Activity.Idle, 1),
            session("busy", Activity.Working, 4),
        )
        val notices = listOf(
            failed("n1", "broke"),
            Notice(id = "n2", kind = NoticeKind.Succeeded, title = "Done", session = "done"),
        )
        val alerts = AgentAlerts.of(sessions, notices)
        assertEquals(
            listOf("asks" to AlertKind.NeedsYou, "broke" to AlertKind.Failed),
            alerts.map { it.session to it.kind },
        )
        assertEquals("request/r1", alerts[0].key)
        assertEquals("notice/n1", alerts[1].key)
        assertEquals("Bash: cargo test", alerts[0].entry.detail)
    }

    @Test
    fun aSessionWaitingOnYouIsNotAlsoAFailure() {
        val sessions = listOf(session("s", Activity.Waiting, 1, approval("r1")))
        val alerts = AgentAlerts.of(sessions, listOf(failed("n1", "s")))
        assertEquals(listOf(AlertKind.NeedsYou), alerts.map { it.kind })
    }

    @Test
    fun aSessionTheComputerNoLongerListsHasNoAlert() {
        assertTrue(AgentAlerts.of(emptyList(), listOf(failed("n1", "gone"))).isEmpty())
    }

    private fun alertFor(session: String, request: String) =
        AgentAlerts.of(listOf(session(session, Activity.Waiting, 1, approval(request))), emptyList()).single()

    @Test
    fun aNewAlertMakesASound() {
        val alert = alertFor("s", "r1")
        val plan = AgentAlerts.plan(listOf(alert), posted = emptyList(), shown = emptySet())
        assertEquals(listOf(true), plan.post.map { it.alerting })
        assertEquals(setOf("request/r1"), plan.shown)
    }

    @Test
    fun theSameRequestUpdatesQuietly() {
        val alert = alertFor("s", "r1")
        val plan = AgentAlerts.plan(listOf(alert), listOf(PostedAlert("s", "request/r1")), setOf("request/r1"))
        assertEquals(listOf(false), plan.post.map { it.alerting })
    }

    @Test
    fun aNewRequestInTheSameSessionAlertsAgain() {
        val alert = alertFor("s", "r2")
        val plan = AgentAlerts.plan(listOf(alert), listOf(PostedAlert("s", "request/r1")), setOf("request/r1"))
        assertEquals(listOf(true), plan.post.map { it.alerting })
        assertEquals(setOf("request/r2"), plan.shown)
    }

    @Test
    fun aSwipedAwayAlertStaysAwayUntilItsSessionAsksAgain() {
        val swiped = AgentAlerts.plan(listOf(alertFor("s", "r1")), posted = emptyList(), shown = setOf("request/r1"))
        assertTrue(swiped.post.isEmpty())
        assertEquals(setOf("request/r1"), swiped.shown)

        val asksAgain = AgentAlerts.plan(listOf(alertFor("s", "r2")), posted = emptyList(), shown = swiped.shown)
        assertEquals(listOf(true), asksAgain.post.map { it.alerting })
    }

    @Test
    fun whatNoLongerNeedsYouIsTakenDownAndForgotten() {
        val plan = AgentAlerts.plan(
            emptyList<AgentAlert>(),
            listOf(PostedAlert("s", "request/r1"), PostedAlert("t", "notice/n1")),
            setOf("request/r1", "notice/n1"),
        )
        assertEquals(listOf("s", "t"), plan.cancel)
        assertTrue(plan.post.isEmpty())
        assertTrue(plan.shown.isEmpty())
    }
}
