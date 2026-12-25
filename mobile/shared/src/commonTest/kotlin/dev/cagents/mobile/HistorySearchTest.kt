package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.client.unsearchedNote
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SavedConversations
import dev.cagents.mobile.protocol.Unsearched
import dev.cagents.mobile.protocol.WireJson
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds

/** Finding a saved conversation as the person types. */
@OptIn(ExperimentalCoroutinesApi::class) // runCurrent, advanceTimeBy
class HistorySearchTest {
    private class Asked(val request: Call.SearchHistory, val answer: CompletableDeferred<SavedConversations> = CompletableDeferred())

    private val asked = mutableListOf<Asked>()

    private fun TestScope.search() = HistorySearch(backgroundScope) { request -> Asked(request).also { asked += it }.answer.await() }

    /** Long enough without typing for what was typed to be looked for. */
    private fun TestScope.paused() {
        advanceTimeBy(1.seconds)
        runCurrent()
    }

    private fun found(vararg ids: String, more: Boolean = false, reading: Boolean = false, unsearched: Unsearched? = null) =
        SavedConversations(ids.map { SavedConversation(it, "claude", "Claude Code", title = it) }, more, reading, unsearched)

    private fun TestScope.pass(time: Duration) {
        advanceTimeBy(time)
        runCurrent()
    }

    private fun HistorySearch.shown() = results.value.conversations.map { it.id }

    @Test
    fun looksOnlyForWhatWasTypedOnceThePersonPauses() = runTest {
        val search = search()
        search.ask(HistoryQuery())
        runCurrent()
        asked.single().answer.complete(found("new", "old"))
        runCurrent()
        assertEquals(listOf("new", "old"), search.shown())
        assertFalse(search.results.value.searching)

        search.ask(HistoryQuery("inv"), typing = true)
        runCurrent()
        // The last answer stays until the next one comes.
        assertTrue(search.results.value.searching)
        assertEquals(listOf("new", "old"), search.shown())
        search.ask(HistoryQuery("invoice "), typing = true)
        paused()
        assertEquals(listOf("", "invoice"), asked.map { it.request.query })
        asked.last().answer.complete(found("invoice"))
        runCurrent()
        assertEquals(listOf("invoice"), search.shown())
        assertEquals(HistoryQuery("invoice "), search.results.value.answers)

        // The same words again ask nothing.
        search.ask(HistoryQuery("invoice "), typing = true)
        paused()
        assertEquals(2, asked.size)
    }

    @Test
    fun whatShowsIsToldApartFromWhatOtherWordsWouldFind() = runTest {
        val search = search()
        assertFalse(search.results.value.answersAnother(HistoryQuery("invoice")))
        search.ask(HistoryQuery("invoice"))
        runCurrent()
        asked.single().answer.complete(found("invoice"))
        runCurrent()
        // Typed on while nothing can be asked, as when disconnected.
        assertTrue(search.results.value.answersAnother(HistoryQuery("invoice rounding")))
        assertTrue(search.results.value.answersAnother(HistoryQuery("invoice", project = "shop")))
        assertFalse(search.results.value.answersAnother(HistoryQuery("invoice ")))
    }

    @Test
    fun aSearchClearedShowsNothingAndDropsTheAnswerOnItsWay() = runTest {
        val search = search()
        search.ask(HistoryQuery("invoice"))
        runCurrent()
        search.forget()
        asked.single().answer.complete(found("invoice"))
        runCurrent()
        assertNull(search.results.value.answers)
        assertFalse(search.results.value.searching)
        // The same words are looked for afresh.
        search.ask(HistoryQuery("invoice"))
        runCurrent()
        assertEquals(2, asked.size)
    }

    @Test
    fun asksAgainWhileTheComputerReadsItsHistories() = runTest {
        val search = search()
        search.ask(HistoryQuery("totals"))
        runCurrent()
        asked[0].answer.complete(found("first", more = true, reading = true))
        runCurrent()
        assertEquals(listOf("first"), search.shown())
        assertTrue(search.results.value.reading)
        // What comes next can change while it reads.
        search.more()
        runCurrent()
        assertEquals(2, asked.size)
        assertEquals(0, asked[1].request.from)
        asked[1].answer.complete(found("better", "first", more = true))
        runCurrent()
        assertEquals(listOf("better", "first"), search.shown())
        assertFalse(search.results.value.reading)

        search.more()
        runCurrent()
        assertEquals(2, asked[2].request.from)
        asked[2].answer.complete(found("first", "last"))
        runCurrent()
        assertEquals(listOf("better", "first", "last"), search.shown())
        assertFalse(search.results.value.more)

        // Asked again, the pages read past the first stay.
        search.ask(HistoryQuery("totals"), again = true)
        runCurrent()
        asked[3].answer.complete(found("newer", "better", more = true))
        runCurrent()
        assertEquals(listOf("newer", "better", "first", "last"), search.shown())
        assertTrue(search.results.value.more)
    }

    @Test
    fun listsWhatMatchesOnceTheEndWasReachedWithoutAskingFaster() = runTest {
        val search = search()
        backgroundScope.launch { search.keepLooking() }
        search.ask(HistoryQuery("invoice"))
        runCurrent()
        asked[0].answer.complete(found("a", "b", more = true, unsearched = Unsearched.Reading))
        runCurrent()
        search.more()
        runCurrent()
        asked[1].answer.complete(found("c"))
        runCurrent()
        assertEquals(listOf("a", "b", "c"), search.shown())
        assertFalse(search.results.value.more)

        pass(4.seconds)
        assertEquals(3, asked.size)
        assertEquals(0, asked[2].request.from)
        asked[2].answer.complete(found("a", "b", more = true, unsearched = Unsearched.Reading))
        runCurrent()
        assertTrue(search.results.value.more)
        search.more()
        runCurrent()
        assertEquals(2, asked[3].request.from)
        asked[3].answer.complete(found("c", "d"))
        pass(5.seconds)
        assertEquals(listOf("a", "b", "c", "d"), search.shown())
        // It waits twice as long as before, though more was read in between.
        assertEquals(4, asked.size)
        pass(2.seconds)
        assertEquals(5, asked.size)
    }

    @Test
    fun listsWhatCameToRankAmongThePagesReadBefore() = runTest {
        val search = search()
        fun answer(from: Int, page: SavedConversations) {
            runCurrent()
            assertEquals(from, asked.last().request.from)
            asked.last().answer.complete(page)
            runCurrent()
        }
        search.ask(HistoryQuery("invoice"))
        answer(0, found("a", "b", more = true))
        search.more()
        answer(2, found("c", "d", more = true))
        search.more()
        answer(4, found("e", "f"))
        assertFalse(search.results.value.more)

        // "new" ranks after "d" now.
        search.ask(HistoryQuery("invoice"), again = true)
        answer(0, found("a", "b", more = true))
        search.more()
        // A page of what shows already goes on to the next by itself.
        answer(2, found("c", "d", more = true))
        assertTrue(search.results.value.searching)
        answer(4, found("new", "e", more = true))
        assertEquals(listOf("a", "b", "c", "d", "e", "f", "new"), search.shown())
        assertFalse(search.results.value.searching)
        search.more()
        answer(6, found("f"))
        assertEquals(listOf("a", "b", "c", "d", "e", "f", "new"), search.shown())
        assertFalse(search.results.value.more)
        assertEquals(7, asked.size)
    }

    @Test
    fun looksAgainCalmlyWhileTheComputerIsStillReadingWhatWasSaid() = runTest {
        val search = search()
        backgroundScope.launch { search.keepLooking() }
        search.ask(HistoryQuery("marmalade"))
        runCurrent()
        asked[0].answer.complete(found(unsearched = Unsearched.Reading))
        pass(2.seconds)
        assertEquals(Unsearched.Reading, search.results.value.unsearched)
        assertEquals(1, asked.size)

        pass(2.seconds)
        assertEquals(2, asked.size)
        // It neither passes for a new search nor hides what is known.
        assertFalse(search.results.value.searching)
        assertEquals(Unsearched.Reading, search.results.value.unsearched)
        asked[1].answer.complete(found("old", unsearched = Unsearched.Reading))
        pass(4.seconds)
        assertEquals(listOf("old"), search.shown())
        assertEquals(2, asked.size)
        pass(3.seconds)
        assertEquals(3, asked.size)
        // One that couldn't be answered changes nothing, and is asked again.
        asked[2].answer.completeExceptionally(ConnectionLost("gone"))
        pass(20.seconds)
        assertNull(search.results.value.failure)
        assertEquals(4, asked.size)
        asked[3].answer.complete(found("old", "older"))
        pass(5.minutes)
        assertEquals(listOf("old", "older"), search.shown())
        assertNull(search.results.value.unsearched)
        assertEquals(4, asked.size)
    }

    @Test
    fun looksAgainOnlyForWhatIsTypedAndOnlyWhileItShows() = runTest {
        val search = search()
        val screen = backgroundScope.launch { search.keepLooking() }
        search.ask(HistoryQuery("marmalade"))
        runCurrent()
        asked[0].answer.complete(found(unsearched = Unsearched.Reading))
        runCurrent()
        search.ask(HistoryQuery("clause"))
        pass(1.minutes)
        assertEquals(listOf("marmalade", "clause"), asked.map { it.request.query })
        asked[1].answer.complete(found(unsearched = Unsearched.Latest))
        // The latest takes a moment to read.
        pass(2.seconds)
        assertEquals(listOf("marmalade", "clause", "clause"), asked.map { it.request.query })

        screen.cancel()
        asked[2].answer.complete(found(unsearched = Unsearched.Latest))
        pass(5.minutes)
        assertEquals(3, asked.size)
    }

    @Test
    fun aSearchThatFailedIsTriedAgainAndOneThatMissedSomeLater() = runTest {
        val search = search()
        backgroundScope.launch { search.keepLooking() }
        search.ask(HistoryQuery("marmalade"))
        runCurrent()
        asked[0].answer.complete(found("title", unsearched = Unsearched.Failed))
        pass(4.seconds)
        assertEquals(listOf("title"), search.shown())
        assertEquals(2, asked.size)
        asked[1].answer.complete(found("title", unsearched = Unsearched.Partly))
        pass(50.seconds)
        assertEquals(Unsearched.Partly, search.results.value.unsearched)
        assertEquals(2, asked.size)
        pass(11.seconds)
        assertEquals(3, asked.size)
    }

    @Test
    fun aComputerThatDoesNotSayWhatItSearchedIsAskedOnce() = runTest {
        val search = search()
        backgroundScope.launch { search.keepLooking() }
        search.ask(HistoryQuery("marmalade"))
        runCurrent()
        asked[0].answer.complete(WireJson.decodeFromString("""{"conversations":[]}"""))
        pass(5.minutes)
        assertEquals(HistoryQuery("marmalade"), search.results.value.answers)
        assertNull(search.results.value.unsearched)
        assertNull(unsearchedNote(listOf(search.results.value.unsearched)))
        assertEquals(1, asked.size)
    }

    @Test
    fun whatSeveralComputersMissedIsSaidOnce() {
        val reading = "Still reading chats, so some may be missing."
        val some = "Some messages couldn't be searched, so chats may be missing."
        assertNull(unsearchedNote(emptyList()))
        assertNull(unsearchedNote(listOf(null, Unsearched.Latest)))
        assertEquals(reading, unsearchedNote(listOf(Unsearched.Reading, null, Unsearched.Reading)))
        assertEquals(some, unsearchedNote(listOf(Unsearched.Reading, Unsearched.Partly)))
        assertEquals(some, unsearchedNote(listOf(Unsearched.Failed, null)))
        assertEquals(some, unsearchedNote(listOf(Unsearched.Unknown)))
        assertEquals("Messages couldn't be searched just now. Trying again…", unsearchedNote(listOf(Unsearched.Failed)))
    }

    @Test
    fun aFailureKeepsWhatShowsAndCanBeAskedAgain() = runTest {
        val search = search()
        search.ask(HistoryQuery())
        runCurrent()
        asked[0].answer.complete(found("new"))
        runCurrent()
        search.ask(HistoryQuery("lost"))
        runCurrent()
        asked[1].answer.completeExceptionally(ConnectionLost("gone"))
        runCurrent()
        assertIs<ConnectionLost>(search.results.value.failure)
        assertEquals(listOf("new"), search.shown())
        assertFalse(search.results.value.searching)

        search.ask(HistoryQuery("lost"), again = true)
        runCurrent()
        assertNull(search.results.value.failure)
        asked[2].answer.complete(found("lost"))
        runCurrent()
        assertEquals(listOf("lost"), search.shown())
    }

    @Test
    fun aPageThatFailedIsNotAskedForAgainUntilThePersonDoes() = runTest {
        val search = search()
        search.ask(HistoryQuery())
        runCurrent()
        asked[0].answer.complete(found("new", more = true))
        runCurrent()
        search.more()
        runCurrent()
        asked[1].answer.completeExceptionally(ConnectionLost("gone"))
        runCurrent()
        assertTrue(search.results.value.failedMore)
        assertEquals(listOf("new"), search.shown())
        // The list still shows its end, which alone would ask over and over.
        search.more()
        runCurrent()
        assertEquals(2, asked.size)

        search.again()
        runCurrent()
        asked[2].answer.complete(found("new", more = true))
        runCurrent()
        assertFalse(search.results.value.failedMore)
        search.more()
        runCurrent()
        asked[3].answer.complete(found("old"))
        runCurrent()
        assertEquals(listOf("new", "old"), search.shown())
    }
}
