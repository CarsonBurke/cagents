package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkProject
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse

class FinishedWorkTest {
    private fun entry(session: String, ask: Ask = Ask.Finished, worktree: String? = null) =
        PlacedEntry("desk", AttentionEntry("notice/$session", ask, Session(session, worktree = worktree), null, listOf("n/$session")))

    private val work = Work(
        listOf(WorkProject("p", "atlas"), WorkProject("q", "Beacon")),
        listOf(
            WorkItem("old", "p", sessions = listOf("other"), touchedAt = 1),
            WorkItem("late", "q", sessions = listOf("made"), touchedAt = 2),
            WorkItem("new", "p", sessions = listOf("again"), touchedAt = 3),
        ),
    )

    @Test
    fun finishedWorkIsReadInWorkAndTheRestInItsChat() {
        val listed = listOf(ListedWork("desk", "desk", work, finished = setOf("made", "asked")))
        val finished = FinishedWork.of(listOf(entry("made"), entry("asked"), entry("other", Ask.Stopped)), listed)
        assertEquals(listOf("late"), finished.toRead.map { it.item.id })
        assertEquals(listOf("asked", "other"), finished.others.map { it.entry.session?.id })
    }

    @Test
    fun untilTheWorkIsListedOnlyWhatCannotBeWorkShows() {
        val entries = listOf(entry("made", worktree = "tiles"), entry("asked"))
        fun others(listed: ListedWork) = FinishedWork.of(entries, listOf(listed)).others.map { it.entry.session?.id }
        assertEquals(listOf("asked"), others(ListedWork("desk", "desk", null)))
        assertFalse(FinishedWork.of(listOf(entry("made", worktree = "tiles")), listOf(ListedWork("desk", "desk", null))).isEmpty, "it says that it is being read")
        assertEquals(listOf<String?>("made", "asked"), others(ListedWork("desk", "desk", null, live = false)), "it may be long before it is")
        assertEquals(listOf<String?>("made", "asked"), others(ListedWork("desk", "desk", work, outdated = true)), "it can't be read there")
    }

    @Test
    fun workIsByProjectAndLastTouchedFirst() {
        val merged = MergedWork.of(listOf(ListedWork("desk", "desk", work)))
        assertEquals(listOf("atlas" to listOf("new", "old"), "Beacon" to listOf("late")), byProject(merged.items).map { (name, its) -> name to its.map { it.item.id } })
    }
}
