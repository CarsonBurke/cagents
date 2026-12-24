package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.FileNotKept
import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.time.Duration.Companion.days

private const val HOME = "desk\u0000me"

/** Of "warning: unused". */
private const val SHA = "129831a9aa9711d9aff794e6049fef4809c47502938bcb9a785957eae01eed02"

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
        store().save(HOME, "session/with:odd chars", Draft("Also check the credit notes", listOf(photo)))
        assertEquals(Draft("Also check the credit notes", listOf(photo)), store().load(HOME, "session/with:odd chars"))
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
        drafts.save(HOME, "s", Draft("a", listOf(photo)))
        val image = dir.listFiles().orEmpty().single { it.name.endsWith(".image") }
        image.setLastModified(1)
        drafts.save(HOME, "s", Draft("ab", listOf(photo)))
        drafts.save(HOME, "s", Draft("abc", listOf(photo.copy())))
        assertEquals(1, image.lastModified())
        // Another photo replaces it.
        val other = ImageAttachment("q.png", "B".repeat(1000))
        drafts.save(HOME, "s", Draft("abc", listOf(other)))
        assertEquals(Draft("abc", listOf(other)), store().load(HOME, "s"))
        // And none leaves no photo behind.
        drafts.save(HOME, "s", Draft("abc"))
        assertEquals(1, files().size)
    }

    private fun DraftStore.takes(name: String, content: String, limit: Long = 1000) =
        take(name, limit, content.byteInputStream())

    @Test
    fun aPhoneThatCantKeepAFileIsToldFromAFileThatCantBeRead() {
        val unwritable = DraftStore(File(dir, "taken").apply { writeText("not a folder") })
        assertFailsWith<FileNotKept> { unwritable.takes("build.log", "warning: unused") }
        val unreadable = object : InputStream() {
            override fun read(): Int = throw IOException("gone")
        }
        assertEquals("gone", assertFailsWith<IOException> { store().take("build.log", 1000, unreadable) }.message)
    }

    @Test
    fun aPickedFileIsReadInPartsUntilNoDraftNamesIt() {
        val drafts = store()
        val log = drafts.takes("build.log", "warning: unused")!!
        val notes = drafts.takes("notes.pdf", "%PDF")!!
        assertEquals(SHA, log.sha256)
        drafts.save(HOME, "s", Draft("Look", files = listOf(log, notes)))
        // Typing, and the app ending, keep them.
        drafts.save(HOME, "s", Draft("Look at", files = listOf(log, notes)))
        val later = store()
        assertEquals(Draft("Look at", files = listOf(log, notes)), later.load(HOME, "s"))
        assertEquals("unused", later.read(log, 9, 6).decodeToString())
        // One is taken off, and the other goes with the message.
        later.save(HOME, "s", Draft("Look at", files = listOf(log)))
        assertFailsWith<IOException> { later.read(notes, 0, 1) }
        later.forget(HOME, "s", Draft("Look at", files = listOf(log)))
        assertEquals(emptyList<String>(), files())
    }

    @Test
    fun whatWasWrittenSinceAMessageComesOffItWhole() {
        val photo = ImageAttachment("photo.png", "first")
        val sent = Draft("Look \n", listOf(photo))
        val since = Draft("\nAnd here", listOf(photo.copy(pngBase64 = "second")))
        assertEquals("Look\n\n\nAnd here", sent.followedBy(since).text)
        assertEquals(since, sent.followedBy(since).after(sent))
        assertEquals(sent, sent.followedBy(Draft()))
        assertEquals(Draft(), sent.after(sent))
        // Only a photo went, or only one was added.
        val alone = Draft(images = listOf(photo))
        assertEquals(Draft("Look"), alone.followedBy(Draft("Look")).after(alone))
        assertEquals(alone, Draft("Look").followedBy(alone).after(Draft("Look")))
        // Changed since, it is another message.
        assertNull(Draft("Look again").after(Draft("Look")))
        assertNull(Draft("Look").after(sent))
        assertNull(Draft().after(sent))
    }

    @Test
    fun aFileMovedToAnotherConversationsDraftStays() {
        val drafts = store()
        val log = drafts.takes("build.log", "warning")!!
        val draft = Draft("Look", files = listOf(log))
        drafts.save(HOME, "a", draft)
        drafts.save(HOME, "b", draft)
        drafts.forget(HOME, "a", draft)
        assertEquals("warning", drafts.read(log, 0, 7).decodeToString())
    }

    @Test
    fun aFileTooLargeOrEmptyLeavesNothingAndOneNoDraftKeptGoesInTime() {
        val drafts = store()
        assertNull(drafts.takes("core.bin", "12345", limit = 4))
        assertEquals(0L, drafts.takes("empty.txt", "")!!.size)
        assertEquals(emptyList<String>(), files())
        val stray = drafts.takes("build.log", "warning")!!
        drafts.save(HOME, "s", Draft("a"))
        assertEquals("w", drafts.read(stray, 0, 1).decodeToString())
        clock += 2.days.inWholeMilliseconds
        drafts.save(HOME, "s", Draft("ab"))
        assertFailsWith<IOException> { drafts.read(stray, 0, 1) }
    }

    @Test
    fun aDraftKeepsSeveralPhotosInOrderAndLetsOneGo() {
        val drafts = store()
        val photos = (1..3).map { ImageAttachment("p$it.png", "$it".repeat(1000)) }
        drafts.save(HOME, "s", Draft("three", photos))
        assertEquals(Draft("three", photos), store().load(HOME, "s"))
        assertEquals(4, files().size)
        // Taking off the middle one moves the last into its place, and leaves no file behind.
        val two = listOf(photos[0], photos[2])
        drafts.save(HOME, "s", Draft("two", two))
        assertEquals(Draft("two", two), store().load(HOME, "s"))
        assertEquals(3, files().size)
        drafts.save(HOME, "s", Draft())
        assertEquals(emptyList<String>(), files())
    }

    @Test
    fun aDraftOfOnePhotoFromBeforeSeveralIsRead() {
        // As a release that kept one photo per draft wrote it.
        val photo = ImageAttachment("old.png", "AAAA")
        store().save(HOME, "s", Draft("x", listOf(photo)))
        val text = dir.listFiles().orEmpty().single { it.name.endsWith(".json") }
        val digest = Regex("\"digest\":\"([0-9a-f]+)\"").find(text.readText())!!.groupValues[1]
        text.writeText("""{"computer":"desk\u0000me","session":"s","text":"x","imageName":"old.png","imageDigest":"$digest"}""")
        assertEquals(Draft("x", listOf(photo)), store().load(HOME, "s"))
    }

    @Test
    fun aPhotoFromAnotherWriteIsNotTakenForTheDrafts() {
        store().save(HOME, "s", Draft("text", listOf(ImageAttachment("p.png", "AAAA"))))
        dir.listFiles().orEmpty().single { it.name.endsWith(".image") }.writeText("BBBB")
        assertEquals(Draft("text"), store().load(HOME, "s"))
    }

    @Test
    fun anEmptyDraftForgetsTheOneKept() {
        store().save(HOME, "s", Draft("half a thought", listOf(ImageAttachment("p.png", "AAAA"))))
        store().save(HOME, "s", Draft())
        assertNull(store().load(HOME, "s"))
        assertEquals(emptyList<String>(), files())
    }

    @Test
    fun keepsOnlyTheNewestDrafts() {
        val drafts = store(limit = 3)
        for (i in 1..5) {
            clock += 1_000
            drafts.save(HOME, "s$i", Draft("draft $i", listOf(ImageAttachment("p.png", "AA$i"))))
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
    fun removingAComputerForgetsItsDraftsAndNoOthers() {
        store().save(HOME, "a", Draft("one"))
        store().save(HOME, "b", Draft(images = listOf(ImageAttachment("p.png", "AAAA"))))
        // The same session ID on another computer is another chat.
        store().save("laptop", "a", Draft("theirs"))
        assertEquals(2, store().count(HOME))
        store().forgetAll(HOME)
        assertNull(store().load(HOME, "a"))
        assertNull(store().load(HOME, "b"))
        assertEquals(Draft("theirs"), store().load("laptop", "a"))
        assertEquals(0, store().count(HOME))
    }

    @Test
    fun aDraftThatCantBeWrittenIsReportedNotThrown() = runBlocking {
        val scope = CoroutineScope(SupervisorJob())
        val failures = mutableListOf<Throwable>()
        // A file where the directory should be: nothing can be written.
        val blocked = File(dir, "blocked").apply { writeText("") }
        val drafts = Drafts(DraftStore(blocked), scope, known = { it == HOME }) { synchronized(failures) { failures += it } }
        drafts.save(HOME, "s", Draft("lost"))
        // Reads wait behind the writes asked for before them.
        assertNull(drafts.load(HOME, "s"))
        assertIs<java.io.IOException>(synchronized(failures) { failures.single() })
        scope.cancel()
    }
}
