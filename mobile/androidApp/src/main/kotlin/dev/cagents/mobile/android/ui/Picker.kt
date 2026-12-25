package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Search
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
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp

/** One thing a [PickerPage] lists. */
internal class PickerOption(
    /** Tells it from the others, and is found by the search as well as its words are. */
    val key: String,
    val title: String,
    val detail: String?,
    val selected: Boolean,
    val mark: (@Composable () -> Unit)? = null,
    val enabled: Boolean = true,
    val onPick: () -> Unit,
)

/** The search words of a list long enough to need them. */
internal class PickerSearch(val placeholder: String, val nothing: String)

/** How many rows a list has before a search helps more than it takes up. */
internal const val SEARCH_FROM = 9

/** The [title] of a page in a sheet's place, and the way back to the sheet. */
@Composable
internal fun PageTitle(title: String, onBack: () -> Unit) {
    Row(Modifier.fillMaxWidth().padding(start = 4.dp, end = 16.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") }
        Text(title, style = MaterialTheme.typography.titleLarge, modifier = Modifier.padding(start = 4.dp).semantics { heading() })
    }
}

/**
 * What narrows a long list: a row that says so until it is tapped, then a
 * field to type in, so a list opened to choose from isn't headed by a field
 * no one asked for.
 */
@Stable
internal class PickerQuery(open: Boolean = false, words: String = "") {
    var open by mutableStateOf(open)
        private set
    var words by mutableStateOf(words)

    /** Whether the field, just asked for, is still to take the keyboard; one restored doesn't. */
    var asked = false

    fun ask() {
        open = true
        asked = true
    }

    companion object {
        val Saver = listSaver<PickerQuery, Any>(save = { listOf(it.open, it.words) }, restore = { PickerQuery(it[0] as Boolean, it[1] as String) })
    }
}

/**
 * The list one of a sheet's choices opens, in the sheet's place: choosing one goes
 * back to the sheet, as Back does without choosing. A long list opens at
 * the one chosen, under a [search].
 */
@Composable
internal fun PickerPage(title: String, options: List<PickerOption>, search: PickerSearch?, onBack: () -> Unit, modifier: Modifier = Modifier) {
    val query = rememberSaveable(title, saver = PickerQuery.Saver) { PickerQuery() }
    val words = query.words.trim()
    val shown = if (words.isEmpty()) options else options.filter { option ->
        listOfNotNull(option.title, option.detail, option.key).any { it.contains(words, ignoreCase = true) }
    }
    Column(modifier) {
        PageTitle(title, onBack)
        if (search != null && options.size >= SEARCH_FROM) {
            PickerSearchField(query, search.placeholder)
            if (shown.isEmpty()) SheetHint(search.nothing)
        }
        // The one before stays in view, to say there is more above.
        val list = rememberLazyListState(initialFirstVisibleItemIndex = (options.indexOfFirst { it.selected } - 1).coerceAtLeast(0))
        LazyColumn(Modifier.weight(1f, fill = false).selectableGroup(), state = list) {
            items(shown, key = { it.key }) { option ->
                SheetChoice(option.title, option.detail, option.selected, option.enabled, option.mark) {
                    option.onPick()
                    onBack()
                }
            }
        }
    }
}

/** Narrows a list to what the person types, once they ask to. */
@Composable
internal fun PickerSearchField(query: PickerQuery, placeholder: String) {
    if (!query.open) {
        Row(
            Modifier.fillMaxWidth().clickable(role = Role.Button, onClick = query::ask).heightIn(min = 48.dp).padding(horizontal = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(Icons.Outlined.Search, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Text(
                placeholder,
                style = MaterialTheme.typography.bodyLarge,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(start = 16.dp),
            )
        }
        return
    }
    val focus = remember { FocusRequester() }
    LaunchedEffect(focus) {
        if (query.asked) focus.requestFocus()
        query.asked = false
    }
    OutlinedTextField(
        value = query.words,
        onValueChange = { query.words = it },
        placeholder = { Text(placeholder) },
        leadingIcon = { Icon(Icons.Outlined.Search, null) },
        singleLine = true,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Search),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp).focusRequester(focus).escapeLeavesField(LocalFocusManager.current),
    )
}
