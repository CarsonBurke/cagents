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
import kotlinx.coroutines.Job

/** A message the person sent, which its chat shows until it has the computer's own copy. */
@Stable
internal class OutgoingMessage(
    /** Tells it from the others in a list. */
    val key: String,
    draft: Draft,
    /** The messages and items its chat had before it. */
    private val known: Set<String>,
) {
    /** What is on its way; not what turns out to have arrived from an earlier try. */
    var draft by mutableStateOf(draft)

    /** How much of its files the computer has, from 0 to 1, while they go ahead of the message. */
    var filesSent by mutableStateOf(if (draft.files.isEmpty()) null else 0f)

    /** Whether the computer has it. */
    var delivered by mutableStateOf(false)
    var job: Job? = null

    /**
     * Whether [conversation] shows it, in its transcript or among what is
     * queued. Until it is [delivered], only by its words: what else is new
     * there may have come from the computer or the queue. After that by any
     * new message, as the computer spells a skill its provider's way.
     */
    fun shownIn(conversation: Conversation): Boolean {
        val text = draft.text.trim()
        fun same(other: String) = delivered || other.trim() == text
        // Earlier items may have been loaded meanwhile.
        val since = conversation.items.run { drop(indexOfFirst { it.id in known }.coerceAtLeast(0)) }
        return conversation.state.queued.any { it.id !in known && same(it.text) } || since.any { item ->
            item.id !in known && item.role == Role.User && when (val body = item.body) {
                is ItemBody.Text -> same(body.text)
                is ItemBody.Image -> same("")
                else -> false
            }
        }
    }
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
    /** Those on their way, and those delivered that their chat may not show yet. */
    private val messages = mutableStateMapOf<String, OutgoingMessage>()
    private var begun = 0

    private val screens = mutableMapOf<String, List<WritingScreen>>()

    /** Sessions that went on as another: from the old one to the new. */
    private val went = mutableStateMapOf<String, String>()

    /** The session [session]'s conversation goes by now. */
    private fun now(session: String): String = generateSequence(session) { went[it] }.last()

    /** The conversation of [from] goes on as [to], with the message on its way to it and the screens that show it. */
    fun moved(from: String, to: String) {
        if (from == to || (from in messages && to in messages)) return
        // One that is back under an earlier id is there, so following never leads round in a circle.
        went -= to
        went[from] = to
        messages.remove(from)?.let { messages[to] = it }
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

    /** The last message to [session], until [shown]. */
    fun message(session: String): OutgoingMessage? = messages[now(session)]

    /** The message on its way to [session], which the computer may not have yet. */
    fun going(session: String): OutgoingMessage? = message(session)?.takeUnless { it.delivered }

    /**
     * [draft] is on its way to [session], which stood as [conversation], and
     * leaves the message box, unless another message is on its way: one goes
     * at a time.
     */
    fun begin(session: String, draft: Draft, conversation: Conversation? = null): Boolean {
        if (going(session) != null) return false
        val now = now(session)
        val known = conversation?.run { items.map { it.id } + state.queued.map { it.id } }.orEmpty().toSet()
        messages[now] = OutgoingMessage("sending/${++begun}", draft, known)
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
        if (delivered) message.delivered = true else messages -= now
        screens[now].orEmpty().forEach { it.putBack(if (delivered) Draft() else message.draft) }
    }

    /** The chat of [session] shows [message], which was delivered, by itself. */
    fun shown(session: String, message: OutgoingMessage) {
        val now = now(session)
        if (messages[now] === message) messages -= now
    }
}
