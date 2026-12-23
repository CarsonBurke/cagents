package dev.cagents.mobile.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.AgentState
import dev.cagents.mobile.client.FoundAgents
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.protocol.SavedConversation

/** What the person looks for in Projects, and where they had read to before they did. */
@Stable
internal class Finding(query: String = "", state: AgentState? = null, private var index: Int = 0, private var offset: Int = 0) {
    var query by mutableStateOf(query)
        private set

    /** The only state to show, when they chose one. */
    var state by mutableStateOf(state)
        private set

    val words: String get() = query.trim()
    val active: Boolean get() = words.isNotEmpty() || state != null

    /** Looks for [query] in [state]. The best way to read what matches is from the top; done looking, [list] is back where it was. */
    fun look(query: String, state: AgentState?, list: LazyListState) {
        val wasActive = active
        val before = words to this.state
        if (!wasActive) {
            index = list.firstVisibleItemIndex
            offset = list.firstVisibleItemScrollOffset
        }
        this.query = query.take(MAX_QUERY)
        this.state = state
        when {
            words to state == before -> Unit
            active -> list.requestScrollToItem(0)
            else -> list.requestScrollToItem(index, offset)
        }
    }

    companion object {
        val Saver: Saver<Finding, Any> = listSaver<Finding, Any>(
            save = { listOf(it.query, it.state?.name.orEmpty(), it.index, it.offset) },
            restore = { (query, state, index, offset) ->
                Finding(query as String, AgentState.entries.firstOrNull { it.name == state }, index as Int, offset as Int)
            },
        )
    }
}

/** A state by the words its chip shows. */
internal fun agentStateLabel(state: AgentState): String = when (state) {
    AgentState.NeedsYou -> "Needs you"
    AgentState.NotFinished -> "Not finished"
    AgentState.Working -> "Working"
    AgentState.Done -> "Done"
}

/** Searches the list beneath it. */
@Composable
internal fun FindField(
    query: String,
    onQuery: (String) -> Unit,
    /** Whether to start typing here, as when asked to search from another screen. */
    asked: Boolean,
    onAsked: () -> Unit,
) {
    val focus = LocalFocusManager.current
    val requester = remember { FocusRequester() }
    LaunchedEffect(asked) {
        if (asked) {
            requester.requestFocus()
            onAsked()
        }
    }
    OutlinedTextField(
        value = query,
        onValueChange = onQuery,
        placeholder = { Text("Search projects, channels, chats…", maxLines = 1, overflow = TextOverflow.Ellipsis) },
        leadingIcon = { Icon(Icons.Outlined.Search, null) },
        trailingIcon = if (query.isEmpty()) {
            null
        } else {
            ({ IconButton(onClick = { onQuery("") }) { Icon(Icons.Outlined.Close, "Clear search") } })
        },
        singleLine = true,
        shape = CircleShape,
        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
        keyboardActions = KeyboardActions(onSearch = { focus.clearFocus() }),
        modifier = Modifier
            .fillMaxWidth()
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 4.dp)
            .focusRequester(requester)
            .semantics { contentDescription = "Search projects, channels, chats and worktrees" }
            .escapeLeavesField(focus),
    )
}

/** Narrows the list to the agents in one state: those that have any, and the [chosen] one, which tapped again lets go. */
@Composable
internal fun StateChips(counts: Map<AgentState, Int>, chosen: AgentState?, onChoose: (AgentState?) -> Unit) {
    Row(
        Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).clearOfSides().padding(horizontal = 16.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        AgentState.entries.forEach { state ->
            val count = counts[state] ?: 0
            if (count > 0 || state == chosen) {
                FilterChip(
                    selected = state == chosen,
                    onClick = { onChoose(state.takeIf { it != chosen }) },
                    label = { Text("${agentStateLabel(state)} $count") },
                )
            }
        }
    }
}

/** Keeps [search] looking for [words] as they are typed, and for nothing when they are null. */
@Composable
internal fun LookForSaved(search: HistorySearch, words: String?, live: Boolean) {
    // Coming back to the list, or to the computer, looks again: what it found may have been gone on with.
    LaunchedEffect(search, live, words == null) {
        when {
            words == null -> search.forget()
            live -> search.ask(HistoryQuery(words), typing = true, again = true)
        }
    }
    LaunchedEffect(search, words) {
        if (words != null && live) search.ask(HistoryQuery(words), typing = true)
    }
}

/** How many rows a search shows; a project found by its name alone is one. */
private val FoundAgents.rows: Int
    get() = projects.sumOf { project ->
        (project.channels.sumOf { it.tabs.size.coerceAtLeast(1) } + project.loose.sumOf { 1 + it.agents.size }).coerceAtLeast(1)
    } + elsewhere.sumOf { 1 + it.agents.size }

/**
 * How much a search for [words] found, for TalkBack: of what is open, and of
 * the saved chats in [results], [saved] of them not listed among those open.
 * [results] is null where they aren't searched. Null until all of it was
 * heard of. Reading on through a long list of them says nothing new.
 */
internal fun foundSpoken(open: FoundAgents, words: String, results: HistoryResults?, saved: Int): String? {
    val failed = results?.failure != null && !results.failedMore
    val ofSaved = when {
        results == null || failed -> null
        results.searching || results.reading || results.answers == null || results.answersAnother(HistoryQuery(words)) -> return null
        saved == 0 && !results.more -> null
        results.more || saved > SAVED_COUNTED -> "many saved chats"
        else -> count(saved.toLong(), "saved chat")
    }
    val ofOpen = open.rows.takeIf { it > 0 }?.let { "$it open" }
    return listOfNotNull(ofOpen, ofSaved).joinToString(" and ").ifEmpty { null }?.let { "Found $it" }
        ?: if (results == null || failed) "Nothing open found" else "Nothing found"
}

/** Fewer than one answer of the computer's holds, so that the count doesn't depend on how far the list was read. */
private const val SAVED_COUNTED = 20

/** Reads [spoken] out as it changes, and shows nothing. While it is null, what was said last stands. */
@Composable
internal fun SayFound(spoken: String?) {
    var said by remember { mutableStateOf("") }
    LaunchedEffect(spoken) { spoken?.let { said = it } }
    Box(
        Modifier.size(1.dp).semantics {
            liveRegion = LiveRegionMode.Polite
            if (said.isNotEmpty()) contentDescription = said
        },
    )
}

/** Whether a search for [words] has said all it will, and it is nothing. */
internal fun HistoryResults.foundNone(words: String): Boolean =
    answers != null && !answersAnother(HistoryQuery(words)) && conversations.isEmpty() && !searching && !reading && failure == null

/** The conversations the computer keeps that match [words], beneath what is open: [shown] of [results], those not listed above. */
internal fun LazyListScope.savedConversations(
    words: String,
    results: HistoryResults,
    shown: List<SavedConversation>,
    live: Boolean,
    computer: String,
    showProject: Boolean,
    now: Long,
    explain: (Exception) -> String,
    onAgain: () -> Unit,
    onChoose: (SavedConversation) -> Unit,
) {
    val other = results.answers == null || results.answersAnother(HistoryQuery(words))
    if (!live && other) {
        // What was found for other words would pass for what these find.
        item(key = "saved-note", contentType = "note") { FindNote("Saved chats are searched once $computer is connected again.") }
        return
    }
    results.failure?.takeUnless { results.failedMore }?.let { failure ->
        item(key = "saved-failure", contentType = "failure") { HistoryProblem(explain(failure), onAgain) }
    }
    items(shown, key = { "saved/${it.id}" }, contentType = { "conversation" }) { ConversationRow(it, showProject, now, onChoose) }
    if (results.more && !results.reading) {
        moreConversations(results, explain, onAgain)
    } else if (shown.isEmpty() && results.failure == null) {
        item(key = "saved-note", contentType = "note") {
            FindNote(
                when {
                    other || results.searching || results.reading -> "Looking through saved chats…"
                    results.conversations.isEmpty() -> "No saved chats match."
                    else -> "No others match."
                },
                spoken = false,
            )
        }
    }
}

/** What a section of the results says in place of rows, read out unless [SayFound] does. */
@Composable
internal fun FindNote(text: String, spoken: Boolean = true) {
    Text(
        text,
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier
            .fillMaxWidth()
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 12.dp)
            .semantics { if (spoken) liveRegion = LiveRegionMode.Polite },
    )
}
