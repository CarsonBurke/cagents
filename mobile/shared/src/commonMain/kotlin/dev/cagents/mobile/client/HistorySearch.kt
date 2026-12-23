package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SavedConversations
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlin.time.Duration.Companion.milliseconds

/** What the person looks for among the conversations the computer keeps: [query]'s words, in [project] or in any open one. */
data class HistoryQuery(val query: String = "", val project: String? = null)

/** What a search shows. */
data class HistoryResults(
    /** What [conversations] answer; null until the first answer. */
    val answers: HistoryQuery? = null,
    val conversations: List<SavedConversation> = emptyList(),
    /** Whether more matched than these. */
    val more: Boolean = false,
    /** Whether the computer still reads its histories, so that these may yet change. */
    val reading: Boolean = false,
    /** Whether an answer is awaited: to a new query, or for more. */
    val searching: Boolean = false,
    val failure: Exception? = null,
    /** Whether [failure] is of the page after [conversations], rather than of the search itself. */
    val failedMore: Boolean = false,
) {
    /** Whether what shows was found for something other than [query]. */
    fun answersAnother(query: HistoryQuery): Boolean =
        answers != null && (answers.project != query.project || answers.query.trim() != query.query.trim())
}

/**
 * Searches the computer's saved conversations as the person types: only once
 * they pause, and never showing an older query's answer over a newer one's.
 * A computer that hasn't read all its histories answers with what it has, and
 * is asked again until it has.
 */
class HistorySearch(
    private val scope: CoroutineScope,
    private val search: suspend (Call.SearchHistory) -> SavedConversations,
) {
    private val _results = MutableStateFlow(HistoryResults())
    val results: StateFlow<HistoryResults> = _results.asStateFlow()

    private var asked: HistoryQuery? = null
    private var asking: Job? = null

    /** Looks for [query], once the person pauses when [typing]; asks nothing again unless [again], as after a failure. */
    fun ask(query: HistoryQuery, typing: Boolean = false, again: Boolean = false) {
        if (query == asked && !again) return
        asked = query
        launch {
            if (typing) delay(PAUSE)
            var answer: SavedConversations
            do {
                answer = search(Call.SearchHistory(query.query.trim(), query.project))
                _results.update { shown ->
                    // Asked again, as on coming back to the list, it keeps the pages read past the first.
                    val rest = if (answer.more && shown.answers == query) {
                        val first = answer.conversations.mapTo(HashSet()) { it.id }
                        shown.conversations.drop(answer.conversations.size).filter { it.id !in first }
                    } else {
                        emptyList()
                    }
                    HistoryResults(query, answer.conversations + rest, if (rest.isEmpty()) answer.more else shown.more, answer.reading)
                }
                // The computer reads for a while before it answers, so this doesn't spin.
            } while (answer.reading)
        }
    }

    /** Looks for nothing any more, and shows nothing of what was found. */
    fun forget() {
        asking?.cancel()
        asked = null
        _results.value = HistoryResults()
    }

    /** Looks again for what was last looked for. */
    fun again() {
        asked?.let { ask(it, again = true) }
    }

    /**
     * Adds the next of what matched, once the computer has read its
     * histories: until then their order can change. After a failure the
     * person asks [again] first.
     */
    fun more() {
        val shown = _results.value
        val query = asked ?: return
        if (!shown.more || shown.reading || shown.searching || shown.failure != null || shown.answers != query) return
        launch(more = true) {
            val answer = search(Call.SearchHistory(query.query.trim(), query.project, from = shown.conversations.size))
            _results.value = shown.copy(
                // One that moved since, as when it was gone on with, isn't listed twice.
                conversations = (shown.conversations + answer.conversations).distinctBy { it.id },
                more = answer.more && answer.conversations.isNotEmpty(),
                failure = null,
            )
        }
    }

    private fun launch(more: Boolean = false, block: suspend () -> Unit) {
        asking?.cancel()
        _results.update { it.copy(searching = true, failure = null, failedMore = false) }
        asking = scope.launch {
            try {
                block()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                _results.update { it.copy(searching = false, reading = false, failure = e, failedMore = more) }
            }
        }
    }

    private companion object {
        /** How long the person stops typing before what they typed is looked for. */
        val PAUSE = 250.milliseconds
    }
}
