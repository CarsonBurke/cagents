package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SavedConversations
import dev.cagents.mobile.protocol.Unsearched
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds

/** What the person looks for among the conversations the computer keeps: [query]'s words, in [project] or in any open one. */
data class HistoryQuery(val query: String = "", val project: String? = null)

/** What a search shows. */
data class HistoryResults(
    /** What [conversations] answer; null until the first answer. */
    val answers: HistoryQuery? = null,
    val conversations: List<SavedConversation> = emptyList(),
    /** Whether more matched than these. */
    val more: Boolean = false,
    /**
     * How many of the computer's matches, best first, were read since its
     * first page last was. What [conversations] has beyond them was read
     * before, and others may have come to rank among it.
     */
    val read: Int = 0,
    /**
     * The time of the oldest chat that a list of several computers' chats had
     * gone on to, past this computer's, before the search was asked again.
     * There may be [more] again since, but what was listed stays. Null when
     * nothing was.
     */
    val reached: Long? = null,
    /** Whether the computer still reads its histories, so that these may yet change. */
    val reading: Boolean = false,
    /** Why what was said wasn't all looked through, so that some may be missing; null when it was, or the computer doesn't say. */
    val unsearched: Unsearched? = null,
    /** Whether an answer is awaited: to a new query, or for more. */
    val searching: Boolean = false,
    val failure: Exception? = null,
    /** Whether [failure] is of the page after [conversations], rather than of the search itself. */
    val failedMore: Boolean = false,
) {
    /** Whether what shows was found for something other than [query]. */
    fun answersAnother(query: HistoryQuery): Boolean =
        answers != null && (answers.project != query.project || answers.query.trim() != query.query.trim())

    /** The search that asking again later may find more for; null while it is under way, or has nothing more to find. */
    internal val unfinished: HistoryQuery?
        get() = answers.takeIf { unsearched != null && !searching && !reading && failure == null }
}

/**
 * What to tell the person of searches that may have missed chats, one of each
 * computer asked, in the desktop's words. Said once for all of them; null
 * when there is nothing to tell, as while only the latest is still to be read.
 */
fun unsearchedNote(searches: List<Unsearched?>): String? = when {
    searches.isEmpty() -> null
    searches.all { it == Unsearched.Failed } -> "Messages couldn't be searched just now. Trying again…"
    searches.any { it == Unsearched.Failed || it == Unsearched.Partly || it == Unsearched.Unknown } ->
        "Some messages couldn't be searched, so chats may be missing."
    searches.any { it == Unsearched.Reading } -> "Still reading chats, so some may be missing."
    else -> null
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
                answer = firstPage(query)
                _results.update { it.answeredBy(answer, query) }
                // The computer reads for a while before it answers, so this doesn't spin.
            } while (answer.reading)
        }
    }

    /**
     * Asks again now and then while the computer hasn't looked through all
     * that was said, until it has or this is cancelled: run it only while the
     * results are on screen. What shows stays until there is a better answer.
     */
    suspend fun keepLooking() {
        // Kept while more is read of the same search, which interrupts this:
        // what is found meanwhile can have more read each time.
        var paced: HistoryQuery? = null
        var pause: Duration? = null
        _results.map { it.unfinished }.distinctUntilChanged().collectLatest { query ->
            if (query == null) return@collectLatest
            if (query != paced) {
                paced = query
                pause = null
            }
            while (true) {
                when (val why = _results.value.unsearched) {
                    Unsearched.Partly, Unsearched.Unknown -> delay(LATER)
                    else -> {
                        val wait = pause ?: if (why == Unsearched.Latest) MOMENT else SOON
                        delay(wait)
                        pause = (wait * 2).coerceAtMost(LONGEST)
                    }
                }
                val answer = try {
                    firstPage(query)
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    // What it said before still holds.
                    continue
                }
                // One that hasn't read its histories again yet has less than what shows.
                if (!answer.reading) _results.update { if (it.unfinished == query) it.answeredBy(answer, query) else it }
            }
        }
    }

    private suspend fun firstPage(query: HistoryQuery): SavedConversations =
        search(Call.SearchHistory(query.query.trim(), query.project))

    /** What shows once [answer] came to [query]: asked again, as on coming back to the list, with the rest of what was read before. */
    private fun HistoryResults.answeredBy(answer: SavedConversations, query: HistoryQuery): HistoryResults {
        val goesOn = answer.more && answers == query
        val rest = if (goesOn) {
            val first = answer.conversations.mapTo(HashSet()) { it.id }
            conversations.filter { it.id !in first }
        } else {
            emptyList()
        }
        return HistoryResults(
            answers = query,
            conversations = answer.conversations + rest,
            // Even past the end of what was read before: more may match by now.
            more = answer.more,
            read = answer.conversations.size,
            reached = when {
                !goesOn -> null
                // Read to its end, it held up none of the others' chats.
                !more -> Long.MIN_VALUE
                else -> listOfNotNull(reached, conversations.minOfOrNull { it.updatedAt }).minOrNull()
            },
            reading = answer.reading,
            unsearched = answer.unsearched,
        )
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
            var next = shown
            // A page of only what shows already adds no row, and so nothing that would ask for the one after it.
            do {
                val answer = search(Call.SearchHistory(query.query.trim(), query.project, from = next.read))
                next = next.copy(
                    // One that moved since, as when it was gone on with, isn't listed twice.
                    conversations = (next.conversations + answer.conversations).distinctBy { it.id },
                    more = answer.more && answer.conversations.isNotEmpty(),
                    read = next.read + answer.conversations.size,
                )
            } while (next.more && next.conversations.size == shown.conversations.size)
            _results.value = next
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
                // Failed, it holds up none of the others' chats, which stay when it is asked again.
                _results.update { it.copy(searching = false, reading = false, failure = e, failedMore = more, reached = Long.MIN_VALUE) }
            }
        }
    }

    private companion object {
        /** How long the person stops typing before what they typed is looked for. */
        val PAUSE = 250.milliseconds

        /**
         * How soon what wasn't all looked through is looked for again, then
         * twice as late each time up to [LONGEST]. With the seconds an answer
         * can take, that stays below the 20 after which a computer looks for
         * new messages on being asked: past it, every answer would say that
         * some are to be read.
         */
        val SOON = 3.seconds
        val LONGEST = 10.seconds

        /** [SOON] when only the latest messages are to be read, as on the first search in a while. */
        val MOMENT = 1.seconds

        /** The same when some of it couldn't be: the computer tries that again after a minute. */
        val LATER = 60.seconds
    }
}
