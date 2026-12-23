package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.Handed
import dev.cagents.mobile.android.data.SendsUnderWay
import dev.cagents.mobile.android.data.SentMessage
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.MessageOutcome
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.UUID
import kotlin.time.Duration.Companion.seconds

/** A message that wasn't sent, or may not have been. */
internal data class Unconfirmed(
    val message: SentMessage,
    /** It was on its way when the app last ended, and the person hasn't been told since. */
    val untold: Boolean,
) {
    /** Whether it may have been sent; otherwise it certainly wasn't. */
    val maybeSent: Boolean get() = message.handed != null

    /** Whether the computer it went to can still say. */
    val askable: Boolean get() = message.handed?.service != null
}

/**
 * Keeps each message the person sends until the computer has it or certainly
 * hasn't, across the app ending, and finds out about the rest by asking the
 * computer. It never sends one again: the person does, from the draft that is
 * still in the chat. Call it from the main thread. [say] tells the person
 * something wherever they are in the app.
 */
internal class UnconfirmedMessages(
    private val sends: SendsUnderWay,
    private val drafts: Drafts,
    private val newKey: () -> String = { UUID.randomUUID().toString() },
    private val now: () -> Long = System::currentTimeMillis,
    private val say: (String) -> Unit,
) {
    /** Those on their way now, by key. */
    private val going = mutableMapOf<String, SentMessage>()

    private val _left = MutableStateFlow<List<Unconfirmed>>(emptyList())

    /** The others, oldest first, at most one for each chat. */
    val left: StateFlow<List<Unconfirmed>> = _left.asStateFlow()

    /** Takes up what was left for [computer], the one the app is set up for now. */
    fun load(computer: String) {
        _left.value = sends.load(computer).filter { it.key !in going }.map { Unconfirmed(it, untold = !it.told) }
    }

    /**
     * [draft] is about to go to [session], called [chat]. Returns its key,
     * once it is kept: whatever was left for the chat gives way to it.
     */
    suspend fun begin(computer: String, session: String, chat: String, draft: Draft): String {
        drop { it.message.session == session }
        val message = SentMessage(newKey(), computer, session, chat, draft.text, draft.images.size, draft.files, now())
        going[message.key] = message
        // The draft it would be sent again from.
        drafts.written()
        sends.keep(message)
        return message.key
    }

    /** The message under [key] itself goes next, to [service], and from then on may have been sent. */
    suspend fun goes(key: String, service: String?) {
        val message = (going[key] ?: return).copy(handed = Handed(service))
        going[key] = message
        sends.keep(message)
    }

    /** Sending ended: [unknown] when nobody said whether the message arrived. */
    fun ended(key: String, unknown: Boolean) {
        val message = going.remove(key) ?: return
        if (unknown) _left.value += Unconfirmed(message, untold = false) else sends.forget(listOf(key))
    }

    /** The person stopped the message to [session] before it went. */
    fun stopped(session: String) =
        going.values.filter { it.session == session && it.handed == null }.forEach { ended(it.key, unknown = false) }

    /** The chat of [from] goes on as [to]. */
    fun moved(from: String, to: String) {
        going.values.filter { it.session == from }.forEach { message ->
            going[message.key] = message.copy(session = to).also(sends::update)
        }
        _left.value.filter { it.message.session == from }.forEach { change(it.message.key) { copy(session = to) } }
    }

    /** The person knows, and keeps the draft. */
    fun told(key: String) {
        change(key) { copy(told = true) }
        _left.value = _left.value.map { if (it.message.key == key) it.copy(untold = false) else it }
    }

    /** The person needs no more reminding of it; the draft stays. */
    fun dismiss(key: String) = drop { it.message.key == key }

    /** Forgets it with its draft, unless that has changed since. */
    suspend fun discard(key: String) {
        val message = find(key) ?: return
        dismiss(key)
        takeOff(message)
    }

    /**
     * Finds out what became of those the computer can say of, through [ask],
     * a key and what it was sent to. Returns once nothing is left to ask, or
     * the connection is gone.
     */
    suspend fun resolve(ask: suspend (String, String) -> MessageOutcome) {
        while (true) {
            val asking = _left.value.filter { it.askable }
            if (asking.isEmpty()) return
            var again = false
            for ((asked) in asking) {
                val outcome = try {
                    ask(asked.key, asked.handed?.service ?: continue)
                } catch (_: ConnectionLost) {
                    return
                } catch (e: RequestFailed) {
                    // Busy or restarting; anything else won't get better.
                    if (e.code == ErrorCode.Unavailable) MessageOutcome.Pending else MessageOutcome.Unknown
                }
                // Sent again or dismissed meanwhile; its chat may have moved too.
                val message = find(asked.key) ?: continue
                when (outcome) {
                    MessageOutcome.Sent -> {
                        takeOff(message)
                        say("Your message to “${message.chat}” was sent.")
                        dismiss(message.key)
                    }
                    MessageOutcome.NotSent -> {
                        say("Your message to “${message.chat}” wasn’t sent. It is still in the chat.")
                        change(message.key) { copy(handed = null) }
                    }
                    MessageOutcome.Pending -> again = true
                    MessageOutcome.Unknown -> change(message.key) { copy(handed = Handed()) }
                }
            }
            if (again) delay(ASK_AGAIN)
        }
    }

    /** Takes [message] off the chat's draft, here and on any screen of it, if it is still what the draft holds. */
    private suspend fun takeOff(message: SentMessage) {
        val draft = drafts.load(message.computer, message.session) ?: return
        if (message.isOf(draft)) drafts.delivered(message.computer, message.session, draft)
    }

    private fun find(key: String): SentMessage? = _left.value.firstOrNull { it.message.key == key }?.message

    private fun change(key: String, to: SentMessage.() -> SentMessage) {
        _left.value = _left.value.map { left ->
            if (left.message.key == key) left.copy(message = left.message.to().also(sends::update)) else left
        }
    }

    private fun drop(which: (Unconfirmed) -> Boolean) {
        val (gone, kept) = _left.value.partition(which)
        _left.value = kept
        sends.forget(gone.map { it.message.key })
    }

    private companion object {
        val ASK_AGAIN = 3.seconds
    }
}

/** What went with [message] beside its words, such as "build.log and 2 photos"; null when nothing did. */
internal fun attachmentsOf(message: SentMessage): String? {
    val photos = when (message.photos) {
        0 -> null
        1 -> "1 photo"
        else -> "${message.photos} photos"
    }
    val all = message.files.map { it.name } + listOfNotNull(photos)
    return when (all.size) {
        0 -> null
        1 -> all.single()
        else -> all.dropLast(1).joinToString(", ") + " and " + all.last()
    }
}
