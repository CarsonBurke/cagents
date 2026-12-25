package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.alertText
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.PostedAlert
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.SessionLimit
import kotlin.test.Test
import kotlin.test.assertEquals

class AlertTextTest {
    private val idle = Session(id = "s", activity = Activity.Idle)

    private fun texts(session: Session, vararg notices: Notice) =
        AgentAlerts.of(listOf(session), notices.toList()).map(::alertText)

    private fun ended(kind: NoticeKind, preview: String? = null, outOfUsage: Boolean = false) =
        Notice(id = "n", kind = kind, session = "s", preview = preview, outOfUsage = outOfUsage)

    @Test
    fun aRunAUsageLimitEndedSaysSoAsTheDesktopDoes() {
        val says = "You\u2019ve hit your weekly limit"
        assertEquals(listOf("Out of usage: $says"), texts(idle, ended(NoticeKind.Failed, says, outOfUsage = true)))
        // With message previews off.
        assertEquals(listOf("Out of usage"), texts(idle, ended(NoticeKind.Failed, outOfUsage = true)))
    }

    /** It tells of the limit only with the session, as the notice reads as any failure. */
    @Test
    fun anOlderComputersLimitIsReadFromTheSession() {
        val limited = idle.copy(failure = "Usage limit reached", limit = SessionLimit(resetsAt = 1))
        assertEquals(listOf("Out of usage: Usage limit reached"), texts(limited, ended(NoticeKind.Failed)))
    }

    /** Its session can list the limit only after the notice, which corrects the words without a second sound. */
    @Test
    fun aLimitThatArrivesLaterChangesTheWordsSilently() {
        val notices = listOf(ended(NoticeKind.Failed))
        val first = AgentAlerts.plan(AgentAlerts.of(listOf(idle), notices), posted = emptyList(), shown = emptySet())
        val alert = first.post.single()
        assertEquals("Failed" to true, alertText(alert.alert) to alert.alerting)

        val limited = idle.copy(failure = "Usage limit reached", limit = SessionLimit(resetsAt = 1))
        val later = AgentAlerts.plan(
            AgentAlerts.of(listOf(limited), notices),
            posted = listOf(PostedAlert(alert.alert.session, alert.alert.key)),
            shown = first.shown,
        ).post.single()
        assertEquals("Out of usage: Usage limit reached" to false, alertText(later.alert) to later.alerting)
    }

    @Test
    fun anyOtherFailureStillSaysFailed() {
        assertEquals(listOf("Failed: Tests failed"), texts(idle, ended(NoticeKind.Failed, "Tests failed")))
        assertEquals(listOf("Failed"), texts(idle, ended(NoticeKind.Failed)))
        // Signed out, which the desktop calls a failed run too.
        assertEquals(listOf("Failed: Not logged in"), texts(idle, ended(NoticeKind.Failed, "Not logged in")))
    }

    @Test
    fun aRunStoppedOrStillStartingPostsNothing() {
        for (kind in listOf(NoticeKind.Cancelled, NoticeKind.Interrupted, NoticeKind.NotResumed)) {
            assertEquals(emptyList(), texts(idle, ended(kind)), kind.name)
        }
        assertEquals(emptyList(), texts(idle.copy(activity = Activity.Working)))
        assertEquals(emptyList(), texts(idle))
    }
}
