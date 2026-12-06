package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.protocol.ImageAttachment
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.time.Duration.Companion.days

class DraftStoreTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private var clock = 1_000_000_000_000L

    /** A store as the app would make it again after Android ended it: only the directory is shared. */
    private fun store(limit: Int = 20) = DraftStore(dir, limit = limit, maxAge = 30.days, now = { clock })

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    @Test
    fun aDraftWithItsPhotoOutlivesTheApp() {
        val photo = ImageAttachment("receipt.png", "iVBORw0KGgo=")
        store().save("session/with:odd chars", Draft("Also check the credit notes", photo))
        assertEquals(Draft("Also check the credit notes", photo), store().load("session/with:odd chars"))
        assertNull(store().load("another session"))
    }

    @Test
    fun anEmptyDraftForgetsTheOneKept() {
        store().save("s", Draft("half a thought"))
        store().save("s", Draft())
        assertNull(store().load("s"))
        assertEquals(emptyList(), dir.listFiles().orEmpty().toList())
    }

    @Test
    fun keepsOnlyTheNewestDrafts() {
        val drafts = store(limit = 3)
        for (i in 1..5) {
            clock += 1_000
            drafts.save("s$i", Draft("draft $i"))
        }
        assertEquals(listOf(null, null, "draft 3", "draft 4", "draft 5"), (1..5).map { drafts.load("s$it")?.text })
    }

    @Test
    fun anOldDraftIsForgotten() {
        store().save("old", Draft("from last month"))
        clock += 31.days.inWholeMilliseconds
        assertNull(store().load("old"))
        // Pruned once another is written.
        store().save("new", Draft("today"))
        assertEquals(1, dir.listFiles().orEmpty().size)
    }

    @Test
    fun anUnreadableDraftIsNone() {
        store().save("s", Draft("fine"))
        dir.listFiles().orEmpty().single().writeText("{not json")
        assertNull(store().load("s"))
    }

    @Test
    fun clearForgetsEveryDraft() {
        store().save("a", Draft("one"))
        store().save("b", Draft(image = ImageAttachment("p.png", "AAAA")))
        store().clear()
        assertNull(store().load("a"))
        assertNull(store().load("b"))
    }
}
