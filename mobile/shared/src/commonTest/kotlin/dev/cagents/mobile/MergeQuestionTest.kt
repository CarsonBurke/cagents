package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.MergeQuestion
import dev.cagents.mobile.client.MergeQuestion.Doing
import dev.cagents.mobile.client.askAboutMerge
import dev.cagents.mobile.client.mergeConfirmed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.MergeOffer
import dev.cagents.mobile.protocol.MergeWords
import dev.cagents.mobile.protocol.WorkDone
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

class MergeQuestionTest {
    private val credit = "Co-authored-by: Claude <c@example.com>"
    private val offer = MergeOffer(
        seen = "one",
        number = 7,
        base = "main",
        commit = "a".repeat(40),
        verb = "Squash and merge",
        message = MergeWords("Count in digits (#7)", "They line up."),
        leftOut = listOf(credit),
    )
    private val running = "1 check is still running: test"
    private val shown = mutableListOf<MergeQuestion>()

    @Test
    fun theOneShownIsTheOneConfirmed() {
        val question = MergeQuestion().taking(offer)
        assertEquals(offer.commit, question.shown, "a later commit is new to the person")
        assertEquals(
            Call.MergePullRequest("i", "one", MergeWords("Count in digits (#7)", "They line up.")),
            question.confirmed("i"),
        )
        assertNull(question.copy(title = " ").confirmed("i"), "a commit needs a title")
        for (doing in listOf(Doing.Asking, Doing.Merging, Doing.Unanswered)) assertNull(question.copy(doing = doing).confirmed("i"))
        // Its own commits go in as they are.
        val rebase = MergeQuestion().taking(offer.copy(message = null, leftOut = emptyList()))
        assertEquals(Call.MergePullRequest("i", "one"), rebase.confirmed("i"))
    }

    @Test
    fun whatStandsAgainstItTakesTheirWordForAllOfIt() {
        val question = MergeQuestion().taking(offer.copy(against = listOf(running)))
        assertNull(question.confirmed("i"))
        val anyway = question.copy(anyway = true)
        assertEquals(true, anyway.confirmed("i")?.anyway)
        val later = anyway.taking(offer.copy(seen = "two", commit = "b".repeat(40), against = listOf(running)))
        assertNull(later.confirmed("i"), "it reads the same, of another commit")
    }

    @Test
    fun oneThatIsHeldBackCannotBeConfirmed() {
        val held = MergeQuestion().taking(MergeOffer(number = 7, held = "It conflicts with main."))
        assertFalse(held.mergeable || held.mayAskAgain)
        assertNull(held.confirmed("i"))
        assertTrue(MergeQuestion().taking(MergeOffer(number = 7, held = "GitHub is still working it out.", again = true)).mayAskAgain)
    }

    @Test
    fun anEditedMessageStaysWhileTheMergeMakesTheSameKindOfCommit() {
        val edited = MergeQuestion().taking(offer).copy(title = "Say it", edited = true)
        val again = edited.taking(offer.copy(seen = "two", message = MergeWords("Another")))
        assertEquals("Say it" to "They line up.", again.title to again.body)
        // Held back it has no message, which takes nothing away either.
        val held = again.taking(offer.copy(seen = null, message = null, held = "It conflicts with main."))
        assertEquals("Say it", held.taking(offer).title)
        assertEquals("Say it", again.reopened("b").taking(offer).title)
        val merges = edited.taking(offer.copy(verb = "Merge", message = MergeWords("Merge pull request #7")))
        assertEquals("Merge pull request #7", merges.title)
        // The branch may have another pull request by now.
        assertEquals("Another (#8)", edited.taking(offer.copy(number = 8, message = MergeWords("Another (#8)"))).title)
        assertFalse(merges.edited)
    }

    @Test
    fun whatWasLeftOutGoesBackAmongTheTrailers() {
        for ((message, whole) in listOf(
            "" to credit,
            "Why: it broke\n" to "Why: it broke\n\n$credit",
            "Text\n\nSigned-off-by: Ann" to "Text\n\nSigned-off-by: Ann\n$credit",
        )) {
            val back = MergeQuestion(body = message, leftOut = listOf(credit)).withPutBack()
            assertEquals(whole, back.body)
            assertTrue(back.edited && back.leftOut.isEmpty())
        }
    }

    @Test
    fun whyItCouldNotBeAskedGoesOnceItCan() = runTest {
        askAboutMerge(MergeQuestion(), { error("GitHub is away.") }, { it.message.orEmpty() }) { shown += it }
        assertEquals("GitHub is away.", shown.last().unasked)
        askAboutMerge(shown.last(), { offer }, { it.message.orEmpty() }) { shown += it }
        assertNull(shown.last().unasked)
        assertNotNull(shown.last().confirmed("i"))
    }

    private suspend fun merge(take: suspend () -> WorkDone, ask: suspend () -> MergeOffer): WorkDone? {
        val held = MergeQuestion(anyway = true).taking(offer).copy(anyway = true)
        return mergeConfirmed(assertNotNull(held.confirmed("i")), held, { take() }, { ask() }, { it.message.orEmpty() }) { shown += it }
    }

    @Test
    fun oneThatMergedAsksNothingMore() = runTest {
        assertEquals("Merged.", merge({ WorkDone("Merged.") }, { error("asked again") })?.text)
        assertEquals(listOf(Doing.Merging), shown.map { it.doing })
    }

    @Test
    fun oneThatWasRefusedShowsHowItStandsNow() = runTest {
        val now = offer.copy(seen = "two", against = listOf("1 check didn't pass: test"))
        assertNull(merge({ throw IllegalStateException("A check failed since.") }, { now }))
        val last = shown.last()
        assertEquals("A check failed since.", last.problem)
        assertEquals("two", last.offer?.seen)
        assertFalse(last.lost)
        assertNull(last.confirmed("i"), "the choice to merge anyway was of something else")
    }

    @Test
    fun aLostAnswerIsLookedAtBeforeAnotherMergeCanBeSent() = runTest {
        val lost: suspend () -> Nothing = { throw ConnectionLost("Gone.") }
        assertNull(merge(lost, lost))
        val unknown = shown.last()
        assertEquals("The answer was lost, so it may have merged all the same.", unknown.problem)
        assertEquals(Doing.Unanswered, unknown.doing)
        assertNull(unknown.confirmed("i"))
        assertTrue(unknown.mayAskAgain && unknown.lost)
        // Closed and opened again, or found still open, it may merge yet.
        val open = unknown.reopened(null).taking(offer)
        assertTrue(open.lost)
        assertEquals(unknown.problem, open.problem)
        // Back, it had merged, whatever the attempt seemed to come to.
        askAboutMerge(unknown, { offer.copy(seen = null, held = "It's already merged.", merged = true) }, { it.message.orEmpty() }) { shown += it }
        assertNull(shown.last().problem)
        assertTrue(shown.last().offer?.merged == true && !shown.last().lost)
        assertFalse(shown.any { it.doing == Doing.Waiting && it.confirmed("i") != null })
    }
}
