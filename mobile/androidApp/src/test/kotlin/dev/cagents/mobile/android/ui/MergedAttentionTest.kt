package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class MergedAttentionTest {
    private fun entry(session: String, at: Long, ask: Ask = Ask.Approval) =
        AttentionEntry("request/$session", ask, Session(id = session, activeAt = at), detail = null)

    private fun standing(id: String, away: Boolean = false, needs: List<AttentionEntry> = emptyList(), finished: List<AttentionEntry> = emptyList()) =
        Standing(
            id, id, Link(RemoteState()), away,
            MainViewModel.Attention(AttentionInbox(needs, emptyList(), finished), loaded = true, computerChanges = 0),
            working = 0, unseen = needs.isNotEmpty(),
        )

    /** Two computers can have the same session and request: both show, each its own. */
    @Test
    fun theSameRequestOnTwoComputersIsTwo() {
        val merged = MergedAttention.of(listOf(standing("desk", needs = listOf(entry("s", 1))), standing("laptop", needs = listOf(entry("s", 2)))))
        assertEquals(listOf("laptop", "desk"), merged.needsYou.map { it.computer })
        assertEquals(2, merged.needsYou.map { it.key }.toSet().size)
        assertEquals(2, merged.count)
    }

    @Test
    fun eachComputersOrderHoldsAmongTheNewest() {
        // A computer puts its own in order; its second may be newer than its first.
        val desk = standing("desk", needs = listOf(entry("a", 5), entry("b", 9)))
        val laptop = standing("laptop", needs = listOf(entry("c", 7), entry("d", 3)))
        assertEquals(listOf("c", "a", "b", "d"), MergedAttention.of(listOf(desk, laptop)).needsYou.map { it.entry.session?.id })
    }

    @Test
    fun whatAComputerThatCantBeReachedAskedDoesNotCount() {
        val desk = standing("desk", away = true, needs = listOf(entry("a", 5)), finished = listOf(entry("f", 4)))
        val merged = MergedAttention.of(listOf(desk, standing("laptop")))
        assertEquals(0, merged.count)
        assertFalse(merged.unseen)
        assertEquals(listOf("desk"), merged.away.map { it.id })
        // Its news needs no answer, and stays.
        assertEquals(listOf("f"), merged.finished.map { it.entry.session?.id })
        assertTrue(MergedAttention.of(listOf(desk, standing("laptop", needs = listOf(entry("b", 1))))).unseen)
    }

    @Test
    fun theOnlyComputerIsAsItWas() {
        val merged = MergedAttention.of(listOf(standing("desk", away = true, needs = listOf(entry("a", 5)))))
        assertEquals(1, merged.count)
        assertEquals(emptyList(), merged.away)
    }
}
