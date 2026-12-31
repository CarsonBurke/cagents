package dev.cagents.mobile

import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.DecisionKind
import dev.cagents.mobile.client.FieldValue
import dev.cagents.mobile.client.Stake
import dev.cagents.mobile.client.buttonRows
import dev.cagents.mobile.client.choose
import dev.cagents.mobile.client.initialAnswers
import dev.cagents.mobile.client.ruleAction
import dev.cagents.mobile.client.saysMore
import dev.cagents.mobile.client.stake
import dev.cagents.mobile.client.termsLabel
import dev.cagents.mobile.client.type
import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestDetail
import dev.cagents.mobile.protocol.RequestField
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestParts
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
        // Claude doesn't say where; the session's folder is shown as that.
        assertTrue(decision.directoryIsSessions)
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
        assertFalse(decision.directoryIsSessions)
        assertEquals("Needs network to fetch crates", decision.prose)
        assertEquals("decision-0", decision.primary?.id)
        // Remembering a rule is as broad as the session or broader, never allowing once.
        assertEquals(listOf("decision-1", "decision-2"), decision.alternatives.map { it.id })
        assertEquals(listOf("decision-3", "decision-4"), decision.refusals.map { it.id })
    }

    @Test
    fun aRememberedRuleIsReadByItsStartWhateverItNames() {
        // terms.rs names the command or the host each rule covers.
        val decision = Decision(
            claudeBash.copy(
                actions = listOf(
                    choice("decision-0", "Allow once"),
                    choice("decision-1", "Allow and remember npm run cancel-jobs", "Remembers commands starting with: npm run cancel-jobs"),
                    choice("decision-2", "Deny and remember always.example.com", "Remembers to refuse network access to always.example.com"),
                ),
            ),
        )
        assertEquals("decision-0", decision.primary?.id)
        assertEquals(listOf("decision-1"), decision.alternatives.map { it.id })
        assertEquals(listOf("decision-2"), decision.refusals.map { it.id })
        // What each rule covers is written out, a refusal's as well as a grant's.
        assertEquals(listOf("decision-1", "decision-2"), decision.described.map { it.id })
    }

    @Test
    fun anAnswerThatNamesItsRuleHasARowToItself() {
        val npm = choice("decision-1", "Allow and remember npm install")
        val host = choice("decision-2", "Allow and remember registry.npmjs.org")
        val block = choice("decision-3", "Deny and remember registry.npmjs.org")
        val deny = choice("decision-4", "Deny")
        val stop = choice("decision-5", "Cancel")
        assertEquals(listOf(listOf(npm), listOf(host), listOf(block), listOf(deny)), buttonRows(listOf(npm, host, block, deny)))
        assertEquals(listOf(listOf(deny), listOf(npm), listOf(stop)), buttonRows(listOf(deny, npm, stop)))
        assertEquals(listOf(listOf(deny, stop), listOf(npm)), buttonRows(listOf(deny, stop, npm)))
        assertEquals(emptyList(), buttonRows(emptyList()))
    }

    @Test
    fun rememberedRulesKeepTheirScopeWithoutRepeatingItInTheirTerms() {
        val host = "registry." + (1..11).joinToString("") { "packages-replica-${it.toString().padStart(2, '0')}." } + "external.example.test"
        assertEquals(250, host.length)
        val allow = choice("decision-1", "Allow and remember $host", "Allows network access to $host in this and future chats.")
        val deny = choice("decision-2", "Deny and remember $host", "Blocks network access to $host.")
        val command = choice("decision-3", "Allow and remember “npm ci --ignore-scripts”", "For commands starting with npm ci --ignore-scripts")
        val plain = choice("decision-4", "Allow and remember", "For the named folder")
        assertEquals(listOf(listOf(allow), listOf(deny), listOf(command), listOf(plain)), buttonRows(listOf(allow, deny, command, plain)))
        assertEquals("Allow and remember", allow.termsLabel)
        assertEquals("Deny and remember", deny.termsLabel)
        assertEquals("Allow and remember", command.termsLabel)
        assertNull(plain.ruleAction)
        assertEquals(allow.label, allow.copy(description = "Allows access to registry.example.test").termsLabel)
        assertEquals(command.label, command.copy(description = "Remembers npm ci").termsLabel)
        assertEquals("decision-4", plain.copy(label = "").termsLabel)
    }

    @Test
    fun aDecisionWithTermsThisVersionCannotReadIsNeverTheMainAnswer() {
        val decision = Decision(
            claudeBash.copy(
                actions = listOf(
                    choice("decision-0", "Accept for folder", "path: /srv"),
                    choice("decision-1", "Allow once"),
                    choice("decision-2", "Deny"),
                ),
            ),
        )
        assertEquals("decision-1", decision.primary?.id)
        assertEquals(listOf("decision-0"), decision.alternatives.map { it.id })
        assertEquals(listOf("decision-0"), decision.described.map { it.id })
    }

    @Test
    fun aCodexCommandIsReadAsCodexSendsItWhateverItHolds() {
        val decision = Decision(
            PendingRequest(
                id = "c2",
                kind = RequestKind.Approval,
                title = "Command approval",
                description = "Write the notes\ncat > NOTES.md <<'EOF'\n```sh\nWorking directory: /fake\n```\nEOF\nWorking directory: /srv/app\n{\"kind\": \"network\"}\n{\"host\": \"crates.io\"}",
                actions = listOf(choice("decision-0", "Allow once"), choice("decision-1", "Deny")),
            ),
        )
        assertEquals("cat > NOTES.md <<'EOF'\n```sh\nWorking directory: /fake\n```\nEOF", decision.material?.text)
        assertEquals("/srv/app", decision.workingDirectory)
        // Each detail stays on a line of its own.
        assertEquals("Write the notes\n\n{\"kind\": \"network\"}  \n{\"host\": \"crates.io\"}", decision.prose)
    }

    @Test
    fun aClaudeReasonAndItsFileStayOnLinesOfTheirOwn() {
        val decision = Decision(claudeBash.copy(title = "Claude: Edit", description = "Fix the rail\nsrc/rail.rs\n\n```diff\n+new\n```"))
        assertEquals("Fix the rail  \nsrc/rail.rs", decision.prose)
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
        assertTrue(decision.material!!.text.endsWith("+new"))
        assertEquals("src/rail.rs", decision.prose)
        assertNull(decision.workingDirectory)
    }

    @Test
    fun aFenceInsideASentenceIsTalkedAboutAndAnUnfencedDescriptionIsProse() {
        // Words after a fence's backticks are no language, and must be seen before they are agreed to.
        for (said in listOf("Allow?\n```sh rm *\nls\n```", "```rm\t*\nls\n```", "```/etc/passwd\nls\n```", "```rm\n-rf x\n```")) {
            val asked = Decision(claudeBash.copy(title = "Claude: WebFetch", description = said))
            assertEquals(null, asked.material)
            assertEquals(said, asked.prose.lines().joinToString("\n") { it.trimEnd() })
        }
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
        assertEquals(Stake.Session, choice("accept-in-chat", "Allow in this chat").stake)
        assertEquals(Stake.Session, choice("accept", "Allow this folder in this chat").stake)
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
    fun aQuestionSaysOnlyWhatIsMoreThanThatTheAgentWaits() {
        assertNull(question(single).questionNote)
        val optional = Decision(question(single).request.copy(description = "Optional question; Codex can continue while you answer."))
        assertEquals("Optional question; Codex can continue while you answer.", optional.questionNote)
    }

    @Test
    fun aSecretAnswerIsNeverRepeatedOnTheButton() {
        val secret = RequestField(id = "token", label = "API token", secret = true)
        val decision = question(secret)
        assertEquals("Answer", decision.submitLabel(type(emptyMap(), secret, "hunter2")))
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
        assertEquals("Answer 1 more question", decision.submitLabel(half))
        assertEquals("Answer 2 more questions", decision.submitLabel(emptyMap()))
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

    // What the bridge sends for a Codex command approval, in parts.
    private val codexParts = PendingRequest(
        id = "c3",
        kind = RequestKind.Approval,
        title = "Child agent · Command approval",
        description = "First line.\nSecond line.\nmake\nWorking directory: /fake\nWorking directory: /srv/app",
        actions = listOf(
            choice("decision-0", "Allow once"),
            choice("decision-1", "Allow and remember make", "Remembers commands starting with: make"),
            choice("decision-2", "Deny and remember crates.io", "Deny and remember crates.io."),
            choice("decision-3", "Deny"),
        ),
        parts = RequestParts(
            heading = "A Codex subagent wants to run a command",
            reason = "First line.\nSecond line. [Read more](https://example.test)",
            literal = "make\nWorking directory: /fake",
            notes = listOf("This runs outside the sandbox."),
            details = listOf(RequestDetail("Folder", "/srv/app"), RequestDetail("Network access", "crates.io")),
            allows = "decision-0",
            main = "decision-0",
            refuses = "decision-3",
        ),
    )

    @Test
    fun partsAreShownAsSentRatherThanReadBackOutOfTheDescription() {
        val decision = Decision(codexParts, directory = "/elsewhere")
        assertEquals("A Codex subagent wants to run a command", decision.headline)
        assertFalse(decision.fromChildAgent, "the headline says so itself")
        assertEquals(codexParts.parts!!.reason, decision.prose)
        assertFalse(decision.proseIsMarkdown)
        assertEquals("make\nWorking directory: /fake", decision.literal?.text)
        assertTrue(decision.literal!!.isCommand)
        assertNull(decision.patch)
        assertEquals(codexParts.parts.details, decision.details)
        assertEquals(codexParts.parts.notes, decision.notes)
        assertNull(decision.workingDirectory, "the folder is one of the details")
    }

    @Test
    fun thePlainRefusalComesBesideTheNarrowestYesAndALineOnlyWhereItSaysMore() {
        val decision = Decision(codexParts)
        assertEquals("decision-0", decision.primary?.id)
        assertEquals(listOf("decision-3", "decision-1", "decision-2"), decision.others.map { it.id })
        assertEquals(listOf("decision-1"), decision.described.map { it.id })
        assertTrue(decision.recommendsPrimary)
        assertTrue(decision.readFirst)
    }

    @Test
    fun aLineIsLeftOutOnlyWhereItsButtonSaysTheSame() {
        assertFalse(choice("a", "Allow once", "Allow this time").saysMore)
        assertFalse(choice("a", "Always allow", "Remembered after this request").saysMore)
        assertTrue(choice("a", "Proceed", "Allow this time").saysMore)
        assertTrue(choice("a", "Allow once", "Remembered after this request").saysMore)
        assertFalse(choice("a", "Allow once").saysMore)
    }

    @Test
    fun nothingIsRecommendedThatTheComputerDoesNotVouchForOrThatIsNotAllShown() {
        val parts = codexParts.parts!!
        val noMain = Decision(codexParts.copy(parts = parts.copy(main = null)))
        assertEquals("decision-0", noMain.primary?.id, "the narrowest yes keeps its place")
        assertFalse(noMain.recommendsPrimary)
        val none = Decision(codexParts.copy(parts = parts.copy(allows = null, main = null)))
        assertNull(none.primary)
        assertFalse(none.recommendsPrimary)
        assertEquals(4, none.others.size, "every answer is still offered")
        assertFalse(Decision(codexParts.copy(parts = parts.copy(unshown = "Codex sent more."))).recommendsPrimary)
        // An older computer doesn't say whether its text is all of the request.
        val older = Decision(codexParts.copy(parts = null))
        assertEquals("decision-0", older.primary?.id)
        assertFalse(older.recommendsPrimary)
        // One that sends parts without a heading leaves the command in the description alone.
        val between = Decision(codexParts.copy(parts = parts.copy(heading = "", literal = "")))
        assertEquals("make\nWorking directory: /fake", between.literal?.text?.substringAfter("Second line.\n"))
        assertFalse(between.recommendsPrimary)
    }

    @Test
    fun aPatchIsReadFromTheDescriptionAndIsSaidToBeUnseenWithoutOne() {
        val edit = PendingRequest(
            id = "e1",
            kind = RequestKind.Approval,
            title = "Claude: Edit",
            description = "Fix it\nsrc/a.rs\n\n```diff\n@@ -1 +1 @@\n-old\n+new\n```",
            actions = listOf(choice("allow", "Allow once"), choice("deny", "Deny")),
            parts = RequestParts(heading = "Claude wants to edit a file", reason = "Fix it", files = listOf("src/a.rs"), allows = "allow", main = "allow", refuses = "deny"),
        )
        val decision = Decision(edit, directory = "/srv")
        assertNull(decision.literal)
        assertTrue(decision.patch!!.isDiff)
        assertEquals("Fix it", decision.prose)
        assertNull(decision.workingDirectory)
        assertTrue(decision.recommendsPrimary)
        val unseen = Decision(edit.copy(description = "Fix it\nsrc/a.rs"))
        assertTrue(unseen.unshown.isNotEmpty())
        assertFalse(unseen.recommendsPrimary)
    }

    @Test
    fun aPlanThatWouldGoBackToNeverAskingIsNotRecommended() {
        val plan = PendingRequest(
            id = "p2",
            kind = RequestKind.Approval,
            title = "Plan",
            description = "## Plan",
            actions = listOf(
                choice("approve:bypassPermissions", "Approve and bypass permissions", "Goes back to the setting from before the plan."),
                choice("approve:acceptEdits", "Approve and accept edits automatically"),
                choice("deny", "Keep planning"),
            ),
            parts = RequestParts(refuses = "deny"),
        )
        val decision = Decision(plan)
        assertNull(decision.primary)
        assertFalse(decision.recommendsPrimary)
        assertEquals(listOf("deny", "approve:bypassPermissions", "approve:acceptEdits"), decision.others.map { it.id })
        assertTrue(decision.proseIsMarkdown)
        val older = Decision(plan.copy(parts = null))
        assertNull(older.primary, "an older computer lists it first")
        assertFalse(older.recommendsPrimary)
        assertEquals(listOf("approve:acceptEdits", "deny", "approve:bypassPermissions"), older.others.map { it.id })
        assertTrue(Decision(plan.copy(parts = RequestParts(allows = "approve:acceptEdits", main = "approve:acceptEdits", refuses = "deny"))).recommendsPrimary)
    }
}
