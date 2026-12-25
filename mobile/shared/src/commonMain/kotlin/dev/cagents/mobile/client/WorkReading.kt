package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.PullRequestPage
import dev.cagents.mobile.protocol.WorkChanges
import dev.cagents.mobile.protocol.WorkItem
import kotlinx.coroutines.CancellationException

/** What the app has read of a [WorkItem] beyond its row in the list. */
data class WorkReading(
    val pullRequest: PullRequestPage? = null,
    /** Why the pull request couldn't be read; what was read before stays. */
    val pullRequestFailure: String? = null,
    val changes: WorkChanges? = null,
    val changesFailure: String? = null,
    val reading: Boolean = false,
)

/**
 * Reads an item: its pull request from GitHub, when [askGitHub] or nothing is
 * held of it, then what it changes. The pull request says what its commits are
 * compared with, which for one that builds on another isn't the default
 * branch, so its changes wait for it. Where GitHub can't say, the branch on
 * the computer is compared with the default branch rather than showing none.
 *
 * [show] is given each step's reading, from [held] on.
 */
suspend fun readWork(
    item: WorkItem,
    held: WorkReading,
    askGitHub: Boolean,
    readPullRequest: suspend (item: String) -> PullRequestPage,
    readChanges: suspend (item: String, range: String?) -> WorkChanges,
    show: (WorkReading) -> Unit,
) {
    var now = held.copy(reading = true)
    fun step(next: WorkReading) {
        now = next
        show(next)
    }
    step(now)
    if (item.pullRequest != null && (askGitHub || held.pullRequest == null)) {
        try {
            step(now.copy(pullRequest = readPullRequest(item.id), pullRequestFailure = null))
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            step(now.copy(pullRequestFailure = e.message ?: "The computer couldn't read this pull request."))
        }
    }
    val range = if (item.pullRequest == null) null else now.pullRequest?.range
    val unanswered = now.pullRequest == null || now.changes == null
    if (range != null || item.pullRequest == null || (item.branch != null && unanswered)) {
        try {
            step(now.copy(changes = readChanges(item.id, range), changesFailure = null))
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            step(now.copy(changesFailure = e.message ?: "The computer couldn't say what this changes."))
        }
    }
    step(now.copy(reading = false))
}

/** A file [WorkChanges] lists: one of its commits', or with no [range], an uncommitted one. */
data class WorkFile(val change: FileChange, val range: String?) {
    fun call(item: String, cursor: String? = null) =
        Call.ReadWorkFile(item, change.path, change.from, range, cursor)
}

/** Every file, in the order a page lists them: what is not committed, then the commits'. */
val WorkChanges.everyFile: List<WorkFile>
    get() = uncommitted.map { WorkFile(it, null) } + files.map { WorkFile(it, range) }

/**
 * How many of the files left out aren't committed. Those are listed first,
 * so an older computer that doesn't say left none out if it listed any file
 * of the commits'; null when it can't be told.
 */
private val WorkChanges.uncommittedLeftOut: Int?
    get() = moreUncommitted ?: 0.takeIf { moreFiles == 0 || files.isNotEmpty() }

/** How many files aren't committed, listed or not; null when only that there are more than are listed is known. */
val WorkChanges.uncommittedCount: Long? get() = uncommittedLeftOut?.let { uncommitted.size.toLong() + it }

/** As [uncommittedCount], of the files the commits change. */
val WorkChanges.committedCount: Long? get() = uncommittedLeftOut?.let { files.size.toLong() + moreFiles - it }
