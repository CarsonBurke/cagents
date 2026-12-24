package dev.cagents.mobile.android.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import dev.cagents.mobile.client.MergeQuestion
import dev.cagents.mobile.client.MergeQuestion.Doing
import dev.cagents.mobile.client.askAboutMerge
import dev.cagents.mobile.client.mergeConfirmed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.MergeOffer
import dev.cagents.mobile.protocol.WorkDone
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlin.time.Duration.Companion.seconds

/** How long after a lost answer the computer is known to be away or back. */
private val CONNECTION_SETTLES = 1.seconds

/**
 * Merging the pull request of [item]: what the person is asked, and the merge
 * they confirmed. It belongs to the computer rather than to a page, so a merge
 * goes on without its sheet or its page, is found again from there, and ends
 * in a message when no sheet shows how it went.
 */
internal class PullRequestMerge(
    private val item: String,
    private val scope: CoroutineScope,
    /** Whether the computer can be asked now. */
    private val live: Flow<Boolean>,
    private val take: suspend (Call) -> WorkDone,
    private val ask: suspend (shown: String?) -> MergeOffer,
    private val explain: (Exception) -> String,
    private val tell: (String) -> Unit,
) {
    private val _question = MutableStateFlow<MergeQuestion?>(null)

    /** What the person was last asked, kept with what they typed while the sheet is closed. */
    val question: StateFlow<MergeQuestion?> = _question.asStateFlow()

    /** Its sheet is open on the page. */
    var open by mutableStateOf(false)

    /** Its sheet is in front of the person, who needs no message besides. */
    var seen = false

    private val _merged = MutableStateFlow(0)

    /** Counts each time it was found to have merged, here or elsewhere. */
    val merged: StateFlow<Int> = _merged.asStateFlow()

    /** The one lookup or merge under way: a later lookup takes the place of an earlier one, whatever that was for. */
    private var asking: Job? = null

    /** The merge under way, until it is known or told how it went. */
    private var confirmed: Job? = null

    /** Why it wasn't merged was only said in a message. */
    private var unread = false

    /** Asks the person about merging it, at [commit] if the page shows one: the one press before the one that merges it. */
    fun open(commit: String?) {
        open = true
        if (confirmed?.isActive == true) return
        val held = _question.value ?: MergeQuestion()
        _question.value = held.reopened(commit).let { if (unread) it.copy(problem = held.problem) else it }
        unread = false
        askAgain()
    }

    /** Has the computer ask GitHub where it stands now; the last to ask is the one answered. */
    fun askAgain() {
        val held = _question.value?.takeIf { it.doing != Doing.Merging } ?: return
        asking?.cancel()
        asking = scope.launch { askAboutMerge(held, ask, explain, ::show) }
    }

    /** Changes what the person answers, except while the computer has it. */
    fun edit(change: MergeQuestion.() -> MergeQuestion) = _question.update { if (it?.editable == true) it.change() else it }

    fun confirm() {
        val held = _question.value ?: return
        val call = held.confirmed(item) ?: return
        _question.value = held.copy(doing = Doing.Merging)
        asking?.cancel()
        asking = scope.launch {
            val done = mergeConfirmed(call, held, take, ask, explain, ::show)
            if (done != null) {
                _question.value = null
                open = false
                tell(done.text)
                _merged.update { it + 1 }
                return@launch
            }
            // The sheet asks again by itself once the computer is back.
            _question.value?.takeIf { !seen && it.lost && it.doing == Doing.Unanswered }?.let { lost ->
                // A connection that just ended may still look live.
                delay(CONNECTION_SETTLES)
                live.first { it }
                askAboutMerge(lost, ask, explain, ::show)
            }
            if (!seen) {
                unread = true
                _question.value?.let { tell(mergeUnseen(it)) }
            }
        }
        confirmed = asking
    }

    private fun show(question: MergeQuestion) {
        _question.value = question
        if (question.offer?.merged == true) _merged.update { it + 1 }
    }
}
