package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshotFlow
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.plus

/**
 * What is being written in each chat: one [ChatDraft] for all the screens
 * that show the chat, so what one has in its box the others have too, and
 * none writes over it. It goes with the last of them, once the photos and
 * files chosen there have been read. [scope] outlasts the screens.
 */
internal class OpenChatDrafts(
    private val scope: CoroutineScope,
    private val make: (computer: String, session: String, scope: CoroutineScope) -> ChatDraft,
) {
    private class Open(val draft: ChatDraft, val scope: CoroutineScope) {
        var screens = 0
    }

    private val open = mutableMapOf<Pair<String, String>, Open>()

    /** The draft of [session] on [computer] for one more screen, which gives it back with [close]. */
    fun open(computer: String, session: String): ChatDraft {
        val open = open.getOrPut(computer to session) {
            val own = scope + SupervisorJob(scope.coroutineContext.job)
            Open(make(computer, session, own), own)
        }
        open.screens++
        return open.draft
    }

    /** One of the screens that [open]ed it goes. */
    fun close(computer: String, session: String) {
        val key = computer to session
        val open = open[key] ?: return
        if (--open.screens > 0) return
        open.draft.keep()
        if (!open.draft.attached.reading) return end(key, open)
        open.scope.launch {
            snapshotFlow { open.draft.attached.reading }.first { !it }
            // Shown again meanwhile, it stays.
            if (open.screens == 0) end(key, open)
        }
    }

    private fun end(key: Pair<String, String>, ended: Open) {
        if (open[key] !== ended) return
        open -= key
        ended.draft.close()
        ended.scope.cancel()
    }
}
