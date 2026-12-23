package dev.cagents.mobile.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.collectIsDraggedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.add
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.input.TextFieldLineLimits
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.text.input.clearText
import androidx.compose.foundation.text.input.rememberTextFieldState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.AgentSearch
import dev.cagents.mobile.client.AgentState

/** The search of a list, while it is open, and what it asks for. Survives leaving the list for what it found. */
@Stable
class ListSearch internal constructor(
    internal val words: TextFieldState,
    open: MutableState<Boolean>,
    states: MutableState<Set<AgentState>>,
) {
    var isOpen by open
        private set
    var states by states
        private set

    /** Set as the person opens it, and not when they come back to it: then the keyboard would cover what they found. */
    internal var toFocus by mutableStateOf(false)

    val asked: AgentSearch get() = AgentSearch(words.text.toString(), states)

    fun open() {
        isOpen = true
        toFocus = true
    }

    /** Forgets what was asked, so the list is whole again. */
    fun close() {
        isOpen = false
        clearWords()
        clearStates()
    }

    fun clearWords() = words.clearText()

    fun clearStates() {
        states = emptySet()
    }

    fun toggle(state: AgentState) {
        states = if (state in states) states - state else states + state
    }
}

@Composable
fun rememberListSearch(): ListSearch {
    val field = rememberTextFieldState()
    val open = rememberSaveable { mutableStateOf(false) }
    val states = rememberSaveable(stateSaver = StatesSaver) { mutableStateOf(emptySet()) }
    return remember(field, open, states) { ListSearch(field, open, states) }
}

private val StatesSaver = Saver<Set<AgentState>, ArrayList<String>>(
    save = { states -> states.mapTo(ArrayList()) { it.name } },
    restore = { names -> AgentState.entries.filterTo(LinkedHashSet()) { it.name in names } },
)

/**
 * The search in the title's place: its words, and beneath them the states to
 * narrow by, each with how many sessions the words find in it. Every state is
 * there whatever its count, so none moves as the person reaches for it.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ListSearchBar(search: ListSearch, counts: Map<AgentState, Int>) {
    val entry = remember { FocusRequester() }
    val focus = LocalFocusManager.current
    val keyboard = LocalSoftwareKeyboardController.current
    LaunchedEffect(search.toFocus) {
        if (search.toFocus) {
            search.toFocus = false
            // The field takes the focus as it appears, before the window would bring the keyboard for it.
            if (runCatching { entry.requestFocus() }.isSuccess) keyboard?.show()
        }
    }
    Surface(color = MaterialTheme.colorScheme.surface) {
        Column {
            TopAppBar(
                navigationIcon = {
                    IconButton(onClick = search::close) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Close search") }
                },
                title = {
                    TextField(
                        state = search.words,
                        placeholder = { Text("Search channels and agents") },
                        lineLimits = TextFieldLineLimits.SingleLine,
                        textStyle = MaterialTheme.typography.bodyLarge,
                        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Search),
                        onKeyboardAction = { focus.clearFocus() },
                        colors = TextFieldDefaults.colors(
                            focusedContainerColor = Color.Transparent,
                            unfocusedContainerColor = Color.Transparent,
                            focusedIndicatorColor = Color.Transparent,
                            unfocusedIndicatorColor = Color.Transparent,
                        ),
                        contentPadding = TextFieldDefaults.contentPaddingWithoutLabel(start = 0.dp, end = 0.dp),
                        modifier = Modifier.fillMaxWidth().focusRequester(entry).escapeCloses(search),
                    )
                },
                actions = {
                    if (search.words.text.isNotEmpty()) {
                        IconButton(
                            onClick = {
                                search.clearWords()
                                search.toFocus = true
                            },
                        ) { Icon(Icons.Outlined.Close, "Clear words") }
                    }
                },
            )
            Row(
                Modifier.fillMaxWidth().clearOfSides().horizontalScroll(rememberScrollState()).padding(horizontal = 16.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                AgentState.entries.forEach { state ->
                    FilterChip(
                        selected = state in search.states,
                        onClick = { search.toggle(state) },
                        label = { Text("${stateName(state)} ${counts[state] ?: 0}") },
                    )
                }
            }
        }
    }
}

/** Esc in the search's field closes it, as Back does once the keyboard is away. */
private fun Modifier.escapeCloses(search: ListSearch): Modifier = onKeyEvent { event ->
    if (event.key != Key.Escape) return@onKeyEvent false
    if (event.type == KeyEventType.KeyUp) search.close()
    true
}

/**
 * Lets the keyboard away once [list] is dragged: reading it needs the room
 * the keyboard takes.
 */
@Composable
internal fun KeyboardLeavesOnDrag(list: LazyListState) {
    val keyboard = LocalSoftwareKeyboardController.current
    val dragged by list.interactionSource.collectIsDraggedAsState()
    LaunchedEffect(dragged) { if (dragged) keyboard?.hide() }
}

/**
 * Room for [bottom] at the end of a list, and for the keyboard while it is
 * over it, so that its last rows can be reached and those beneath the
 * keyboard don't count as seen.
 */
@Composable
internal fun roomAtEnd(bottom: Dp): PaddingValues = WindowInsets.ime.add(WindowInsets(bottom = bottom)).asPaddingValues()

private fun stateName(state: AgentState): String = when (state) {
    AgentState.NeedsYou -> "Needs you"
    AgentState.Working -> "Working"
    AgentState.Failed -> "Failed"
    AgentState.Idle -> "Idle"
    AgentState.Exited -> "Exited"
}

/** Why [search] found nothing. */
internal fun nothingFound(search: AgentSearch): String {
    val words = search.query.trim()
    return when {
        search.states.isEmpty() -> "No project, channel, worktree or agent is called “$words”."
        words.isEmpty() -> "Nothing is ${eitherOf(search.states)} now."
        else -> "Nothing called “$words” is ${eitherOf(search.states)}."
    }
}

/** "working", "working or idle", as the end of a sentence. */
private fun eitherOf(states: Set<AgentState>): String = AgentState.entries.filter { it in states }.map {
    when (it) {
        AgentState.NeedsYou -> "waiting for you"
        AgentState.Working -> "working"
        AgentState.Failed -> "failed"
        AgentState.Idle -> "idle"
        AgentState.Exited -> "exited"
    }
}.let { words -> if (words.size == 1) words.single() else words.dropLast(1).joinToString(", ") + " or " + words.last() }
