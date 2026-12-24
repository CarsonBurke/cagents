package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem

/** The work in progress one computer listed, for [MergedWork.of]. */
internal class ListedWork(
    val computer: String,
    val name: String,
    /** Null until it has listed it. */
    val work: Work?,
    /** Why [work] may be out of date, or isn't there. */
    val failure: String? = null,
    val live: Boolean = true,
    /** What each session's row would mark, by its ID. */
    val states: Map<String, RowState> = emptyMap(),
)

/** A branch or pull request, and the computer to read it on. */
internal class PlacedWork(
    val computer: String,
    val item: WorkItem,
    /** Its project's name. */
    val project: String,
    /** The most pressing state of the agents on it. */
    val state: RowState?,
) {
    val key: String get() = "$computer/${item.id}"
}

/** Every computer's work in progress as one list, last touched first. */
internal data class MergedWork(
    val items: List<PlacedWork>,
    /** The names of the projects still being read. */
    val reading: List<String>,
    /** What may be missing or out of date, each once, with whose it is where it isn't everything's. */
    val problems: List<String>,
) {
    companion object {
        fun of(all: List<ListedWork>): MergedWork {
            val placed = all.flatMap { one ->
                val names = one.work?.projects.orEmpty().associate { it.id to it.name }
                one.work?.items.orEmpty().map { item ->
                    PlacedWork(one.computer, item, names[item.project].orEmpty(), item.sessions.mapNotNull(one.states::get).minOrNull())
                }
            }
            val live = all.filter { it.live }.mapTo(HashSet()) { it.computer }
            // A pull request is one, however many computers know it: it is read where its work is.
            val best = compareByDescending<PlacedWork> { it.item.sessions.isNotEmpty() }
                .thenByDescending { it.item.branch != null }
                .thenByDescending { it.computer in live }
            val items = placed.groupBy { it.item.pullRequest?.url?.ifBlank { null } ?: it.key }.values
                .map { same -> same.minWith(best) }
                .sortedByDescending { it.item.touchedAt }
            return MergedWork(
                items,
                reading = all.flatMap { one -> one.work?.projects.orEmpty().filter { it.reading }.map { it.name } }.distinct(),
                problems = all.flatMap { one -> problemsOf(one, several = all.size > 1) }
                    .groupBy({ it.first }, { it.second })
                    .map { (problem, whose) -> if (null in whose) problem else "${whose.filterNotNull().distinct().joinToString()}: $problem" },
            )
        }

        /** Each problem, and whose it is: a computer's or some projects'; null when it is everything's. */
        private fun problemsOf(one: ListedWork, several: Boolean): List<Pair<String, String?>> {
            val whole = one.name.takeIf { several }
            val projects = one.work?.projects.orEmpty()
            val own = when {
                one.failure == null -> null
                one.work == null -> "Couldn't list the work. ${one.failure} Trying again."
                else -> "This list may be out of date. ${one.failure}"
            }
            return listOfNotNull(own?.let { it to whole }) +
                projects.filter { it.problem != null }.groupBy { it.problem.orEmpty() }
                    .map { (problem, having) -> problem to if (having.size == projects.size) whole else having.joinToString { it.name } }
        }
    }
}
