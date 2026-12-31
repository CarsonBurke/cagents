package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

internal const val LICENSES_TITLE = "Open-source licenses"

/** Several artifacts can be parts of one library. A native library or
 * typeface can also come inside another artifact, with its own terms. */
@Serializable
internal data class LicensedLibrary(
    val name: String,
    val license: String,
    val texts: List<String>,
    val modules: List<String> = emptyList(),
    val includedIn: String? = null,
    val components: List<String> = emptyList(),
) {
    fun matches(query: String): Boolean = name.contains(query, ignoreCase = true) ||
        license.contains(query, ignoreCase = true) ||
        components.any { it.contains(query, ignoreCase = true) } ||
        modules.any { it.contains(query, ignoreCase = true) }
}

internal sealed interface LicensesPage {
    data class Index(val libraries: List<LicensedLibrary>) : LicensesPage
    data class Notice(val library: LicensedLibrary, val text: String) : LicensesPage
}

/** Leave line wrapping to the phone, preserving paragraphs and the words of each notice. */
private val paragraph = Regex("\\n[ \\t]*\\n+")
private fun readableNotice(text: String) = text.trim().split(paragraph).joinToString("\n\n") { section ->
    section.lineSequence().joinToString(" ") { it.trim() }
}

/** Only a name is saved in navigation. Read just that entry's texts from
 * this build's index, including when Android restores the page directly. */
internal fun readLicenses(name: String?, read: (String) -> String): LicensesPage {
    val libraries = Json.decodeFromString<List<LicensedLibrary>>(read("index.json"))
    if (name == null) return LicensesPage.Index(libraries.sortedBy { it.name.lowercase() })
    val library = libraries.single { it.name == name }
    val text = library.texts.joinToString("\n\n") { readableNotice(read("$it.txt")) }
    return LicensesPage.Notice(library, text)
}

@Composable
internal fun LicensesScreen(library: String?, snackbar: SnackbarHostState, onBack: () -> Unit, onOpen: (String) -> Unit) {
    val assets = LocalContext.current.assets
    val page by produceState<Result<LicensesPage>?>(null, assets, library) {
        value = withContext(Dispatchers.IO) {
            runCatching {
                readLicenses(library) { file -> assets.open("licenses/$file").bufferedReader().use { it.readText() } }
            }
        }
    }
    SettingsFrame(if (library == null) LICENSES_TITLE else "License", snackbar, onBack) { frame ->
        when (val loaded = page?.getOrNull()) {
            is LicensesPage.Index -> LibraryList(loaded.libraries, onOpen, frame.settingsWidth())
            is LicensesPage.Notice -> LibraryNotice(loaded, frame)
            null -> if (page != null) Text("Couldn’t read the licenses in this app.", frame.settingsWidth().padding(16.dp))
        }
    }
}

@Composable
private fun LibraryList(libraries: List<LicensedLibrary>, onOpen: (String) -> Unit, modifier: Modifier) {
    val query = rememberSaveable(saver = PickerQuery.Saver) { PickerQuery() }
    val words = query.words.trim()
    val found = if (words.isEmpty()) libraries else libraries.filter { it.matches(words) }
    Column(modifier) {
        PickerSearchField(query, "Search libraries and licenses")
        if (found.isEmpty()) Text("No matching libraries", Modifier.padding(16.dp))
        key(words) {
            LazyColumn(contentPadding = PaddingValues(bottom = 16.dp)) {
                items(found, key = { it.name }) { library ->
                    ListItem(
                        headlineContent = { Text(library.name) },
                        supportingContent = { Text(library.license) },
                        trailingContent = { Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, null) },
                        modifier = Modifier.clickable(role = Role.Button) { onOpen(library.name) },
                    )
                }
            }
        }
    }
}

@Composable
private fun LibraryNotice(page: LicensesPage.Notice, modifier: Modifier) {
    val library = page.library
    val secondary = MaterialTheme.colorScheme.onSurfaceVariant
    val small = MaterialTheme.typography.bodyMedium
    Column(
        modifier.verticalScroll(rememberScrollState()).settingsWidth().padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(library.name, style = MaterialTheme.typography.headlineSmall, modifier = Modifier.semantics { heading() })
        Text(library.license, style = MaterialTheme.typography.titleMedium)
        library.includedIn?.let { Text("Included in $it", style = small, color = secondary) }
        val included = library.components.ifEmpty { library.modules }
        if (included.size > 1) {
            var expanded by rememberSaveable { mutableStateOf(false) }
            TextButton(onClick = { expanded = !expanded }) {
                Text(if (expanded) "Hide components" else "Show ${included.size} components")
            }
            if (expanded) Text(included.joinToString("\n"), style = small, color = secondary)
        } else if (library.components.isEmpty()) {
            Text(included.single(), style = small, color = secondary)
        }
        HorizontalDivider()
        SelectionContainer { Text(page.text, style = MaterialTheme.typography.bodyLarge) }
    }
}
