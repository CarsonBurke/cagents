package dev.cagents.mobile

import dev.cagents.mobile.client.AgentAlert
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AlertKind
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.PostedAlert
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestSummary
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WaitingFor
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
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
        assertEquals(AgentAlerts.seenKey(sessions[0]), alerts[0].key)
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

    /** Its notice comes after the list says it waits, and may be read on the computer first. */
    @Test
    fun aSavedRequestAlertsOnceHoweverItIsHeardOf() {
        val says = "Decide on your computer: Save the command “Release notes”"
        val waiting = session("s", Activity.Waiting, 1).copy(waitingFor = WaitingFor.Approval, savedRequest = says)
        val notice = Notice(id = "n1", kind = NoticeKind.Waiting, asks = true, title = "Agent needs your attention", session = "s", preview = says, request = RequestKind.Approval)
        fun alert(session: Session, vararg notices: Notice) = AgentAlerts.of(listOf(session), notices.toList()).single()
        val listed = alert(waiting)
        val both = alert(waiting, notice)
        val worked = alert(waiting.copy(activeAt = 2))
        for (alert in listOf(listed, both)) {
            assertEquals(Ask.Approval, alert.entry.ask)
            assertEquals(says, alert.entry.detail)
            // Nothing here answers it.
            assertNull(alert.entry.request)
        }
        for ((before, after) in listOf(listed to both, both to worked)) {
            val plan = AgentAlerts.plan(listOf(after), posted = listOf(PostedAlert("s", before.key)), shown = setOf(before.key))
            assertEquals(listOf(false), plan.post.map { it.alerting })
        }
        // Decided, it asks nothing.
        assertTrue(AgentAlerts.of(listOf(session("s", Activity.Idle, 1)), listOf(notice)).isEmpty())
        val another = alert(waiting.copy(savedRequest = "Decide on your computer: Save the command “Deploy”"))
        val plan = AgentAlerts.plan(listOf(another), posted = listOf(PostedAlert("s", both.key)), shown = setOf(both.key))
        assertEquals(listOf(true), plan.post.map { it.alerting })
    }

    @Test
    fun aSavedRequestAlertsOnceThoughItsProviderAsksMeanwhile() {
        val saved = session("s", Activity.Waiting, 1).copy(waitingFor = WaitingFor.Approval, savedRequest = "Decide on your computer: Save the command “Deploy”")
        val asks = { request: String -> session("s", Activity.Waiting, 1, approval(request)) }
        var posted = emptyList<PostedAlert>()
        var shown = emptySet<String>()
        fun alerts(session: Session): List<Boolean> {
            val plan = AgentAlerts.plan(AgentAlerts.of(listOf(session), emptyList()), posted, shown)
            posted = plan.post.map { PostedAlert(it.alert.session, it.alert.key) }
            shown = plan.shown
            return plan.post.map { it.alerting }
        }
        assertEquals(listOf(true), alerts(saved))
        assertEquals(listOf(true), alerts(asks("r1")))
        assertEquals(listOf(false), alerts(saved))
        assertEquals(listOf(true), alerts(asks("r2")))
        // Swiped away, it stays away.
        posted = emptyList()
        assertEquals(emptyList(), alerts(saved))
        // Once nothing waits, the same asked again is new.
        assertEquals(emptyList(), alerts(session("s", Activity.Idle, 1)))
        assertEquals(emptySet(), shown)
        assertEquals(listOf(true), alerts(saved))
    }

    private fun alertFor(session: String, request: String) =
        AgentAlerts.of(listOf(session(session, Activity.Waiting, 1, approval(request))), emptyList()).single()

    @Test
    fun aNewAlertMakesASound() {
        val alert = alertFor("s", "r1")
        val plan = AgentAlerts.plan(listOf(alert), posted = emptyList(), shown = emptySet())
        assertEquals(listOf(true), plan.post.map { it.alerting })
        assertEquals(setOf(alert.key), plan.shown)
    }

    @Test
    fun aWakePostsSeenAndUnseenRequestsButOnlyAlertsForTheUnseenOne() {
        val seen = session("seen", Activity.Waiting, 3, approval("r1"))
        val unseen = session("unseen", Activity.Waiting, 2, approval("r1"))
        val sessions = listOf(seen, unseen)
        val alerts = AgentAlerts.of(sessions, listOf(waiting("n1", "seen")))
        val plan = AgentAlerts.plan(
            alerts, posted = emptyList(), shown = emptySet(), seenInApp = setOfNotNull(AgentAlerts.seenKey(seen)),
        )

        assertEquals(mapOf("seen" to false, "unseen" to true), plan.post.associate { it.alert.session to it.alerting })
    }

    @Test
    fun aNewRequestReplacingOneSeenInAttentionStillAlerts() {
        val original = session("s", Activity.Waiting, 1, approval("r1"))
        val notices = listOf(waiting("old-notice", "s"))
        val card = AttentionInbox.of(listOf(original), notices).needsYou.single()
        val seen = setOfNotNull(AgentAlerts.seenKey(card))
        val replacement = original.copy(request = approval("r2"))

        val same = AgentAlerts.plan(
            AgentAlerts.of(listOf(original), emptyList()), posted = emptyList(), shown = emptySet(), seenInApp = seen,
        )
        val next = AgentAlerts.plan(
            AgentAlerts.of(listOf(replacement), notices), posted = emptyList(), shown = emptySet(), seenInApp = seen,
        )

        assertEquals(listOf(false), same.post.map { it.alerting })
        assertEquals(listOf(true), next.post.map { it.alerting })
    }

    @Test
    fun aReplacementWithTheSameProviderIdAlertsAfterAQuietPost() {
        val original = session("s", Activity.Waiting, 1, approval("r1"))
        val seen = setOfNotNull(AgentAlerts.seenKey(original))
        val first = AgentAlerts.plan(AgentAlerts.of(listOf(original), emptyList()), emptyList(), emptySet(), seen)
        val posted = PostedAlert("s", first.post.single().alert.key)
        val replacement = original.copy(request = approval("r1").copy(token = "new-token"))
        val alerts = AgentAlerts.of(listOf(replacement), emptyList())

        assertEquals(listOf(false), first.post.map { it.alerting })
        assertEquals(listOf(true), AgentAlerts.plan(alerts, listOf(posted), first.shown, seen).post.map { it.alerting })
        assertEquals(listOf(true), AgentAlerts.plan(alerts, emptyList(), first.shown, seen).post.map { it.alerting })
    }

    @Test
    fun anUpgradeDoesNotAlertAgainForARequestAlreadyInTheShadeOrDismissed() {
        val alert = alertFor("s", "r1")
        val legacy = setOf("request/r1")
        val posted = AgentAlerts.plan(listOf(alert), listOf(PostedAlert("s", "request/r1")), legacy)
        val dismissed = AgentAlerts.plan(listOf(alert), emptyList(), legacy)

        assertEquals(listOf(false), posted.post.map { it.alerting })
        assertTrue(dismissed.post.isEmpty())
        assertEquals(setOf(alert.key), dismissed.shown)
        assertEquals(setOf(alert.key), AgentAlerts.retainShown(listOf(alert), legacy))
    }

    @Test
    fun aSeenNoticeIsQuietAndItsReplacementAlerts() {
        val sessions = listOf(session("s", Activity.Idle, 1))
        val notices = listOf(failed("n1", "s"))
        val card = AttentionInbox.of(sessions, notices).failed.single()
        val seen = setOfNotNull(AgentAlerts.seenKey(card))

        val same = AgentAlerts.plan(AgentAlerts.of(sessions, notices), emptyList(), emptySet(), seen)
        val next = AgentAlerts.plan(AgentAlerts.of(sessions, listOf(failed("n2", "s"))), emptyList(), emptySet(), seen)

        assertEquals(listOf(false), same.post.map { it.alerting })
        assertEquals(listOf(true), next.post.map { it.alerting })
    }

    @Test
    fun aNoticeCannotIdentifyAnUnnamedRequestWhenTheWatchesDisagree() {
        val original = session("s", Activity.Waiting, 1, approval("r1"))
        val notice = waiting("n1", "s")
        val seenNotice = AttentionInbox.of(listOf(original.copy(request = null)), listOf(notice)).needsYou.single()
        val unknown = original.copy(request = approval("r2").copy(id = null, token = null))
        val card = AttentionInbox.of(listOf(unknown), listOf(notice)).needsYou.single()
        val alerts = AgentAlerts.of(listOf(unknown), listOf(notice))
        val seen = setOfNotNull(AgentAlerts.seenKey(seenNotice))

        assertNull(AgentAlerts.seenKey(unknown))
        assertNull(AgentAlerts.seenKey(card))
        assertEquals(listOf(true), AgentAlerts.plan(alerts, emptyList(), emptySet(), seen).post.map { it.alerting })
    }

    @Test
    fun aWaitingRowDoesNotSilenceAMessageFromTheSameSession() {
        val session = session("s", Activity.Waiting, 1, approval("r1"))
        val notice = Notice(id = "n1", kind = NoticeKind.MessageReceived, session = "s")
        val seen = setOfNotNull(AgentAlerts.seenKey(session))
        val plan = AgentAlerts.plan(AgentAlerts.of(listOf(session), listOf(notice)), emptyList(), emptySet(), seen)

        assertEquals(listOf(true), plan.post.map { it.alerting })
    }

    @Test
    fun aMessageToAWaitingSessionKeepsItsNotificationOnTheRequest() {
        val session = session("s", Activity.Waiting, 1, approval("r1"))
        val request = AgentAlerts.of(listOf(session), listOf(waiting("w", "s"))).single()
        assertEquals(Ask.Approval, request.entry.ask)

        val notices = listOf(Notice(id = "m", kind = NoticeKind.MessageReceived, session = "s"), waiting("w", "s"))
        val alert = AgentAlerts.of(listOf(session), notices).single()
        // The notification still says what to approve, so the lock screen's
        // "An agent needs you" leads to the approval, and alerts again for
        // the message it adds.
        assertEquals(Ask.Approval, alert.entry.ask)
        assertEquals("Bash: cargo test", alert.entry.detail)
        val plan = AgentAlerts.plan(listOf(alert), listOf(PostedAlert("s", request.key)), setOf(request.key))
        assertEquals(listOf(true), plan.post.map { it.alerting })
        // Seen in the app as the card that shows both, it doesn't.
        val seen = setOfNotNull(AgentAlerts.seenKey(alert.entry))
        assertEquals(listOf(false), AgentAlerts.plan(listOf(alert), emptyList(), emptySet(), seen).post.map { it.alerting })
    }

    @Test
    fun aMessageGoingAwayDoesNotAlertForTheRequestAgain() {
        val session = session("s", Activity.Waiting, 1, approval("r1"))
        val withMessage = AgentAlerts.of(listOf(session), listOf(Notice(id = "m", kind = NoticeKind.MessageReceived, session = "s"), waiting("w", "s"))).single()
        val alone = AgentAlerts.of(listOf(session), listOf(waiting("w", "s"))).single()

        // Showing with the message, it updates quietly to the request alone.
        val posted = AgentAlerts.plan(listOf(alone), listOf(PostedAlert("s", withMessage.key)), setOf(withMessage.key))
        assertEquals(listOf(false), posted.post.map { it.alerting })
        // Swiped away with the message, it stays away.
        assertTrue(AgentAlerts.plan(listOf(alone), emptyList(), setOf(withMessage.key)).post.isEmpty())
        // Seen in the app with the message, it posts quietly.
        val seen = setOfNotNull(AgentAlerts.seenKey(withMessage.entry))
        assertEquals(listOf(false), AgentAlerts.plan(listOf(alone), emptyList(), emptySet(), seen).post.map { it.alerting })
    }

    private fun waiting(id: String, session: String) =
        Notice(id = id, kind = NoticeKind.Waiting, session = session, request = RequestKind.Approval)

    @Test
    fun theSameRequestUpdatesQuietly() {
        val alert = alertFor("s", "r1")
        val plan = AgentAlerts.plan(listOf(alert), listOf(PostedAlert("s", alert.key)), setOf(alert.key))
        assertEquals(listOf(false), plan.post.map { it.alerting })
    }

    @Test
    fun aNewRequestInTheSameSessionAlertsAgain() {
        val old = alertFor("s", "r1")
        val alert = alertFor("s", "r2")
        val plan = AgentAlerts.plan(listOf(alert), listOf(PostedAlert("s", old.key)), setOf(old.key))
        assertEquals(listOf(true), plan.post.map { it.alerting })
        assertEquals(setOf(alert.key), plan.shown)
    }

    @Test
    fun aSwipedAwayAlertStaysAwayUntilItsSessionAsksAgain() {
        val alert = alertFor("s", "r1")
        val swiped = AgentAlerts.plan(listOf(alert), posted = emptyList(), shown = setOf(alert.key))
        assertTrue(swiped.post.isEmpty())
        assertEquals(setOf(alert.key), swiped.shown)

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

    @Test
    fun onlyAlertsNotSeenInTheAppAreForALockedPhone() {
        val first = alertFor("s", "r1").key
        val other = alertFor("t", "r2").key
        assertEquals(setOf("t"), AgentAlerts.unseen(mapOf("s" to first, "t" to other), seen = setOf(first)))
        // A new request in the same session is new to the person.
        assertEquals(setOf("s"), AgentAlerts.unseen(mapOf("s" to alertFor("s", "r3").key), seen = setOf(first)))
    }

    @Test
    fun aSeenRequestStaysSeenOnceItsMessagesAreGone() {
        val request = alertFor("s", "r1").key
        val withMessage = "$request+notice/n1"
        assertTrue(AgentAlerts.unseen(mapOf("s" to request), seen = setOf(withMessage)).isEmpty())
        assertEquals(setOf(withMessage), AgentAlerts.retainSeen(setOf(withMessage, "notice/gone"), listOf(request)))
        // One that came after it was seen is new.
        assertEquals(setOf("s"), AgentAlerts.unseen(mapOf("s" to withMessage), seen = setOf(request)))
    }

    @Test
    fun aFailedAnswerIsNewThoughItsRequestWasSeen() {
        val request = alertFor("s", "r1").key
        val other = alertFor("t", "r2").key
        val seen = AgentAlerts.unsee(setOf("$request+notice/n1", other), request)
        assertEquals(setOf("s"), AgentAlerts.unseen(mapOf("s" to request, "t" to other), seen))
    }

    @Test
    fun whatWasSeenInTheAppBeforeItsAlertCameIsSeenOnce() {
        val alert = alertFor("s", "r1")
        val plan = AgentAlerts.plan(listOf(alert), posted = emptyList(), shown = emptySet())
        val seenInApp = setOf(alert.key)
        assertEquals(setOf(alert.key), AgentAlerts.seenBefore(plan.post, posted = emptyList(), seenInApp))
        // Showing already, it may have more to say since, such as a failed answer.
        assertTrue(AgentAlerts.seenBefore(plan.post, listOf(PostedAlert("s", alert.key)), seenInApp).isEmpty())
        assertTrue(AgentAlerts.seenBefore(plan.post, emptyList(), seenInApp = emptySet()).isEmpty())
    }
}
