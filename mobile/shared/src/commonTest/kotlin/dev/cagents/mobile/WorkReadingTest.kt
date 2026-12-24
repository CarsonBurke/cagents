package dev.cagents.mobile

import dev.cagents.mobile.client.WorkReading
import dev.cagents.mobile.client.committedCount
import dev.cagents.mobile.client.everyFile
import dev.cagents.mobile.client.readWork
import dev.cagents.mobile.client.uncommittedCount
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.PullRequestPage
import dev.cagents.mobile.protocol.WorkChanges
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** What a page shows as an item is read: what GitHub has, then what it changes. */
class WorkReadingTest {
    private val local = WorkItem("i", branch = "b", pullRequest = WorkPullRequest(12))

    private fun changes(range: String?, vararg paths: String) = WorkChanges(range, files = paths.map { FileChange(it) })

    private class Reads(val page: suspend () -> PullRequestPage, val changes: suspend (String?) -> WorkChanges) {
        val ranges = mutableListOf<String?>()
        val shown = mutableListOf<WorkReading>()

        suspend fun read(item: WorkItem, held: WorkReading = WorkReading(), askGitHub: Boolean = true): WorkReading {
            readWork(item, held, askGitHub, { page() }, { _, range -> ranges += range; changes(range) }) { shown += it }
            return shown.last()
        }
    }

    @Test
    fun aPullRequestIsReadBeforeWhatItChanges() = runTest {
        val reads = Reads({ PullRequestPage(12, range = "m..h") }, { changes(it, "a") })
        assertEquals("m..h", reads.read(local).changes?.range)
        assertEquals(listOf<String?>("m..h"), reads.ranges)
        assertEquals(listOf(true, true, true, false), reads.shown.map { it.reading })
        assertEquals(listOf(null, 12L, 12L, 12L), reads.shown.map { it.pullRequest?.number })
    }

    @Test
    fun workOnTheComputerAsksGitHubNothing() = runTest {
        val held = WorkReading(PullRequestPage(12, range = "m..h"), changes = changes("m..h", "a"))
        val reads = Reads({ error("not asked") }, { changes(it, "a", "b") })
        val done = reads.read(local, held, askGitHub = false)
        assertNull(done.pullRequestFailure)
        assertEquals(listOf("a", "b"), done.changes?.files?.map { it.path })
        assertTrue(reads.shown.all { it.changes != null }, "what was there stays until the answer")
    }

    @Test
    fun aBranchAloneAsksGitHubNothing() = runTest {
        val reads = Reads({ error("not asked") }, { changes("m..h", "a") })
        val done = reads.read(local.copy(pullRequest = null))
        assertNull(done.pullRequestFailure)
        assertEquals("m..h", done.changes?.range)
    }

    @Test
    fun withoutGitHubTheBranchHereStillShows() = runTest {
        val reads = Reads({ throw IllegalStateException("GitHub is away") }, { changes("m..h", "a") })
        val done = reads.read(local)
        assertEquals("GitHub is away", done.pullRequestFailure)
        assertEquals("m..h", done.changes?.range)
        assertEquals(listOf<String?>(null), reads.ranges)
    }

    @Test
    fun withoutGitHubTheBranchHereIsStillFollowed() = runTest {
        var files = arrayOf("a")
        val reads = Reads({ throw IllegalStateException("GitHub is away") }, { changes("m..h", *files) })
        val first = reads.read(local)
        files = arrayOf("a", "b")
        assertEquals(listOf("a", "b"), reads.read(local, first).changes?.files?.map { it.path })
    }

    @Test
    fun aPullRequestThatIsNotHereSaysNothingOfItsChangesWithoutGitHub() = runTest {
        val reads = Reads({ throw IllegalStateException("GitHub is away") }, { error("nothing to compare") })
        val done = reads.read(local.copy(branch = null))
        assertEquals("GitHub is away", done.pullRequestFailure)
        assertNull(done.changes)
        assertNull(done.changesFailure)
        assertFalse(done.reading)
    }

    @Test
    fun whatCouldNotBeReadSaysWhyAndKeepsWhatWas() = runTest {
        val held = WorkReading(PullRequestPage(12, title = "Held", range = "m..h"), changes = changes("m..h", "a"))
        val done = Reads({ throw IllegalStateException("GitHub is away") }, { throw IllegalStateException("No repository") }).read(local, held)
        assertEquals("GitHub is away", done.pullRequestFailure)
        assertEquals("No repository", done.changesFailure)
        assertEquals("Held", done.pullRequest?.title)
        assertEquals("m..h", done.changes?.range)
        assertFalse(done.reading)
        // Read again, the failures go.
        val again = Reads({ PullRequestPage(12, range = "m..h") }, { changes("m..h", "a") }).read(local, done)
        assertNull(again.pullRequestFailure)
        assertNull(again.changesFailure)
    }

    @Test
    fun uncommittedFilesComeFirstAndAreReadWithoutARange() {
        val files = WorkChanges("a..b", files = listOf(FileChange("x", from = "w")), uncommitted = listOf(FileChange("x"))).everyFile
        assertEquals(listOf(null, "a..b"), files.map { it.range })
        assertEquals("w", files[1].call("i", "next").from)
        assertEquals("next", files[1].call("i", "next").cursor)
    }

    @Test
    fun filesTooManyToListAreCountedWhereTheyBelong() {
        fun counts(changes: WorkChanges) = changes.uncommittedCount to changes.committedCount
        val two = listOf(FileChange("a"), FileChange("b"))
        assertEquals(2L to 2L, counts(WorkChanges(files = two, uncommitted = two)))
        assertEquals(205L to 40L, counts(WorkChanges(uncommitted = two, moreFiles = 243, moreUncommitted = 203)))
        // An older computer doesn't say, but listed all that isn't committed before any of the commits' files.
        assertEquals(2L to 42L, counts(WorkChanges(files = two, uncommitted = two, moreFiles = 40)))
        assertEquals(null to null, counts(WorkChanges(uncommitted = two, moreFiles = 40)))
    }
}
