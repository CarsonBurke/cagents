package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SavedConversations
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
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

    private fun found(vararg ids: String, more: Boolean = false, reading: Boolean = false) =
        SavedConversations(ids.map { SavedConversation(it, "claude", "Claude Code", title = it) }, more, reading)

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
        assertEquals(listOf("newer", "better", "last"), search.shown())
        assertFalse(search.results.value.more)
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
