package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.time.Duration.Companion.days

private const val HOME = "desk\u0000me"

class DraftStoreTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private var clock = 1_000_000_000_000L

    /** A store as the app would make it again after Android ended it: only the directory is shared. */
    private fun store(limit: Int = 20) = DraftStore(dir, limit = limit, maxAge = 30.days, now = { clock })

    private fun files() = dir.listFiles().orEmpty().map { it.name }.sorted()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    @Test
    fun aDraftWithItsPhotoOutlivesTheApp() {
        val photo = ImageAttachment("receipt.png", "iVBORw0KGgo=")
        store().save(HOME, "session/with:odd chars", Draft("Also check the credit notes", photo))
        assertEquals(Draft("Also check the credit notes", photo), store().load(HOME, "session/with:odd chars"))
        assertNull(store().load(HOME, "another session"))
    }

    @Test
    fun anotherComputersConversationHasItsOwnDraft() {
        store().save(HOME, "s", Draft("for the desk"))
        assertNull(store().load("laptop\u0000me", "s"))
        assertEquals(Draft("for the desk"), store().load(HOME, "s"))
    }

    @Test
    fun typingDoesNotWriteThePhotoAgain() {
        val drafts = store()
        val photo = ImageAttachment("p.png", "A".repeat(1000))
        drafts.save(HOME, "s", Draft("a", photo))
        val image = dir.listFiles().orEmpty().single { it.name.endsWith(".image") }
        image.setLastModified(1)
        drafts.save(HOME, "s", Draft("ab", photo))
        drafts.save(HOME, "s", Draft("abc", photo.copy()))
        assertEquals(1, image.lastModified())
        // Another photo replaces it.
        val other = ImageAttachment("q.png", "B".repeat(1000))
        drafts.save(HOME, "s", Draft("abc", other))
        assertEquals(Draft("abc", other), store().load(HOME, "s"))
        // And none leaves no photo behind.
        drafts.save(HOME, "s", Draft("abc"))
        assertEquals(1, files().size)
    }

    @Test
    fun aPhotoFromAnotherWriteIsNotTakenForTheDrafts() {
        store().save(HOME, "s", Draft("text", ImageAttachment("p.png", "AAAA")))
        dir.listFiles().orEmpty().single { it.name.endsWith(".image") }.writeText("BBBB")
        assertEquals(Draft("text"), store().load(HOME, "s"))
    }

    @Test
    fun anEmptyDraftForgetsTheOneKept() {
        store().save(HOME, "s", Draft("half a thought", ImageAttachment("p.png", "AAAA")))
        store().save(HOME, "s", Draft())
        assertNull(store().load(HOME, "s"))
        assertEquals(emptyList(), files())
    }

    @Test
    fun keepsOnlyTheNewestDrafts() {
        val drafts = store(limit = 3)
        for (i in 1..5) {
            clock += 1_000
            drafts.save(HOME, "s$i", Draft("draft $i", ImageAttachment("p.png", "AA$i")))
        }
        assertEquals(listOf(null, null, "draft 3", "draft 4", "draft 5"), (1..5).map { drafts.load(HOME, "s$it")?.text })
        assertEquals(6, files().size)
    }

    @Test
    fun anOldDraftIsForgotten() {
        store().save(HOME, "old", Draft("from last month"))
        clock += 31.days.inWholeMilliseconds
        assertNull(store().load(HOME, "old"))
        // Pruned once another is written.
        store().save(HOME, "new", Draft("today"))
        assertEquals(1, files().size)
    }

    @Test
    fun whatAnUnfinishedWriteLeftIsCleared() {
        File(dir, "0123.json.partial").writeText("{")
        File(dir, "0123.image").writeText("AAAA")
        store().save(HOME, "s", Draft("fine"))
        assertEquals(1, files().size)
    }

    @Test
    fun anUnreadableDraftIsNone() {
        store().save(HOME, "s", Draft("fine"))
        dir.listFiles().orEmpty().single().writeText("{not json")
        assertNull(store().load(HOME, "s"))
    }

    @Test
    fun clearForgetsEveryDraft() {
        store().save(HOME, "a", Draft("one"))
        store().save(HOME, "b", Draft(image = ImageAttachment("p.png", "AAAA")))
        store().clear()
        assertNull(store().load(HOME, "a"))
        assertNull(store().load(HOME, "b"))
    }

    @Test
    fun aDraftThatCantBeWrittenIsReportedNotThrown() = runBlocking {
        val scope = CoroutineScope(SupervisorJob())
        val failures = mutableListOf<Throwable>()
        // A file where the directory should be: nothing can be written.
        val blocked = File(dir, "blocked").apply { writeText("") }
        val drafts = Drafts(DraftStore(blocked), scope, current = { HOME }) { synchronized(failures) { failures += it } }
        drafts.save(HOME, "s", Draft("lost"))
        // Reads wait behind the writes asked for before them.
        assertNull(drafts.load(HOME, "s"))
        assertIs<java.io.IOException>(synchronized(failures) { failures.single() })
        scope.cancel()
    }
}
