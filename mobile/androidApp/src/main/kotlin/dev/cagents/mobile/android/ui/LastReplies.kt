package dev.cagents.mobile.android.ui

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.protocol.SavedConversation
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay

/** What an agent said last and when, in Unix milliseconds on its computer's clock. */
internal data class Said(val reply: String, val at: Long)

/**
 * What the [finished] agents of [on] said last, by the notices of each card.
 * A notice brings an agent's words only where its computer sends them along,
 * and what it found is what the person skims the list for; the others' are
 * read from the computer's saved chats.
 */
@Composable
internal fun lastReplies(on: OnComputer, finished: List<AttentionEntry>): Map<List<String>, Said> {
    // By its notices, as an agent that finishes again has said something since.
    val silent = remember(finished) {
        finished.filter { it.detail == null && it.notices.isNotEmpty() }
            .mapNotNull { entry -> entry.session?.let { entry.notices to it.id } }.toMap()
    }
    var said by remember { mutableStateOf(emptyMap<List<String>, Said>()) }
    val ahead by rememberUpdatedState(on.link.clockAhead)
    val asks = on.link.live && on.link.history && silent.isNotEmpty()
    LaunchedEffect(on.vm, asks, silent) {
        if (!asks) return@LaunchedEffect
        val began = System.currentTimeMillis() + ahead
        on.vm.newestChats()?.let { said = said.filterKeys(silent::containsKey) + repliesIn(it, silent, began) }
        delay(HISTORY_KEPT)
        on.vm.newestChats()?.let { said = repliesIn(it, silent, began = null) }
    }
    return said
}

/**
 * The last replies in [chats], the newest first, of the sessions in [silent].
 *
 * The computer may answer with what it read of its chats a moment ago, before
 * the turn that just ended did. So an answer to a question that [began] only
 * then counts for a chat last written as its card came, or long before; one in
 * between may be of a turn that was still going, and waits for the next
 * answer, null [began], which can't be that old.
 */
internal fun repliesIn(chats: List<SavedConversation>, silent: Map<List<String>, String>, began: Long?): Map<List<String>, Said> {
    // Of two chats one session has had, the newest is what it is on now.
    val bySession = chats.filter { it.session != null }.distinctBy { it.session }.associateBy { it.session }
    return silent.mapNotNull { (card, session) ->
        val chat = bySession[session] ?: return@mapNotNull null
        val reply = chat.lastReply?.let(::runningWords)?.takeIf { it.isNotEmpty() } ?: return@mapNotNull null
        val ofThisTurn = began == null || chat.updatedAt >= began - AS_IT_CAME || chat.updatedAt <= began - LONG_BEFORE
        if (ofThisTurn) card to Said(reply, chat.updatedAt) else null
    }.toMap()
}

/** How long the computer may answer from what it last read of its chats, and a little more. */
private val HISTORY_KEPT = 22.seconds

/** How long before its notice reached the phone a turn's last words may have been saved, in milliseconds. */
private val AS_IT_CAME = 3.seconds.inWholeMilliseconds

/** Longer than an agent at work goes without anything of its turn being saved, as a rule, in milliseconds. */
private val LONG_BEFORE = 5.minutes.inWholeMilliseconds
