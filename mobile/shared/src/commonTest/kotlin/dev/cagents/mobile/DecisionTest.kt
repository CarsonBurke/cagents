package dev.cagents.mobile

import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.DecisionKind
import dev.cagents.mobile.client.FieldValue
import dev.cagents.mobile.client.Stake
import dev.cagents.mobile.client.choose
import dev.cagents.mobile.client.initialAnswers
import dev.cagents.mobile.client.stake
import dev.cagents.mobile.client.type
import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestField
import dev.cagents.mobile.protocol.RequestKind
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** How the phone reads a request as a decision, as the chat host sends them. */
class DecisionTest {
    private fun choice(id: String, label: String = id, description: String = "") = Choice(id, label, description)

    // What crates/cagents-chat-host/src/chat/protocol/claude.rs sends for a Bash call.
    private val claudeBash = PendingRequest(
        id = "r1",
        kind = RequestKind.Approval,
        title = "Claude: Bash",
        description = "Clear stale snapshots and rerun the rail tests\n\n```sh\nrm -rf target/snapshots && cargo test -p cagents-ui-kit rail::\n```",
        actions = listOf(
            choice("allow", "Allow once"),
            choice("allow_session", "Allow for session", "Allows Bash(cargo test:*) until this session ends."),
            choice("deny", "Deny"),
        ),
    )

    @Test
    fun aClaudeCommandReadsAsTheCommandWithItsReasonAndTheSessionsDirectory() {
        val decision = Decision(claudeBash, directory = "/home/me/cagents")
        assertEquals(DecisionKind.Approval, decision.kind)
        assertEquals("Run this command?", decision.headline)
        assertEquals("Clear stale snapshots and rerun the rail tests", decision.prose)
        assertEquals("rm -rf target/snapshots && cargo test -p cagents-ui-kit rail::", decision.material?.text)
        assertTrue(decision.material!!.isCommand)
        assertEquals("/home/me/cagents", decision.workingDirectory)
    }

    @Test
    fun allowingOnceIsTheOnlyPrimaryAndScopedGrantsAreOfferedAsTheProviderNamesThem() {
        val decision = Decision(claudeBash)
        assertEquals("allow", decision.primary?.id)
        assertEquals(listOf("allow_session"), decision.alternatives.map { it.id })
        assertEquals("Allows Bash(cargo test:*) until this session ends.", decision.alternatives.single().description)
        assertEquals(listOf("deny"), decision.refusals.map { it.id })
    }

    @Test
    fun withoutAScopedGrantOnlyAllowOnceAndDenyAreOffered() {
        val decision = Decision(claudeBash.copy(actions = listOf(choice("allow", "Allow once"), choice("deny", "Deny"))))
        assertEquals("allow", decision.primary?.id)
        assertTrue(decision.alternatives.isEmpty())
        assertEquals(listOf("deny"), decision.refusals.map { it.id })
    }

    @Test
    fun aCodexCommandGivesItsOwnWorkingDirectoryAndDecisionsKeepTheirMeaning() {
        // codex.rs: the reason, the command, its directory; decisions named from availableDecisions.
        val decision = Decision(
            PendingRequest(
                id = "c1",
                kind = RequestKind.Approval,
                title = "Command approval",
                description = "Needs network to fetch crates\ncargo fetch\nWorking directory: /srv/app",
                actions = listOf(
                    choice("decision-0", "Allow once"),
                    choice("decision-1", "Allow for session"),
                    choice("decision-2", "Allow and remember", "[\"cargo\", \"fetch\"]"),
                    choice("decision-3", "Deny"),
                    choice("decision-4", "Deny and cancel"),
                ),
            ),
            directory = "/elsewhere",
        )
        assertEquals("Run this command?", decision.headline)
        assertEquals("cargo fetch", decision.material?.text)
        assertEquals("/srv/app", decision.workingDirectory)
        assertEquals("Needs network to fetch crates", decision.prose)
        assertEquals("decision-0", decision.primary?.id)
        // Once-stake before session-stake, each in the provider's order.
        assertEquals(listOf("decision-2", "decision-1"), decision.alternatives.map { it.id })
        assertEquals(listOf("decision-3", "decision-4"), decision.refusals.map { it.id })
    }

    @Test
    fun aPatchIsMaterialToReadAsADiffWithoutADirectory() {
        val decision = Decision(
            claudeBash.copy(
                title = "Claude: Edit",
                description = "src/rail.rs\n\n```diff\n--- a/src/rail.rs\n+++ b/src/rail.rs\n@@ -1 +1 @@\n-old\n+new\n```",
            ),
            directory = "/home/me/cagents",
        )
        assertEquals("Make this change?", decision.headline)
        assertTrue(decision.material!!.isDiff)
        assertTrue(decision.material.text.endsWith("+new"))
        assertEquals("src/rail.rs", decision.prose)
        assertNull(decision.workingDirectory)
    }

    @Test
    fun aFenceInsideASentenceIsTalkedAboutAndAnUnfencedDescriptionIsProse() {
        val decision = Decision(claudeBash.copy(title = "Claude: WebFetch", description = "Fetch the page that says ```hi```"))
        assertNull(decision.material)
        assertEquals("Fetch the page that says ```hi```", decision.prose)
        assertEquals("Allow WebFetch?", decision.headline)
    }

    @Test
    fun aPlanIsApprovedInTheFirstModeOfferedAndReadWhole() {
        val decision = Decision(
            PendingRequest(
                id = "p1",
                kind = RequestKind.Approval,
                title = "Plan",
                description = "## Plan\n\n```rust\nfn main() {}\n```",
                actions = listOf(choice("approve:acceptEdits", "Approve, accept edits"), choice("approve:default", "Approve"), choice("deny", "Keep planning")),
            ),
        )
        assertEquals(DecisionKind.Plan, decision.kind)
        assertEquals("approve:acceptEdits", decision.primary?.id)
        assertEquals(listOf("approve:default"), decision.alternatives.map { it.id })
        assertNull(decision.material)
        assertTrue(decision.prose.startsWith("## Plan"))
    }

    @Test
    fun stakeReadsTheProvidersWords() {
        assertEquals(Stake.Refuse, choice("reject_once", "Reject").stake)
        assertEquals(Stake.Session, choice("allow_always", "Always allow").stake)
        assertEquals(Stake.Once, choice("grant-turn", "Grant for this turn").stake)
        assertEquals(Stake.Refuse, choice("deny", "Skip question").stake)
    }

    private val single = RequestField(
        id = "Which crash report should I start with?",
        label = "Which crash report should I start with?",
        description = "Report",
        choices = listOf(choice("Newest"), choice("Most frequent", description = "Seen 40 times this week"), choice("Oldest open")),
    )
    private val many = RequestField(id = "Which platforms?", label = "Which platforms?", description = "Platforms", choices = listOf(choice("iOS"), choice("Android")), multiple = true)

    private fun question(vararg fields: RequestField) = Decision(
        PendingRequest(
            id = "q1",
            kind = RequestKind.Question,
            title = "Claude questions",
            description = "Claude is waiting for your answers.",
            fields = fields.toList(),
            actions = listOf(choice("allow", "Submit answers"), choice("deny", "Skip question")),
        ),
    )

    @Test
    fun oneSingleAnswerQuestionAnswersOnTapAndOthersNeedConfirming() {
        assertTrue(question(single).answersOnTap)
        assertFalse(question(many).answersOnTap)
        assertFalse(question(single, many).answersOnTap)
        assertEquals("allow", question(single).primary?.id)
        assertEquals(listOf("deny"), question(single).refusals.map { it.id })
    }

    @Test
    fun theSendButtonNamesTheAnswer() {
        val decision = question(single)
        var answers = choose(emptyMap(), single, "Most frequent")
        assertEquals("Answer: Most frequent", decision.submitLabel(answers))
        answers = type(answers, single, "  The one from yesterday ")
        assertEquals("Answer: The one from yesterday", decision.submitLabel(answers))
        assertEquals(listOf(FieldAnswer(single.id, listOf("The one from yesterday"))), decision.answers(answers))
        assertEquals("Answer", decision.submitLabel(emptyMap()))
    }

    @Test
    fun manyAnswersToggleBesideWhatWasTyped() {
        val decision = question(many)
        var answers = choose(emptyMap(), many, "iOS")
        answers = choose(answers, many, "Android")
        answers = type(answers, many, "Web")
        assertEquals(listOf("iOS", "Android", "Web"), decision.answers(answers).single().values)
        assertEquals("Answer with 3 choices", decision.submitLabel(answers))
        answers = choose(answers, many, "iOS")
        assertEquals(listOf("Android", "Web"), decision.answers(answers).single().values)
    }

    @Test
    fun choosingOneAnswerReplacesTypingAndChoosingItAgainTakesItBack() {
        var answers = type(emptyMap(), single, "mine")
        answers = choose(answers, single, "Newest")
        assertEquals(FieldValue(chosen = listOf("Newest")), answers[single.id])
        answers = choose(answers, single, "Newest")
        assertEquals(emptyList(), answers[single.id]!!.values())
    }

    @Test
    fun everyQuestionIsAnsweredBeforeTheyAreSent() {
        val decision = question(single, many)
        val half = choose(emptyMap(), single, "Newest")
        assertFalse(decision.complete(half))
        assertEquals("Send answers", decision.submitLabel(half))
        val whole = choose(half, many, "iOS")
        assertTrue(decision.complete(whole))
        assertEquals("Send 2 answers", decision.submitLabel(whole))
    }

    @Test
    fun aTypedAnswerIsOfferedOnlyWhereTheComputerSaysTheFieldTakesOne() {
        val decision = question(single)
        assertFalse(decision.takesTyped(single, typedAnswers = false))
        assertTrue(decision.takesTyped(single, typedAnswers = true))
        assertFalse(decision.takesTyped(single.copy(choicesOnly = true), typedAnswers = true))
        assertTrue(decision.takesTyped(single.copy(choices = emptyList()), typedAnswers = false))
    }

    @Test
    fun aFieldStartsWithItsInitialValue() {
        val request = question(single.copy(initial = "Newest"), many.copy(initial = "free")).request
        val answers = initialAnswers(request)
        assertEquals(listOf("Newest"), answers[single.id]!!.chosen)
        assertEquals("free", answers[many.id]!!.typed)
    }
}
