package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkProject

/** The work in progress one computer listed, for [MergedWork.of]. */
internal class ListedWork(
    val computer: String,
    val name: String,
    /** Null until it has listed it. */
    val work: Work?,
    /** Whether its cagents can't list work, and [work] is only the [branchesOf] its agents. */
    val outdated: Boolean = false,
    /** Why [work] may be out of date, or isn't there. */
    val failure: String? = null,
    val live: Boolean = true,
    /** What each session's row would mark, by its ID. */
    val states: Map<String, RowState> = emptyMap(),
    /** The sessions that finished since the person last read what they did. */
    val finished: Set<String> = emptySet(),
)

/** A branch or pull request, and the computer to read it on. */
internal class PlacedWork(
    val computer: String,
    val item: WorkItem,
    /** Its project's name. */
    val project: String,
    /** The most pressing state of the agents on it. */
    val state: RowState?,
    /** The session it opens, on a computer that can't show the work itself. */
    val session: String? = null,
    /** Whether an agent finished on it since the person last read it. */
    val unread: Boolean = false,
) {
    val key: String get() = "$computer/${item.id}"
    val place: WorkPlace get() = WorkPlace(computer, item.id)
}

/** The worktrees agents of [tree] work in, by branch, for a computer whose cagents doesn't list its work. */
internal fun branchesOf(tree: AgentsTree): Work = Work(
    projects = tree.projects.map { WorkProject(it.id, it.name) },
    items = tree.projects.flatMap { project ->
        (project.channels.flatMap { it.entries } + project.loose)
            .flatMap { listOf(it.session) + it.agents }
            .groupBy { it.worktree }
            .mapNotNull { (branch, sessions) ->
                branch?.let {
                    WorkItem(
                        id = "agents/${project.id}/$it", project = project.id, title = it, branch = it,
                        sessions = sessions.sortedWith(AgentsTree.SessionOrder).map { one -> one.id },
                        touchedAt = sessions.mapNotNull { one -> one.activeAt }.maxOrNull(),
                    )
                }
            }
    },
)

/** Every computer's work in progress as one list, last touched first. */
internal data class MergedWork(
    val items: List<PlacedWork>,
    /** The names of the projects still being read, and of the computers that haven't answered. */
    val reading: List<String>,
    /** What may be missing or out of date, each once, with whose it is where it isn't everything's. */
    val problems: List<String>,
    /** Whether every computer has said what it has, so that nothing listed is nothing in progress. */
    val complete: Boolean = true,
) {
    companion object {
        fun of(all: List<ListedWork>): MergedWork {
            val placed = all.flatMap { one ->
                val names = one.work?.projects.orEmpty().associate { it.id to it.name }
                one.work?.items.orEmpty().map { item ->
                    PlacedWork(one.computer, item, names[item.project].orEmpty(), item.sessions.mapNotNull(one.states::get).minOrNull(), item.sessions.firstOrNull().takeIf { one.outdated }, item.sessions.any(one.finished::contains))
                }
            }
            val live = all.filter { it.live }.mapTo(HashSet()) { it.computer }
            // A pull request is one, however many computers know it: it is read where its work is.
            val best = compareByDescending<PlacedWork> { it.item.sessions.isNotEmpty() }
                .thenByDescending { it.item.branch != null }
                .thenByDescending { it.computer in live }
            val items = placed.groupBy { it.item.pullRequest?.url?.ifBlank { null } ?: it.key }.values
                .map { same ->
                    val shown = same.minWith(best)
                    // Agents on it elsewhere count too.
                    if (same.size == 1) shown else PlacedWork(shown.computer, shown.item, shown.project, same.mapNotNull { it.state }.minOrNull(), shown.session, shown.unread)
                }
                .sortedByDescending { it.item.touchedAt }
            return MergedWork(
                items,
                reading = all.flatMap { one ->
                    if (one.work == null && one.failure == null && one.live) listOf(one.name)
                    else one.work?.projects.orEmpty().filter { it.reading }.map { it.name }
                }.distinct(),
                problems = all.flatMap { one -> problemsOf(one, several = all.size > 1) }
                    .groupBy({ it.first }, { it.second })
                    .map { (problem, whose) -> if (null in whose) problem else "${whose.filterNotNull().distinct().joinToString()}: $problem" },
                complete = all.all { it.work != null },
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

/**
 * What agents finished since the person last looked, told apart by where it
 * is read: work of their own in Work's list, and everything else, such as a
 * question answered, in the chat.
 */
internal class FinishedWork(
    val toRead: List<PlacedWork>,
    val others: List<PlacedEntry>,
    /** Whether a computer has yet to say which of the two some of it is. */
    val unsorted: Boolean = false,
) {
    val isEmpty: Boolean get() = toRead.isEmpty() && others.isEmpty() && !unsorted

    companion object {
        fun of(finished: List<PlacedEntry>, listed: List<ListedWork>): FinishedWork {
            // Only what Work can show: an older computer's is only its agents' branches.
            val work = MergedWork.of(listed.filterNot { it.outdated }).items.filter { it.unread }
            val read = work.flatMapTo(HashSet()) { one -> one.item.sessions.map { one.computer to it } }
            // Not listed yet, it isn't known which it is: a card would only turn into the other.
            val unknown = listed.filter { !it.outdated && it.live && it.work == null && it.failure == null }.mapTo(HashSet()) { it.computer }
            val (unsorted, sorted) = finished.partition { it.entry.ask == Ask.Finished && it.computer in unknown && it.entry.session?.worktree != null }
            return FinishedWork(
                work,
                sorted.filterNot { it.entry.ask == Ask.Finished && (it.computer to it.entry.session?.id) in read },
                unsorted.isNotEmpty(),
            )
        }
    }
}
