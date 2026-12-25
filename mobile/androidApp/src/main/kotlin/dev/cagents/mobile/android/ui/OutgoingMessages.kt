package dev.cagents.mobile.android.ui

import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.transformLatest
import kotlin.time.Duration.Companion.seconds

/** How long a chat that is up to date may take to show a message the computer has; a command never shows. */
private val SENT_SHOWS = 5.seconds

/** The computer's copy of a message, in a transcript or [queued]; [text] is empty for a picture. */
private data class Copy(val id: String, val text: String, val queued: Boolean)

private fun Conversation.waiting(): List<Copy> = state.queued.map { Copy(it.id, it.text.trim(), queued = true) }

/** A message the person sent, which its chat shows until it has the computer's own copy. */
@Stable
internal class OutgoingMessage(
    /** Tells it from the others in a list. */
    val key: String,
    draft: Draft,
    before: Conversation?,
) {
    /** What is on its way; not what turns out to have arrived from an earlier try. */
    var draft by mutableStateOf(draft)

    /** How much of its files the computer has, from 0 to 1, while they go ahead of the message. */
    var filesSent by mutableStateOf(if (draft.files.isEmpty()) null else 0f)

    /** Whether the computer has it. */
    var delivered by mutableStateOf(false)
    var job: Job? = null

    /** What was queued before it, which shows in the transcript once its turn comes. */
    private var queued = before?.waiting().orEmpty()

    /** The items and queued messages that aren't it. */
    private var known = before?.items.orEmpty().map { it.id }.toSet() + queued.map { it.id }

    /** [copy] is an earlier message's. */
    private fun follows(copy: Copy) {
        known = known + copy.id
        // One whose turn has come accounts for the queued message it was.
        queued = if (copy.queued) queued + copy else queued - listOfNotNull(queued.firstOrNull { it.text == copy.text })
    }

    /** What is new in [conversation] since this went, oldest first. */
    private fun new(conversation: Conversation): List<Copy> {
        val waiting = conversation.waiting()
        val there = conversation.items.map { it.id }.toSet() + waiting.map { it.id }
        val left = queued.filter { it.id !in there }.mapTo(mutableListOf()) { it.text }
        // Earlier items may have been loaded meanwhile.
        val since = conversation.items.run { drop(indexOfFirst { it.id in known }.coerceAtLeast(0)) }
        val said = since.filter { it.role == Role.User && it.id !in known }.mapNotNull { item ->
            when (val body = item.body) {
                is ItemBody.Text -> Copy(item.id, body.text.trim(), queued = false)
                is ItemBody.Image -> Copy(item.id, "", queued = false)
                else -> null
            }
        }
        return said.filterNot { left.remove(it.text) } + waiting.filter { it.id !in known }
    }

    companion object {
        /**
         * Which of [messages], in the order they went, [conversation] shows,
         * each by a copy of its own: one with its words, or once it is
         * delivered any new one left, as the computer spells a skill its
         * provider's way. Until then another may be from the computer.
         */
        private fun copies(messages: List<OutgoingMessage>, conversation: Conversation): Map<OutgoingMessage, Copy> {
            val new = messages.associateWith { it.new(conversation) }
            val copies = LinkedHashMap<OutgoingMessage, Copy>()
            fun match(message: OutgoingMessage, fits: (Copy) -> Boolean) {
                val taken = copies.values.map { it.id }
                new.getValue(message).firstOrNull { it.id !in taken && fits(it) }?.let { copies[message] = it }
            }
            messages.forEach { message -> match(message) { it.text == message.draft.text.trim() } }
            messages.filter { it.delivered && it !in copies }.forEach { message ->
                // The pictures of another message aren't this one.
                match(message) { it.text.isNotEmpty() || message.draft.text.isBlank() }
            }
            return copies
        }

        /** Those of [messages] that [conversation] doesn't show yet. */
        fun unshown(messages: List<OutgoingMessage>, conversation: Conversation): List<OutgoingMessage> =
            messages - copies(messages, conversation).keys

        /** [messages] without [message], whose copy in [conversation], if any, is none of theirs. */
        fun without(message: OutgoingMessage, messages: List<OutgoingMessage>, conversation: Conversation?): List<OutgoingMessage> {
            val copy = conversation?.let { copies(messages, it)[message] }
            val others = messages - message
            if (copy != null) others.forEach { it.follows(copy) }
            return others
        }
    }
}

/**
 * Waits until a delivered message is [shown] in its chat, or isn't although
 * the chat has been up to date for a while; null says that it isn't now.
 */
@OptIn(ExperimentalCoroutinesApi::class)
internal suspend fun untilShown(shown: Flow<Boolean?>) {
    shown.distinctUntilChanged().transformLatest {
        if (it == false) delay(SENT_SHOWS)
        if (it != null) emit(Unit)
    }.first()
}

/** A screen of a conversation, whose message box holds what isn't on its way. */
internal interface WritingScreen {
    /** [sent] is on its way, or arrived after all: it leaves the box, if that begins with it. */
    fun takeOff(sent: Draft)

    /** Sending is over: [unsent], empty once delivered, is back in the box, ahead of what was written since. */
    fun putBack(unsent: Draft)
}

/**
 * The message on its way to each conversation, for as long as sending it
 * takes, which can be longer than the screen it was sent from lasts: a
 * screen opened meanwhile shows it, can stop it, and can't send another.
 * A conversation that goes on as another session meanwhile, as when it moves
 * to another account, takes its message along: either session's screens show
 * it. Call it from the main thread.
 */
internal class OutgoingMessages {
    /** The message on its way to each, last, after those delivered that the chat may not show yet. */
    private val messages = mutableStateMapOf<String, List<OutgoingMessage>>()
    private var begun = 0

    private val screens = mutableMapOf<String, List<WritingScreen>>()

    /** Sessions that went on as another: from the old one to the new. */
    private val went = mutableStateMapOf<String, String>()

    /** The session [session]'s conversation goes by now. */
    private fun now(session: String): String = generateSequence(session) { went[it] }.last()

    /** The conversation of [from] goes on as [to], with the message on its way to it and the screens that show it. */
    fun moved(from: String, to: String) {
        if (from == to || listOf(from, to).all { messages[it]?.last()?.delivered == false }) return
        // One that is back under an earlier id is there, so following never leads round in a circle.
        went -= to
        went[from] = to
        messages.remove(from)?.let { along -> messages[to] = (messages[to].orEmpty() + along).sortedBy { !it.delivered } }
        screens.remove(from)?.let { screens[to] = screens[to].orEmpty() + it }
    }

    fun opened(session: String, screen: WritingScreen) {
        val now = now(session)
        screens[now] = screens[now].orEmpty() + screen
    }

    fun closed(session: String, screen: WritingScreen) {
        val now = now(session)
        val left = screens[now].orEmpty() - screen
        if (left.isEmpty()) screens -= now else screens[now] = left
    }

    /** The messages to [session] that [conversation] doesn't show yet, oldest first. */
    fun unshown(session: String, conversation: Conversation): List<OutgoingMessage> =
        messages[now(session)]?.let { OutgoingMessage.unshown(it, conversation) }.orEmpty()

    /** The message on its way to [session], which the computer may not have yet. */
    fun going(session: String): OutgoingMessage? = messages[now(session)]?.last()?.takeUnless { it.delivered }

    /**
     * [draft] is on its way to [session], which stood as [conversation], and
     * leaves the message box, unless another message is on its way: one goes
     * at a time.
     */
    fun begin(session: String, draft: Draft, conversation: Conversation? = null): Boolean {
        if (going(session) != null) return false
        val now = now(session)
        messages[now] = messages[now].orEmpty() + OutgoingMessage("sending/${++begun}", draft, conversation)
        screens[now].orEmpty().forEach { it.takeOff(draft) }
        return true
    }

    fun progress(session: String, filesSent: Float?) {
        going(session)?.filesSent = filesSent
    }

    /** What [cancel] stops, unless sending has ended already. */
    fun stoppedBy(session: String, job: Job) {
        going(session)?.job = job
    }

    /** Stops sending while the files are still on their way, before the message goes; whether it did. */
    fun cancel(session: String): Boolean {
        val job = going(session)?.takeIf { it.filesSent != null }?.job ?: return false
        job.cancel()
        return true
    }

    /** The computer has [sent] from an earlier try: it doesn't go again, nor stay in the message box. */
    fun arrived(session: String, sent: Draft) {
        val going = going(session)
        if (going == null) {
            screens[now(session)].orEmpty().forEach { it.takeOff(sent) }
        } else {
            going.draft.after(sent)?.let { going.draft = it }
        }
    }

    /** The message to [session] was [delivered], or goes back to the message box. */
    fun ended(session: String, delivered: Boolean) {
        val message = going(session) ?: return
        val now = now(session)
        if (delivered) message.delivered = true else keep(now, messages[now].orEmpty() - message)
        screens[now].orEmpty().forEach { it.putBack(if (delivered) Draft() else message.draft) }
    }

    /** The chat of [session], as [conversation] has it, shows [message], which was delivered, or never will. */
    fun shown(session: String, message: OutgoingMessage, conversation: Conversation?) {
        val now = now(session)
        keep(now, OutgoingMessage.without(message, messages[now].orEmpty(), conversation))
    }

    private fun keep(now: String, left: List<OutgoingMessage>) {
        if (left.isEmpty()) messages -= now else messages[now] = left
    }
}
