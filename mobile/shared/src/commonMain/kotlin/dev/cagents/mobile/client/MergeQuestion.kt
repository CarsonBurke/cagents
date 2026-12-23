package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.MergeOffer
import dev.cagents.mobile.protocol.MergeWords
import dev.cagents.mobile.protocol.WorkDone
import kotlinx.coroutines.CancellationException

/**
 * What the person is asked before a pull request is merged, as the desktop
 * asks it: which commit goes where, what stands against that, and what the
 * commit will say.
 */
data class MergeQuestion(
    /**
     * The commit the person was looking at when they pressed Merge, or else
     * the first one [offer] named. Any later one is new to them.
     */
    val shown: String? = null,
    val doing: Doing = Doing.Asking,
    /** What the computer last said of it. The confirmation is of exactly this. */
    val offer: MergeOffer? = null,
    /** The commit's message, which the person may edit. */
    val title: String = "",
    val body: String = "",
    val edited: Boolean = false,
    /** The lines crediting an AI that [body] goes without. */
    val leftOut: List<String> = emptyList(),
    /** Merge despite what stands against it. */
    val anyway: Boolean = false,
    /** Why the last attempt to merge came to nothing. */
    val problem: String? = null,
    /** Why the computer couldn't be asked, until it answers. */
    val unasked: String? = null,
    /** The answer to a merge was lost, and nothing since has said that it merged. */
    val lost: Boolean = false,
) {
    enum class Doing {
        /** The computer is asking GitHub. */
        Asking,
        Waiting,

        /** It couldn't be asked, so what [offer] says is no longer known to hold. */
        Unanswered,
        Merging,
    }

    /** Whether it is the person's turn to confirm, with nothing holding the merge back. */
    val mergeable: Boolean get() = offer?.seen != null && doing != Doing.Unanswered

    /** Whether the message can be changed: not while the computer has it. */
    val editable: Boolean get() = doing == Doing.Waiting || doing == Doing.Unanswered

    /** Whether asking again may bring another answer. */
    val mayAskAgain: Boolean get() = doing == Doing.Unanswered || doing == Doing.Waiting && offer?.again == true

    /** Asked anew, as on opening it again from a page at [commit]: an edited message stays. */
    fun reopened(commit: String?) = copy(shown = commit, doing = Doing.Asking, anyway = false, problem = problem.takeIf { lost })

    /**
     * Takes what the computer says now. An edited message stays while it is
     * the same pull request, merged into a commit of the same kind. The choice
     * to merge anyway doesn't: what reads the same may be of a later commit,
     * or of other checks.
     */
    fun taking(offer: MergeOffer): MergeQuestion {
        val earlier = this.offer
        val message = offer.message?.takeUnless { edited && (earlier == null || earlier.verb == offer.verb && earlier.number == offer.number) }
        return copy(
            shown = shown ?: offer.commit,
            doing = Doing.Waiting,
            unasked = null,
            offer = offer,
            title = message?.title ?: title,
            body = message?.body ?: body,
            edited = edited && message == null,
            leftOut = if (message != null) offer.leftOut else leftOut,
            anyway = false,
            // However an attempt seemed to end.
            problem = problem.takeUnless { offer.merged },
            lost = lost && !offer.merged,
        )
    }

    /** With the lines that were left out at the end of the message, among its trailers if it ends in some. */
    fun withPutBack(): MergeQuestion {
        val message = body.trimEnd()
        val last = message.lineSequence().last()
        val name = last.substringBefore(": ", "")
        val gap = when {
            message.isEmpty() -> ""
            '-' in name && name.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '-' } -> "\n"
            else -> "\n\n"
        }
        return copy(body = message + gap + leftOut.joinToString("\n"), leftOut = emptyList(), edited = true)
    }

    /** The merge of [item] that pressing the button confirms, once there is nothing left to answer. */
    fun confirmed(item: String): Call.MergePullRequest? {
        val offer = offer?.takeIf { doing == Doing.Waiting } ?: return null
        val seen = offer.seen ?: return null
        if (offer.against.isNotEmpty() && !anyway) return null
        if (offer.message != null && title.isBlank()) return null
        return Call.MergePullRequest(item, seen, offer.message?.let { MergeWords(title.trim(), body.trimEnd()) }, anyway)
    }
}

/** Has the computer ask GitHub where the pull request stands. */
suspend fun askAboutMerge(
    held: MergeQuestion,
    ask: suspend (shown: String?) -> MergeOffer,
    explain: (Exception) -> String,
    show: (MergeQuestion) -> Unit,
) {
    val asking = held.copy(doing = MergeQuestion.Doing.Asking)
    show(asking)
    val answered = try {
        asking.taking(ask(asking.shown))
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        asking.copy(doing = MergeQuestion.Doing.Unanswered, anyway = false, unasked = explain(e))
    }
    show(answered)
}

/**
 * Merges what [call] confirms of [held]. Unless it did, the question is asked
 * again before another merge can be sent: refused because something changed,
 * the person is shown what, and after a lost answer whether it merged.
 * Returns what was done, null when nothing was or it isn't known.
 */
suspend fun mergeConfirmed(
    call: Call.MergePullRequest,
    held: MergeQuestion,
    take: suspend (Call) -> WorkDone,
    ask: suspend (shown: String?) -> MergeOffer,
    explain: (Exception) -> String,
    show: (MergeQuestion) -> Unit,
): WorkDone? {
    val merging = held.copy(doing = MergeQuestion.Doing.Merging, problem = null, lost = false)
    show(merging)
    val refused = try {
        return take(call)
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        val lost = mayHaveBeenDone(e)
        merging.copy(
            problem = if (lost && e is ConnectionLost) "The answer was lost, so it may have merged all the same." else explain(e),
            lost = lost,
        )
    }
    askAboutMerge(refused, ask, explain, show)
    return null
}
