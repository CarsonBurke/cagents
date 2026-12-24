package dev.cagents.mobile.android.ui

import android.net.Uri
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Computer
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.AssistChip
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.Shared
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.fileSize
import dev.cagents.mobile.client.startAttachmentsHint
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch

/** A chat that can take what was shared, and where it is, in words. */
internal data class ShareTarget(val session: Session, val title: String, val place: String?)

/** The open chats of [tree], the one last active first. An agent another chat started is that one's to talk to. */
internal fun shareTargets(tree: AgentsTree): List<ShareTarget> {
    val channels = tree.projects.flatMap { project -> project.channels.map { it.id to it.title } }.toMap()
    return tree.entries.map { it.session }
        .filter { it.surface == SessionSurface.Chat && it.watchable && !it.exited }
        .sortedWith(compareByDescending<Session> { it.activeAt ?: 0L }.thenBy { it.id })
        .map { session ->
            val name = sessionName(session)
            val channel = channels[session.channel]?.takeIf { it.isNotBlank() && it != name.text }
            ShareTarget(session, name.text, listOfNotNull(name.placeBesideIt(session.project), channel).joinToString(" / ").ifEmpty { null })
        }
}

/** Those of [targets] that [words] name. */
internal fun matching(targets: List<ShareTarget>, words: String): List<ShareTarget> =
    if (words.isBlank()) targets else targets.filter { one -> listOfNotNull(one.title, one.place).any { it.contains(words.trim(), ignoreCase = true) } }

/** How many chats a list has before a search helps more than it takes up. */
private const val SEARCH_FROM = 9

/**
 * Which chat what another app [shared] goes to, on the computer it names,
 * which the person can change here. It joins what they are writing there,
 * to read and send themselves, or starts a new chat.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ShareSheet(app: AppViewModel, shared: Shared, onNewChat: (NewWorkTarget) -> Unit) {
    val computers by app.computers.collectAsStateWithLifecycle()
    val standings by app.standings.collectAsStateWithLifecycle()
    val current by app.current.collectAsStateWithLifecycle()
    var chosen by rememberSaveable { mutableStateOf<String?>(null) }
    var choosing by rememberSaveable { mutableStateOf(false) }
    val vm = computers.firstOrNull { it.id == chosen } ?: current ?: return
    val sheet = rememberModalBottomSheetState(
        skipPartiallyExpanded = true,
        confirmValueChange = { value ->
            // A tap or swipe away from the computers goes to the chats, not out of the sheet.
            val back = value == SheetValue.Hidden && choosing
            if (back) choosing = false
            !back
        },
    )
    ModalBottomSheet(
        onDismissRequest = { app.dropShared(shared) },
        sheetState = sheet,
        contentWindowInsets = { WindowInsets.safeDrawing.only(WindowInsetsSides.Top) },
    ) {
        val content = Modifier
            .keepSheetInView(sheet)
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
            .clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth)
            .padding(bottom = 8.dp)
        BackHandler(enabled = choosing) { choosing = false }
        if (choosing) {
            PickerPage(
                "Computer",
                standings.map { each ->
                    PickerOption(each.id, each.name, if (each.away) "Can’t be reached" else null, each.id == vm.id) { chosen = each.id }
                },
                search = null, onBack = { choosing = false }, content,
            )
            return@ModalBottomSheet
        }
        Column(content) {
            Column(Modifier.padding(horizontal = 16.dp)) {
                Text("Add to a chat", style = MaterialTheme.typography.titleLarge, modifier = Modifier.semantics { heading() })
                Text(
                    "You can read and change it there before you send it.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            SharedPreview(shared)
            if (computers.size > 1) {
                val name by vm.name.collectAsStateWithLifecycle()
                AssistChip(
                    onClick = { choosing = true },
                    label = { Text(name, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    leadingIcon = { Icon(Icons.Outlined.Computer, null, Modifier.size(18.dp)) },
                    trailingIcon = { Icon(Icons.Outlined.KeyboardArrowDown, null, Modifier.size(18.dp)) },
                    modifier = Modifier.padding(horizontal = 16.dp).semantics {
                        contentDescription = "Computer: $name"
                        role = Role.DropdownList
                    },
                )
            }
            // Each computer's list starts at its own top, with a search of its own.
            key(vm.id) { Targets(app, vm, shared, onNewChat, Modifier.weight(1f, fill = false)) }
        }
    }
}

@Composable
private fun Targets(app: AppViewModel, vm: MainViewModel, shared: Shared, onNewChat: (NewWorkTarget) -> Unit, modifier: Modifier) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val link by vm.link.collectAsStateWithLifecycle()
    val name by vm.name.collectAsStateWithLifecycle()
    val remote by vm.remote.collectAsStateWithLifecycle()
    val focus = LocalFocusManager.current
    var query by rememberSaveable { mutableStateOf("") }
    val targets = remember(agents?.tree) { agents?.tree?.let(::shareTargets) }
    val shown = remember(targets, query) { matching(targets.orEmpty(), query) }
    if (targets != null && targets.size >= SEARCH_FROM) {
        OutlinedTextField(
            value = query,
            onValueChange = { query = it.take(MAX_QUERY) },
            placeholder = { Text("Search chats") },
            leadingIcon = { Icon(Icons.Outlined.Search, null) },
            singleLine = true,
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Search),
            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 4.dp).escapeLeavesField(focus),
        )
    }
    val scope = rememberCoroutineScope()
    var starting by remember { mutableStateOf(false) }
    var refused by remember { mutableStateOf(false) }
    val clear = ListItemDefaults.colors(containerColor = Color.Transparent)
    LazyColumn(modifier) {
        if (link.canStartChat && query.isBlank()) {
            item(key = "new", contentType = "new") {
                val takes = shared.files.isEmpty() || !remote.lacks(Feature.StartAttachments)
                val tint = if (takes) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface.copy(alpha = 0.38f)
                ListItem(
                    headlineContent = { Text("New chat", color = tint) },
                    supportingContent = when {
                        !takes -> ({ Text(startAttachmentsHint(name)) })
                        refused -> ({ Text("The last new chat is still starting. Try again once it has.") })
                        else -> null
                    },
                    leadingContent = { Icon(Icons.Outlined.Add, null, tint = tint) },
                    colors = clear,
                    modifier = Modifier.clickable(enabled = takes, role = Role.Button) {
                        if (!starting) scope.launch {
                            starting = true
                            val target = app.startWithShared(shared, vm.id)
                            starting = false
                            if (target == null) refused = true else onNewChat(target)
                        }
                    },
                )
            }
        }
        items(shown, key = { "chat/${it.session.id}" }, contentType = { "chat" }) { target ->
            ListItem(
                headlineContent = { Text(target.title, maxLines = 2, overflow = TextOverflow.Ellipsis) },
                supportingContent = target.place?.let { { Text(it, maxLines = 1, overflow = TextOverflow.Ellipsis) } },
                leadingContent = { ProviderMark(target.session.provider, 24.dp) },
                colors = clear,
                modifier = Modifier.clickable(role = Role.Button) { app.addShared(shared, vm.id, target.session.id) },
            )
        }
        val nothing = when {
            targets == null -> if (link.live) "Finding the chats on $name…" else "Waiting for $name to connect…"
            targets.isEmpty() -> "No chat is open on $name."
            shown.isEmpty() -> "No chat matches that."
            else -> null
        }
        nothing?.let { item(key = "nothing", contentType = "note") { FindNote(it) } }
    }
}

/** What was shared: its first words, and its files by name. */
@Composable
private fun SharedPreview(shared: Shared) {
    val context = LocalContext.current
    val files by produceState<List<PickedFile>>(emptyList(), shared) {
        value = shared.files.take(PREVIEWED).map { uri ->
            try {
                pickedFile(context, Uri.parse(uri))
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                PickedFile("File", null, image = false)
            }
        }
    }
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHighest,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp),
    ) {
        Column(Modifier.padding(12.dp)) {
            if (shared.text.isNotEmpty()) {
                Text(shared.text, style = MaterialTheme.typography.bodyMedium, maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
            files.forEach { file ->
                Row(Modifier.padding(vertical = 2.dp), verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Outlined.Description, null, Modifier.size(18.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    Spacer(Modifier.width(8.dp))
                    Text(
                        listOfNotNull(file.name, file.size?.let(::fileSize)).joinToString(" · "),
                        style = MaterialTheme.typography.bodyMedium, maxLines = 1, overflow = TextOverflow.MiddleEllipsis,
                    )
                }
            }
            val more = shared.files.size - PREVIEWED
            if (more > 0) Text("and $more more", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

/** How many of the files are named before the rest are only counted. */
private const val PREVIEWED = 3
