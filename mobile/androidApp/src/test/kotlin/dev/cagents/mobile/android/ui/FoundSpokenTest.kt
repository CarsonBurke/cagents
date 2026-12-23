package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.FoundAgents
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.ProjectChannel
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class FoundSpokenTest {
    private val tree = AgentsTree.of(
        emptyList(),
        listOf(Project("/shop", "shop", listOf(ProjectChannel("totals", "Invoice totals"), ProjectChannel("export", "Invoice export")))),
    )
    private val open = FoundAgents.of(tree, "invoice")
    private val none = FoundAgents.of(tree, "refund")
    private val answered = HistoryResults(answers = HistoryQuery("invoice"))
    private val failed = IllegalStateException("Couldn't search.")

    @Test
    fun whatIsOpenAndSavedIsCounted() {
        assertEquals("Found 2 open and 5 saved chats", foundSpoken(open, "invoice", answered, 5))
        assertEquals("Found 1 saved chat", foundSpoken(none, "invoice", answered, 1))
        assertEquals("Found 2 open", foundSpoken(open, "invoice", answered, 0))
        assertEquals("Nothing found", foundSpoken(none, "invoice", answered, 0))
    }

    @Test
    fun aLongListSaysTheSameHoweverFarItWasRead() {
        val many = "Found 2 open and many saved chats"
        assertEquals(many, foundSpoken(open, "invoice", answered.copy(more = true), 3))
        assertEquals(many, foundSpoken(open, "invoice", answered, 60))
        assertEquals(many, foundSpoken(open, "invoice", answered.copy(more = true, failure = failed, failedMore = true), 40))
    }

    @Test
    fun nothingIsSaidUntilTheAnswerIsWhole() {
        assertNull(foundSpoken(open, "invoice", HistoryResults(), 0))
        assertNull(foundSpoken(open, "invoice", answered.copy(searching = true), 5))
        assertNull(foundSpoken(open, "invoice", answered.copy(reading = true), 5))
        assertNull(foundSpoken(open, "invoice total", answered, 5))
    }

    @Test
    fun savedChatsThatWereNotSearchedAreNotSaidToBeMissing() {
        assertEquals("Found 2 open", foundSpoken(open, "invoice", null, 0))
        assertEquals("Nothing open found", foundSpoken(none, "refund", null, 0))
        assertEquals("Nothing open found", foundSpoken(none, "invoice", answered.copy(failure = failed), 0))
    }
}
