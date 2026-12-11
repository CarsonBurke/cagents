package dev.cagents.mobile

import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.SettledOutcome
import dev.cagents.mobile.client.SettledRequest
import dev.cagents.mobile.client.TranscriptRow
import dev.cagents.mobile.client.transcriptRows
import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestField
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.Role
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/** What the transcript keeps of a request the phone answered (#6850). */
class SettledRequestTest {
    private val replay = PendingRequest(
        id = "r1",
        kind = RequestKind.Approval,
        title = "Claude: Bash",
        description = "Replay last night's failed deliveries\n\n```sh\n./scripts/replay-webhooks --since 2026-12-04\n  --dry-run=false\n```",
        actions = listOf(
            Choice("allow", "Allow once"),
            Choice("allow_session", "Allow for session"),
            Choice("deny", "Deny", note = true),
        ),
    )

    private val platforms = PendingRequest(
        id = "q1",
        kind = RequestKind.Question,
        title = "Which platforms should the notes cover?",
        fields = listOf(
            RequestField("platforms", "Platforms", choices = listOf(Choice("ios", "iOS"), Choice("android", "Android")), multiple = true),
        ),
        actions = listOf(Choice("answer", "Answer"), Choice("decline", "Skip question")),
    )

    private fun settle(request: PendingRequest, action: String, answers: List<FieldAnswer> = emptyList(), note: String = "") =
        SettledRequest.of("s", Decision(request), request.actions.first { it.id == action }, answers, note, after = "a2", at = 5)

    private fun text(id: String) = Item(id, Role.Assistant, ItemBody.Text(id))

    @Test
    fun aDenialSaysWhichCommandWasRefusedAndTheNoteSent() {
        val settled = settle(replay, "deny", note = "  Use the dry run first ")
        assertEquals(SettledOutcome.Denied, settled.outcome)
        assertEquals("./scripts/replay-webhooks --since 2026-12-04", settled.subject)
        assertTrue(settled.command)
        assertEquals("", settled.answer)
        assertEquals("Use the dry run first", settled.note)
        assertEquals("r1", settled.request)
        assertEquals("a2", settled.after)
    }

    @Test
    fun allowingOnceSaysNothingMoreButASessionGrantSaysHowFarItReaches() {
        assertEquals(SettledOutcome.Allowed, settle(replay, "allow").outcome)
        assertEquals("", settle(replay, "allow").answer)
        assertEquals("Allow for session", settle(replay, "allow_session").answer)
    }

    @Test
    fun anAnsweredQuestionNamesTheChoicesByTheirLabels() {
        val settled = settle(platforms, "answer", listOf(FieldAnswer("platforms", listOf("ios", "android", "Web too"))))
        assertEquals(SettledOutcome.Answered, settled.outcome)
        assertEquals("Which platforms should the notes cover?", settled.subject)
        assertEquals("iOS, Android, Web too", settled.answer)
        assertEquals(SettledOutcome.Declined, settle(platforms, "decline").outcome)
    }

    @Test
    fun aSecretAnswerIsNotKept() {
        val form = PendingRequest(
            id = "c1",
            kind = RequestKind.Consent,
            title = "Sign in to the registry",
            fields = listOf(RequestField("user", "User"), RequestField("token", "Token", secret = true)),
            actions = listOf(Choice("accept", "Submit")),
        )
        val settled = settle(form, "accept", listOf(FieldAnswer("user", listOf("me")), FieldAnswer("token", listOf("hunter2"))))
        assertEquals("User: me; Token: (hidden)", settled.answer)
    }

    @Test
    fun aSettledRequestFollowsTheItemItWasAnsweredAfterOnceItsCardIsGone() {
        val items = listOf(text("a1"), text("a2"), text("a3"))
        val settled = settle(replay, "deny")

        // Still waiting on the computer: its card shows, not the entry.
        assertEquals(listOf("a1", "a2", "a3"), transcriptRows(items, listOf(settled), setOf("r1"), now = 1_005).map { it.key })

        val rows = transcriptRows(items, listOf(settled), emptySet(), now = 1_005)
        assertEquals(listOf("a1", "a2", "settled/r1/a2/5", "a3"), rows.map { it.key })
        assertEquals(settled, (rows[2] as TranscriptRow.Settled).request)
    }

    @Test
    fun aRequestNumberedAgainDoesntHideTheAnswerToTheLastOfThatId() {
        // A restarted agent's provider can number its requests from the start again.
        val items = listOf(text("a1"), text("a2"), text("a3"))
        val earlier = settle(replay, "deny")
        val later = earlier.copy(after = "a3", at = earlier.at + SettledRequest.SETTLING_MS)
        assertFalse(earlier.sameAnswerAs(later))

        val now = earlier.at + SettledRequest.SETTLING_MS + 1
        // The earlier answer stays while a new request of its id waits.
        assertEquals(
            listOf("a1", "a2", "settled/r1/a2/5", "a3"),
            transcriptRows(items, listOf(earlier), setOf("r1"), now).map { it.key },
        )
        // Both answers show, each where it was given, with keys of their own.
        assertEquals(
            listOf("a1", "a2", "settled/r1/a2/5", "a3", "settled/r1/a3/60005"),
            transcriptRows(items, listOf(earlier, later), emptySet(), now).map { it.key },
        )
    }

    @Test
    fun oneWhoseItemIsNoLongerHeldIsLeftOutAndOneFromAnEmptyTranscriptLeads() {
        val items = listOf(text("b1"))
        val gone = settle(replay, "deny")
        val first = gone.copy(request = "r0", after = null)
        assertEquals(listOf("settled/r0/null/5", "b1"), transcriptRows(items, listOf(gone, first), emptySet(), now = 5).map { it.key })
    }
}
