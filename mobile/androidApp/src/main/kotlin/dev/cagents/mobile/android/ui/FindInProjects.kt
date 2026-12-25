package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.client.unsearchedNote

/** What the person looks for in Projects, and where they had read to before they did. */
@Stable
internal class Finding(open: Boolean = false, query: String = "", private var index: Int = 0, private var offset: Int = 0) {
    /** Whether the search shows in place of the title. */
    var open by mutableStateOf(open)
        private set
    var query by mutableStateOf(query)
        private set

    /** Just opened, and to be typed in. */
    var asked by mutableStateOf(false)
        private set

    val words: String get() = query.trim()
    val active: Boolean get() = words.isNotEmpty()

    fun open() {
        open = true
        asked = true
    }

    fun typing() {
        asked = false
    }

    /** Looks for [query]. The best way to read what matches is from the top; done looking, [list] is back where it was. */
    fun look(query: String, list: LazyListState) {
        val before = words
        if (!active) {
            index = list.firstVisibleItemIndex
            offset = list.firstVisibleItemScrollOffset
        }
        this.query = query.take(MAX_QUERY)
        when {
            words == before -> Unit
            active -> list.requestScrollToItem(0)
            else -> list.requestScrollToItem(index, offset)
        }
    }

    fun close(list: LazyListState) {
        look("", list)
        open = false
    }

    companion object {
        val Saver: Saver<Finding, Any> = listSaver<Finding, Any>(
            save = { listOf(it.open, it.query, it.index, it.offset) },
            restore = { (open, query, index, offset) -> Finding(open as Boolean, query as String, index as Int, offset as Int) },
        )
    }
}

/** The bar while the person searches [list]: the field, and the way back to the title. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun SearchBar(finding: Finding, list: LazyListState) {
    val focus = LocalFocusManager.current
    val requester = remember { FocusRequester() }
    LaunchedEffect(finding.asked) {
        if (finding.asked) {
            requester.requestFocus()
            finding.typing()
        }
    }
    val clear = Color.Transparent
    TopAppBar(
        navigationIcon = { IconButton(onClick = { finding.close(list) }) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Close search") } },
        title = {
            TextField(
                value = finding.query,
                onValueChange = { finding.look(it, list) },
                placeholder = { Text("Search", maxLines = 1) },
                trailingIcon = if (finding.query.isEmpty()) {
                    null
                } else {
                    ({ IconButton(onClick = { finding.look("", list) }) { Icon(Icons.Outlined.Close, "Clear search") } })
                },
                singleLine = true,
                textStyle = MaterialTheme.typography.bodyLarge,
                colors = TextFieldDefaults.colors(
                    focusedContainerColor = clear, unfocusedContainerColor = clear,
                    focusedIndicatorColor = clear, unfocusedIndicatorColor = clear,
                ),
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                keyboardActions = KeyboardActions(onSearch = { focus.clearFocus() }),
                modifier = Modifier
                    .fillMaxWidth()
                    .focusRequester(requester)
                    .semantics { contentDescription = "Search projects, channels, chats and worktrees" }
                    .escapeLeavesField(focus),
            )
        },
    )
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
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(search, live, words == null, lifecycle) {
        if (words != null && live) lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) { search.keepLooking() }
    }
}

/** What one computer was asked of its saved chats, and what it found. */
internal class FoundOn(val on: OnComputer, val search: HistorySearch, val results: HistoryResults)

/** The saved chats that match [words], beneath what is open: [shown], those of [found] not listed above. */
internal fun LazyListScope.savedConversations(
    words: String,
    found: List<FoundOn>,
    shown: SavedChats,
    /** Where a chat ran, where that tells it from others. */
    place: @Composable (SavedChat) -> String?,
    now: Long,
    onChoose: (SavedChat) -> Unit,
) {
    historyProblems(found.filter { !it.results.failedMore }, several = found.size > 1)
    val unsearched = unsearchedNote(
        found.filter { it.on.link.live && it.results.answers != null && it.results.failure == null }.map { it.results.unsearched },
    )
    items(shown.chats, key = { "saved/${it.key}" }, contentType = { "conversation" }) { ConversationRow(it.chat, place(it), now) { _ -> onChoose(it) } }
    // Beneath the chats, which it doesn't move as it comes and goes.
    if (unsearched != null) item(key = "unsearched", contentType = "note") { FindNote(unsearched) }
    historyProblems(found.filter { it.results.failedMore }, several = found.size > 1)
    if (shown.waitsFor != null) {
        moreConversations()
    } else if (shown.chats.isEmpty() && unsearched == null && found.none { it.results.failure != null }) {
        val asked = found.filter { it.on.link.live }
        item(key = "saved-note", contentType = "note") {
            FindNote(
                when {
                    asked.isEmpty() -> "Saved chats are searched once connected again."
                    asked.any { it.results.pending(HistoryQuery(words)) || it.results.unsearched != null } -> "Looking through saved chats…"
                    found.all { it.results.conversations.isEmpty() } -> "No saved chats match."
                    else -> "No others match."
                },
            )
        }
    }
}

/** Why some of [found] couldn't be read, naming the computer where there are [several]. */
internal fun LazyListScope.historyProblems(found: List<FoundOn>, several: Boolean) = found.forEach { one ->
    val failure = one.results.failure ?: return@forEach
    // One of several that can't be reached says so itself.
    if (several && !one.on.link.live) return@forEach
    item(key = "failure/${one.on.id}", contentType = "failure") {
        val why = one.on.vm.explainHistory(failure)
        HistoryProblem(if (several && one.on.name !in why) "${one.on.name}: $why" else why, one.search::again)
    }
}

/** Whether an answer to [query] is still to come. */
internal fun HistoryResults.pending(query: HistoryQuery): Boolean = answers == null || answersAnother(query) || searching || reading

/** What a section of the results says in place of rows. */
@Composable
internal fun FindNote(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier
            .fillMaxWidth()
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 12.dp)
            .semantics { liveRegion = LiveRegionMode.Polite },
    )
}
