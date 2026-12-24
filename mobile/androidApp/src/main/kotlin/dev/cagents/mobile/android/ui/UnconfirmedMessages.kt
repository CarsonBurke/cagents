package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.Handed
import dev.cagents.mobile.android.data.SendsUnderWay
import dev.cagents.mobile.android.data.SentMessage
import dev.cagents.mobile.android.data.photoDigest
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.mayHaveBeenDone
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.MessageOutcome
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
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

/** What an earlier try at a message about to be sent means for it; see [UnconfirmedMessages.before]. */
internal sealed interface Before {
    /** Nothing: it goes. */
    data object Clear : Before

    /** The computer has it from then. It is no longer in the draft, and mustn't go again. */
    data object Arrived : Before

    /** Nobody can say yet whether the one under [key] arrived: only the person can decide to send it again. */
    data class Doubt(val key: String) : Before
}

/**
 * Keeps each message the person sends until the computer has it or certainly
 * hasn't, across the app ending, and finds out about the rest by asking the
 * computer. It never sends one again: the person does, from the draft that is
 * still in the chat. Each belongs to the computer it was written to; [left]
 * holds those of the one that shows. Call it from the main thread. [say]
 * tells the person something wherever they are in the app, and [takenOff]
 * hears what went from the draft of which session.
 */
internal class UnconfirmedMessages(
    private val sends: SendsUnderWay,
    private val drafts: Drafts,
    private val newKey: () -> String = { UUID.randomUUID().toString() },
    private val now: () -> Long = System::currentTimeMillis,
    private val digesting: CoroutineDispatcher = Dispatchers.Default,
    private val say: (String) -> Unit,
    private val takenOff: (session: String, sent: Draft) -> Unit,
) {
    /** Those on their way now, by key. */
    private val going = mutableMapOf<String, SentMessage>()

    /** The others, of every computer that has shown, oldest first, at most one for each chat. */
    private var all = emptyList<Unconfirmed>()
        set(value) {
            field = value
            _left.value = value.filter { it.message.computer == computer }
        }

    /** The computer that shows. */
    private var computer: String? = null

    /** The computers whose messages from before the app last ended are in [all]. */
    private val loaded = mutableSetOf<String>()

    /** The keys of those the computer said it has. */
    private val arrived = mutableSetOf<String>()

    /** The keys of those only the note in their chat has told of, which may have said just that it was asking. */
    private val noted = mutableSetOf<String>()

    /** The chat whose screen shows now, with a note of what became of its draft. */
    var noteIn: String? = null

    private val _left = MutableStateFlow<List<Unconfirmed>>(emptyList())

    /** The others, of the computer that shows. */
    val left: StateFlow<List<Unconfirmed>> = _left.asStateFlow()

    /** [computer] is the one that shows from now on, with what was left for it. */
    fun load(computer: String) {
        this.computer = computer
        val before = if (loaded.add(computer)) sends.load(computer) else emptyList()
        val known = going.keys + all.map { it.message.key }
        all = before.filter { it.key !in known }.map { Unconfirmed(it, untold = !it.told) } + all
    }

    /**
     * What is known of [draft] having gone to [session] before, which decides
     * whether it may go now. Asks the computer, through [ask] as [resolve]
     * does, where it can say, for a while; the person who chose to send the
     * one under [again] a second time isn't held up. Throws [ConnectionLost]
     * when the connection ends first.
     */
    suspend fun before(
        computer: String,
        session: String,
        draft: Draft,
        again: String?,
        ask: suspend (String, String) -> MessageOutcome,
    ): Before {
        val earlier = all.firstOrNull { it.message.computer == computer && it.message.session == session } ?: return Before.Clear
        val key = earlier.message.key
        // Something else, or the same knowingly.
        if (!earlier.maybeSent || key == again || partOf(earlier.message, draft) == null) return Before.Clear
        withTimeoutOrNull(ANSWER_WAIT) {
            while (true) {
                val service = find(key)?.handed?.service ?: break
                val outcome = askOnce(key, service, ask)
                settle(key, outcome, sending = true)
                if (outcome != MessageOutcome.Pending) break
                delay(ASK_AGAIN)
            }
        }
        // Whoever heard the answer: [resolve] asks too.
        return when {
            key in arrived -> Before.Arrived
            find(key)?.handed != null -> Before.Doubt(key)
            else -> Before.Clear
        }
    }

    /**
     * [draft] is about to go to [session], called [chat], once [before] let
     * it. Returns its key, once it is kept: whatever was left for the chat
     * gives way to it.
     */
    suspend fun begin(computer: String, session: String, chat: String, draft: Draft): String {
        // At once, so an answer about the last one that is still to come can't take this one's draft.
        val last = all.filter { it.message.computer == computer && it.message.session == session }
        all = all - last.toSet()
        val key = newKey()
        going[key] = SentMessage(key, computer, session, chat, draft.text, files = draft.files, at = now())
        val photos = withContext(digesting) { draft.images.map(::photoDigest) }
        // Its chat may have moved meanwhile.
        val message = going.getValue(key).copy(photos = photos)
        going[key] = message
        // The draft it would be sent again from.
        drafts.written()
        sends.keep(message)
        sends.forget(last.map { it.message.key })
        return key
    }

    /** The message under [key] itself goes next, to [service], and from then on may have been sent. */
    suspend fun goes(key: String, service: String?) {
        val message = (going[key] ?: return).copy(handed = Handed(service))
        going[key] = message
        sends.keep(message)
    }

    /**
     * Whether the message under [key] may have arrived although sending it
     * failed with [e]. A computer from before messages had keys also answers
     * [ErrorCode.Unavailable] for one it had passed on already.
     */
    fun mayHaveArrived(key: String, e: Exception): Boolean = mayHaveBeenDone(e) ||
        (e is RequestFailed && e.code == ErrorCode.Unavailable && going[key]?.handed?.let { it.service == null } == true)

    /** The computer has the message under [key], or certainly hasn't. */
    fun ended(key: String) {
        if (going.remove(key) != null) sends.forget(listOf(key))
    }

    /** Nobody said whether the message under [key] arrived, which the person was [told] just now, by no more than the note in its chat when [noted]. */
    fun lost(key: String, told: Boolean, noted: Boolean = false) {
        val message = going.remove(key)?.copy(told = told) ?: return
        sends.update(message)
        if (noted) this.noted += key
        all = all + Unconfirmed(message, untold = !told)
    }

    /** The person stopped the message to [session] before it went. */
    fun stopped(session: String) =
        going.values.filter { it.session == session && it.handed == null }.forEach { ended(it.key) }

    /** The chat of [from], on the computer that shows, goes on as [to]. */
    fun moved(from: String, to: String) {
        fun SentMessage.moves() = session == from && computer == this@UnconfirmedMessages.computer
        going.values.filter { it.moves() }.forEach { message ->
            going[message.key] = message.copy(session = to).also(sends::update)
        }
        all.filter { it.message.moves() }.forEach { change(it.message.key) { copy(session = to) } }
    }

    /** The person knows, and keeps the draft. */
    fun told(key: String) {
        change(key) { copy(told = true) }
        all = all.map { if (it.message.key == key) it.copy(untold = false) else it }
    }

    /** The person needs no more reminding of it; the draft stays. */
    fun dismiss(key: String) {
        all = all.filterNot { it.message.key == key }
        sends.forget(listOf(key))
    }

    /** Forgets it and takes it off its draft, unless that has changed since. */
    suspend fun discard(key: String) {
        takeOff(find(key) ?: return)
        dismiss(key)
    }

    /** Whether [message] is still in its chat's draft. */
    suspend fun inChat(message: SentMessage): Boolean =
        drafts.load(message.computer, message.session)?.let { partOf(message, it) } != null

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
                    askOnce(asked.key, asked.handed?.service ?: continue, ask)
                } catch (_: ConnectionLost) {
                    return
                }
                settle(asked.key, outcome)
                if (outcome == MessageOutcome.Pending) again = true
            }
            if (again) delay(ASK_AGAIN)
        }
    }

    private suspend fun askOnce(key: String, service: String, ask: suspend (String, String) -> MessageOutcome): MessageOutcome = try {
        ask(key, service)
    } catch (e: RequestFailed) {
        // Busy or restarting; anything else won't get better.
        if (e.code == ErrorCode.Unavailable) MessageOutcome.Pending else MessageOutcome.Unknown
    }

    /** The computer said what became of the message under [key], which is about to go again when [sending]. */
    private suspend fun settle(key: String, outcome: MessageOutcome, sending: Boolean = false) {
        // Sent again, dismissed or settled meanwhile; its chat may have moved too.
        val left = all.firstOrNull { it.message.key == key && it.askable } ?: return
        val chat = left.message.chat
        when (outcome) {
            // Whole, even as the person stops the message that asked: half done, nobody would finish it.
            MessageOutcome.Sent -> withContext(NonCancellable) {
                if (!arrived.add(key)) return@withContext
                takeOff(left.message)
                dismiss(key)
                say("Your message to “$chat” was sent.")
            }
            MessageOutcome.NotSent -> {
                change(key) { copy(handed = null) }
                // One the person hasn't been told of yet says so itself.
                if (!sending && !left.untold) say("Your message to “$chat” wasn’t sent. It is still in the chat.")
            }
            MessageOutcome.Pending -> {}
            MessageOutcome.Unknown -> {
                change(key) { copy(handed = Handed()) }
                // The person left its chat while the note there still said it was asking.
                if (noted.remove(key) && !sending && left.message.session != noteIn) {
                    say("Your message to “$chat” may have been sent. Check the chat before sending it again.")
                }
            }
        }
    }

    /**
     * Takes [message] off the chat's draft, here and on any screen of it, if
     * the draft still begins with it. It is gone from the phone when this
     * returns, so whatever says it was sent can go after it.
     */
    private suspend fun takeOff(message: SentMessage) {
        val draft = drafts.load(message.computer, message.session) ?: return
        val sent = partOf(message, draft) ?: return
        drafts.delivered(message.computer, message.session, sent)
        takenOff(message.session, sent)
        drafts.written()
    }

    private suspend fun partOf(message: SentMessage, draft: Draft) = withContext(digesting) { message.partOf(draft) }

    private fun find(key: String): SentMessage? = all.firstOrNull { it.message.key == key }?.message

    private fun change(key: String, to: SentMessage.() -> SentMessage) {
        all = all.map { left ->
            if (left.message.key == key) left.copy(message = left.message.to().also(sends::update)) else left
        }
    }

    companion object {
        private val ASK_AGAIN = 3.seconds

        /** How long the person waits for the computer to say whether a message arrived. */
        val ANSWER_WAIT = 8.seconds
    }
}

/** What went with [message] beside its words, such as "build.log and 2 photos"; null when nothing did. */
internal fun attachmentsOf(message: SentMessage): String? = attachments(message.photos.size, message.files)

/** [files] and so many [photos], as [attachmentsOf] says them. */
internal fun attachments(photos: Int, files: List<DraftFile>): String? {
    val counted = when (photos) {
        0 -> null
        1 -> "1 photo"
        else -> "$photos photos"
    }
    val all = files.map { it.name } + listOfNotNull(counted)
    return when (all.size) {
        0 -> null
        1 -> all.single()
        else -> all.dropLast(1).joinToString(", ") + " and " + all.last()
    }
}
