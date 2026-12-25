package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.alertText
import dev.cagents.mobile.client.AgentAlerts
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
