package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.MAX_FILE_NAME_BYTES
import dev.cagents.mobile.protocol.MAX_FILE_PART_BYTES
import dev.cagents.mobile.protocol.ServerLine
import kotlin.io.encoding.Base64
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeSource

/** A file going with a message, which stays on the phone until the computer has it all. */
interface OutgoingFile {
    /** A UUID the file keeps for as long as it may be sent, by which the computer knows it again. */
    val id: String
    val name: String
    val size: Long

    /** The whole file's SHA-256, in lowercase hex. */
    val sha256: String

    /** The [count] bytes from [offset], off the caller's thread; throws, saying why, when they can't be read. */
    suspend fun read(offset: Long, count: Int): ByteArray
}

private const val FIRST_PART_BYTES = 32 * 1024

/**
 * Sends each of [files] under its name in [uploads], a part at a time, and
 * says after each how much of them all has gone. Parts grow while the link
 * takes them quickly and shrink when it doesn't, so on a slow one an answer
 * to an agent never waits long behind a part. With [resumes], each goes on
 * from what the computer has of it.
 */
internal suspend fun stageFiles(
    files: List<OutgoingFile>,
    uploads: List<String>,
    clock: TimeSource,
    resumes: Boolean,
    send: suspend (Call) -> ServerLine.Ok,
    progress: (Float) -> Unit,
) {
    val total = files.sumOf { it.size }
    val received = files.zip(uploads) { file, upload ->
        if (!resumes) return@zip 0L
        val held = send(Call.ResumeFile(upload, file.name, file.size, file.sha256)).received ?: 0L
        held.coerceIn(0, file.size)
    }
    var gone = received.sum()
    var count = FIRST_PART_BYTES
    progress(gone.toFloat() / total)
    files.forEachIndexed { index, file ->
        val upload = uploads[index]
        var offset = received[index]
        while (offset < file.size) {
            val bytes = file.read(offset, minOf(count.toLong(), file.size - offset).toInt())
            check(bytes.isNotEmpty()) { "${file.name} couldn’t be read. Remove it and attach it again." }
            val started = clock.markNow()
            send(Call.StageFile(upload, file.name, file.size, file.sha256, offset, Base64.encode(bytes)))
            val took = started.elapsedNow()
            offset += bytes.size
            gone += bytes.size
            progress(gone.toFloat() / total)
            count = when {
                took < 1.seconds -> minOf(count * 2, MAX_FILE_PART_BYTES)
                took > 3.seconds -> maxOf(count / 2, FIRST_PART_BYTES / 2)
                else -> count
            }
        }
    }
}

/** [raw], what an app calls a file, as a name the computer takes: short enough, on one line, and never a path. */
fun fileName(raw: String?): String {
    val name = raw.orEmpty().substringAfterLast('/').filterNot(Char::isISOControl).trim().ifEmpty { "File" }
    if (name.encodeToByteArray().size <= MAX_FILE_NAME_BYTES) return name
    // What kind of file it is stays readable.
    val extension = name.substringAfterLast('.', "").takeIf { it.length in 1..10 }?.let { ".$it" }.orEmpty()
    var stem = name.removeSuffix(extension)
    while ((stem + extension).encodeToByteArray().size > MAX_FILE_NAME_BYTES) {
        stem = stem.dropLast(1).dropLastWhile(Char::isHighSurrogate)
    }
    return stem + extension
}

/** [bytes] as the desktop writes a file's size. */
fun fileSize(bytes: Long): String {
    val megabyte = 1024 * 1024L
    if (bytes < 1024) return "$bytes bytes"
    if (bytes < megabyte) return "${(bytes + 1023) / 1024} KB"
    val tenths = (bytes * 10 + megabyte - 1) / megabyte
    return if (tenths % 10 == 0L) "${tenths / 10} MB" else "${tenths / 10}.${tenths % 10} MB"
}
