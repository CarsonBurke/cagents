package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.OutgoingFile
import dev.cagents.mobile.client.RemoteController
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.fileName
import dev.cagents.mobile.client.fileSize
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.MessageOutcome
import dev.cagents.mobile.protocol.SendMode
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlin.io.encoding.Base64
import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.minutes

private const val S = "8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10"

@OptIn(ExperimentalCoroutinesApi::class)
class FileUploadTest {
    private val bridge = FakeBridge()

    private class Bytes(override val name: String, val bytes: ByteArray) : OutgoingFile {
        override val id = "id of $name"
        override val size get() = bytes.size.toLong()
        override val sha256 = "0".repeat(64)
        override suspend fun read(offset: Long, count: Int) = bytes.copyOfRange(offset.toInt(), offset.toInt() + count)
    }

    private fun file(name: String, size: Int) = Bytes(name, ByteArray(size) { (it % 251).toByte() })

    private fun TestScope.controller() =
        RemoteController(backgroundScope, bridge, ControllerConfig(pingInterval = 10.hours), Random(1), testScheduler.timeSource)

    private suspend fun TestScope.opened(controller: RemoteController, vararg features: String): FakeConnection {
        controller.start()
        val connection = bridge.acceptWelcomed(*features)
        controller.open(S)
        connection.ok(connection.expect("conversation.watch"))
        runCurrent()
        return connection
    }

    private fun FakeConnection.received(request: JsonObject, bytes: Long) =
        send("""{"type":"ok","id":${request.id},"received":$bytes}""")

    private fun JsonObject.text(name: String) = params[name]!!.jsonPrimitive.content

    @Test
    fun filesGoInPartsAheadOfTheMessageThatNamesThem() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "attach_files")
        val files = listOf(file("build.log", 100_000), file("notes.pdf", 10))
        val progress = mutableListOf<Float?>()
        val sending = async { controller.sendFiles(S, "Look", SendMode.Queue, emptyList(), files, progress::add) }

        val got = LinkedHashMap<String, ByteArray>()
        var request = connection.expect("file.stage")
        while (request.op == "file.stage") {
            val before = got[request.text("upload")] ?: ByteArray(0)
            assertEquals(before.size.toLong(), request.params["offset"]!!.jsonPrimitive.long)
            got[request.text("upload")] = before + Base64.decode(request.text("base64"))
            // The next part waits for this one's answer.
            runCurrent()
            assertTrue(connection.isQuiet())
            connection.ok(request)
            request = connection.nextRequest()
        }
        assertEquals("conversation.send_files", request.op)
        assertEquals(got.keys.toList(), request.params["files"]!!.jsonArray.map { it.jsonPrimitive.content })
        files.zip(got.values).forEach { (file, bytes) -> assertContentEquals(file.bytes, bytes) }
        connection.ok(request)
        sending.await()
        assertEquals(listOf(0f, 1f, null), listOf(progress.first(), progress[progress.size - 2], progress.last()))
        assertTrue(connection.isQuiet())
    }

    @Test
    fun aRefusedFileIsDroppedAndTheMessageNeverGoes() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "attach_files")
        val sending = async { runCatching { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("core.bin", 10)), {}) } }
        val part = connection.expect("file.stage")
        connection.error(part, "bad_request", "The computer doesn't have room for core.bin.")
        val drop = connection.expect("file.discard")
        assertEquals(part.text("upload"), drop.params["uploads"]!!.jsonArray.single().jsonPrimitive.content)
        assertEquals("The computer doesn't have room for core.bin.", assertIs<RequestFailed>(sending.await().exceptionOrNull()).message)
    }

    @Test
    fun cancellingWhileFilesGoSendsNoMessage() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "attach_files")
        val sending = async { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("core.bin", 10)), {}) }
        connection.expect("file.stage")
        sending.cancel()
        assertEquals("file.discard", connection.nextRequest().op)
    }

    /** The message at the end needs the watch: the computer refuses one to a conversation nobody follows. */
    @Test
    fun aConversationLeftWhileFilesGoIsWatchedUntilTheMessageIsAnswered() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "attach_files")
        val sending = async { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) }
        val part = connection.expect("file.stage")
        controller.close(S)
        runCurrent()
        connection.ok(part)
        val message = connection.nextRequest()
        assertEquals("conversation.send_files", message.op)
        runCurrent()
        assertTrue(connection.isQuiet())
        connection.ok(message)
        sending.await()
        assertEquals("conversation.unwatch", connection.nextRequest().op)
    }

    @Test
    fun puttingTheAppAwayWaitsForTheFilesOnTheirWayButNotForever() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "attach_files")
        val sending = async { runCatching { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) } }
        connection.expect("file.stage")
        controller.setForeground(false)
        advanceTimeBy(5.minutes)
        assertEquals(ConnectionState.Connected, controller.state.value.connection)
        controller.state.first { it.connection == ConnectionState.Offline }
        assertTrue(assertIs<ConnectionLost>(sending.await().exceptionOrNull()).unsent)
    }

    @Test
    fun aConnectionLostWhileFilesGoLeavesTheMessageUnsent() = runTest {
        assertTrue(lost(whole = false).unsent)
    }

    /** It isn't sent again, here or by the controller. */
    @Test
    fun aConnectionLostBeforeTheMessagesAnswerSaysItMayHaveGone() = runTest {
        assertFalse(lost(whole = true).unsent)
    }

    @Test
    fun aDroppedConnectionCarriesOnFromWhatTheComputerHas() = runTest {
        val controller = controller()
        val serves = arrayOf("conversation_details", "attach_files", "resume_uploads")
        val first = opened(controller, *serves)
        val file = file("build.log", 100_000)
        val progress = mutableListOf<Float?>()
        val sending = async { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file), progress::add) }

        val asked = first.nextRequest()
        assertEquals("file.resume", asked.op)
        assertEquals(file.id, asked.text("upload"))
        first.received(asked, 0)
        first.ok(first.nextRequest())
        assertEquals("file.stage", first.nextRequest().op)
        // The computer has that part, though its answer is lost, and the person has put the app away.
        controller.setForeground(false)
        first.hangUp()

        val second = bridge.acceptWelcomed(*serves)
        val again = second.expect("file.resume")
        assertEquals(file.id, again.text("upload"))
        second.received(again, 98_304)
        val rest = second.nextRequest()
        assertEquals("file.stage", rest.op)
        assertEquals(98_304, rest.params["offset"]!!.jsonPrimitive.long)
        assertContentEquals(file.bytes.copyOfRange(98_304, 100_000), Base64.decode(rest.text("base64")))
        second.ok(rest)
        val message = second.nextRequest()
        assertEquals("conversation.send_files", message.op)
        second.ok(message)
        sending.await()
        assertTrue(0.98304f in progress)
    }

    /** The computer refuses a message to a conversation nobody follows, also one closed since. */
    @Test
    fun theNextConnectionFollowsTheConversationBeforeTheMessageGoes() = runTest {
        val controller = controller()
        val serves = arrayOf("conversation_details", "attach_files", "resume_uploads")
        val first = opened(controller, *serves)
        val sending = async { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) }
        first.expect("file.resume")
        controller.close(S)
        first.hangUp()

        val second = bridge.acceptWelcomed(*serves)
        val watch = second.expect("conversation.watch")
        runCurrent()
        assertTrue(second.isQuiet())
        second.ok(watch)
        second.received(second.nextRequest(), 3)
        val message = second.nextRequest()
        assertEquals("conversation.send_files", message.op)
        second.ok(message)
        sending.await()
        assertEquals("conversation.unwatch", second.nextRequest().op)
    }

    /** It is what the connection the message itself goes over leads to that can say what became of it. */
    @Test
    fun theMessageNamesWhatItGoesToRightBeforeItGoes() = runTest {
        val controller = controller()
        val serves = arrayOf("conversation_details", "attach_files", "resume_uploads", "message_keys")
        controller.start()
        val first = bridge.acceptWelcomed(*serves, service = "first")
        controller.open(S)
        first.ok(first.expect("conversation.watch"))
        runCurrent()
        val went = mutableListOf<String?>()
        val sending = async {
            controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}, key = "k") { went += it }
        }
        first.expect("file.resume")
        first.hangUp()
        val second = bridge.acceptWelcomed(*serves, service = "second")
        second.received(second.expect("file.resume"), 3)
        val message = second.expect("conversation.send_files")
        assertEquals("k", message.text("key"))
        assertEquals(listOf<String?>("second"), went)
        second.ok(message)
        sending.await()

        val asking = async { controller.messageOutcome("k", "second") }
        val asked = second.nextRequest()
        assertEquals(listOf("message.outcome", "k", "second"), listOf(asked.op, asked.text("key"), asked.text("service")))
        second.send("""{"type":"ok","id":${asked.id},"message":"sent"}""")
        assertEquals(MessageOutcome.Sent, asking.await())
    }

    /** It could never be asked about it. */
    @Test
    fun aComputerWithoutKeysIsSentNone() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details")
        val went = mutableListOf<String?>()
        val sending = async { controller.send(S, "Look", SendMode.Send, key = "k") { went += it } }
        val message = connection.expect("conversation.send")
        assertFalse("key" in message.params)
        assertEquals(listOf<String?>(null), went)
        connection.ok(message)
        sending.await()
    }

    /** Only the files are carried on with: the message may be there already. */
    @Test
    fun aMessageWhoseAnswerIsLostIsNeverSentOverTheNextConnection() = runTest {
        val controller = controller()
        val serves = arrayOf("conversation_details", "attach_files", "resume_uploads")
        val first = opened(controller, *serves)
        val sending = async { runCatching { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) } }
        first.received(first.expect("file.resume"), 3)
        first.expect("conversation.send_files")
        first.hangUp()
        assertFalse(assertIs<ConnectionLost>(sending.await().exceptionOrNull()).unsent)
        val second = bridge.acceptWelcomed(*serves)
        second.ok(second.expect("conversation.watch"))
        runCurrent()
        assertTrue(second.isQuiet())
    }

    @Test
    fun filesNeverCarryOnToAnotherComputer() = runTest {
        val controller = controller()
        val serves = arrayOf("conversation_details", "attach_files", "resume_uploads")
        val first = opened(controller, *serves)
        val sending = async { runCatching { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) } }
        first.expect("file.resume")
        controller.restart(computerChanged = true)
        bridge.acceptWelcomed(*serves)
        assertTrue(assertIs<ConnectionLost>(sending.await().exceptionOrNull()).unsent)
    }

    /** What sending fails with when the connection ends, once the file is [whole] or before. */
    private suspend fun TestScope.lost(whole: Boolean): ConnectionLost {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "attach_files")
        val sending = async { runCatching { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) } }
        val part = connection.expect("file.stage")
        if (whole) {
            connection.ok(part)
            connection.expect("conversation.send_files")
        }
        connection.hangUp()
        return assertIs<ConnectionLost>(sending.await().exceptionOrNull())
    }

    @Test
    fun aComputerThatTakesNoFilesIsSentNone() = runTest {
        val controller = controller()
        val connection = opened(controller, "conversation_details", "multiple_images")
        val refused = runCatching { controller.sendFiles(S, "Look", SendMode.Send, emptyList(), listOf(file("a.txt", 3)), {}) }
        assertEquals(ErrorCode.UnknownOp, assertIs<RequestFailed>(refused.exceptionOrNull()).code)
        assertTrue(connection.isQuiet())
    }

    @Test
    fun aFileNameIsShortOnOneLineAndNeverAPath() {
        assertEquals("build.log", fileName("build.log"))
        assertEquals("passwd", fileName("../../etc/passwd"))
        assertEquals("ab.txt", fileName("a\nb.txt"))
        assertEquals("File", fileName(null))
        assertEquals("File", fileName("a/"))
        val long = fileName("é".repeat(300) + ".pdf")
        assertTrue(long.encodeToByteArray().size in 250..255 && long.endsWith("é.pdf"), long)
    }

    @Test
    fun sizesReadAsOnTheDesktop() {
        assertEquals(
            listOf("9 bytes", "1 KB", "2 KB", "1 MB", "1.1 MB", "32 MB"),
            listOf(9L, 1024L, 1025L, 1024 * 1024L, 1024 * 1024L + 1, 32 * 1024 * 1024L).map(::fileSize),
        )
    }
}
