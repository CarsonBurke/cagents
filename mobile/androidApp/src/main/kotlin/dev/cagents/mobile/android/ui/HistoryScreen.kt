package dev.cagents.mobile.android.ui

import android.content.ClipData
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.History
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SheetValue
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.protocol.SavedConversation
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.serialization.json.Json

/**
 * The conversations the computer's providers keep, the newest first, or what
 * the person searches for: one open on the computer opens on its tab, and any
 * other shows where it left off, to go on with.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun HistoryScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    /** Null where the list it came from shows beside it. */
    onBack: (() -> Unit)?,
    /** Opens a session on its tab. */
    onOpen: (session: String) -> Unit,
    onSettings: () -> Unit,
) {
    val link by vm.link.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val computer = computerName(settings.name, link.host, settings.host).ifBlank { "your computer" }
    val search = vm.history
    val results by search.results.collectAsStateWithLifecycle()
    var query by rememberSaveable { mutableStateOf("") }
    var project by rememberSaveable { mutableStateOf<String?>(null) }
    val projects = link.projects.orEmpty()
    // One closed since is no longer there to look in.
    val within = project?.takeIf { chosen -> projects.any { it.id == chosen } }
    val wanted = HistoryQuery(query, within)
    // Coming back to the screen, or to the computer, looks again: what it lists may have been gone on with.
    LaunchedEffect(search, link.live) { if (link.live) search.ask(wanted, again = true) }
    LaunchedEffect(search, wanted) { if (link.live) search.ask(wanted, typing = query.isNotBlank()) }

    val agents by vm.agents.collectAsStateWithLifecycle()
    var chosen by rememberSaveable(stateSaver = ChosenSaver) { mutableStateOf<SavedConversation?>(null) }
    val focus = LocalFocusManager.current
    val scope = rememberCoroutineScope()
    chosen?.let { kept ->
        SavedConversationSheet(
            vm = vm,
            // As the last search has it: gone on with elsewhere meanwhile, it is open now.
            conversation = results.conversations.firstOrNull { it.id == kept.id } ?: kept,
            computer = computer,
            link = link,
            running = { agents?.tree?.placeOf(it) != null },
            onOpen = {
                chosen = null
                onOpen(it)
            },
            onDismiss = { chosen = null },
        )
    }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            Column {
                TopAppBar(
                    navigationIcon = {
                        onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                    },
                    title = {
                        Column {
                            Text("Resume conversation", maxLines = 1, overflow = TextOverflow.Ellipsis)
                            Text(
                                "On $computer",
                                style = MaterialTheme.typography.labelMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    },
                )
                ConnectionBanner(
                    connection = link.connection,
                    hasData = results.answers != null,
                    live = link.live,
                    lastHeard = link.lastHeard,
                    computer = computer,
                    onRetry = vm::retryNow,
                    onSettings = onSettings,
                    onReviewHostKey = vm::reviewHostKey,
                )
                Column(Modifier.clearOfSides()) {
                    OutlinedTextField(
                        value = query,
                        onValueChange = { query = it.take(MAX_QUERY) },
                        placeholder = { Text("Search titles, prompts, replies, branches…", maxLines = 1, overflow = TextOverflow.Ellipsis) },
                        leadingIcon = { Icon(Icons.Outlined.Search, null) },
                        trailingIcon = if (query.isEmpty()) {
                            null
                        } else {
                            ({ IconButton(onClick = { query = "" }) { Icon(Icons.Outlined.Close, "Clear search") } })
                        },
                        singleLine = true,
                        shape = CircleShape,
                        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                        keyboardActions = KeyboardActions(onSearch = { focus.clearFocus() }),
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp)
                            .semantics { contentDescription = "Search conversations" }
                            .escapeLeavesField(focus),
                    )
                    if (projects.size > 1) {
                        Row(
                            Modifier.horizontalScroll(rememberScrollState()).selectableGroup().padding(horizontal = 16.dp, vertical = 4.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            FilterChip(selected = within == null, onClick = { project = null }, label = { Text("All projects") })
                            projects.forEach { each ->
                                FilterChip(
                                    selected = within == each.id,
                                    onClick = { project = each.id },
                                    label = { Text(each.name.ifBlank { "Untitled project" }) },
                                )
                            }
                        }
                    }
                    // In a place of its own, so the list doesn't move as each search starts and ends.
                    Box(Modifier.fillMaxWidth().padding(top = 4.dp).heightIn(min = 4.dp)) {
                        if (results.searching || results.reading) LinearProgressIndicator(Modifier.fillMaxWidth())
                    }
                }
            }
        },
    ) { padding ->
        when {
            // Nothing was looked for since the words changed, so what shows would pass for what they match.
            !link.live && results.answersAnother(wanted) -> EmptyState(
                Icons.Outlined.History,
                "Not connected",
                "Your search runs once $computer is connected again.",
                Modifier.padding(padding),
            )
            results.conversations.isNotEmpty() -> Conversations(
                results, showProject = within == null && projects.size > 1, padding,
                onMore = search::more,
                onAgain = { search.ask(wanted, again = true) },
                explain = vm::explainHistory,
                onChoose = { conversation ->
                    focus.clearFocus()
                    val open = conversation.session?.takeIf { agents?.tree?.placeOf(it) != null }
                    if (open == null) {
                        chosen = conversation
                    } else {
                        scope.launch {
                            // The sheet shows a message that can't go along.
                            if (vm.resumeMessages.staysBehind(conversation.id, open)) {
                                chosen = conversation
                            } else {
                                onOpen(open)
                            }
                        }
                    }
                },
            )
            results.failure != null -> EmptyState(
                Icons.Outlined.History,
                "No conversations could be listed",
                vm.explainHistory(results.failure!!),
                Modifier.padding(padding),
                action = { TextButton(onClick = { search.ask(wanted, again = true) }) { Text("Try again") } },
            )
            // Until the computer has read everything, nothing found yet isn't nothing to find.
            results.answers == null || results.searching || results.reading ->
                if (results.reading) {
                    EmptyState(Icons.Outlined.History, "Looking for conversations…", "$computer hasn't read them all yet.", Modifier.padding(padding))
                }
            results.answers!!.query.isBlank() -> EmptyState(
                Icons.Outlined.History,
                if (within == null) "No conversations yet" else "No conversations in ${projects.first { it.id == within }.name.ifBlank { "this project" }} yet",
                "Conversations with your agents appear here once they have started.",
                Modifier.padding(padding),
            )
            else -> EmptyState(
                Icons.Outlined.History,
                "No conversations match “${results.answers!!.query.trim()}”",
                "Searched ${if (within == null) "the projects open on $computer" else "this project"}.",
                Modifier.padding(padding),
            )
        }
    }
}

/** One written to this recently may still be running elsewhere, as the desktop's Resume conversation says. */
private const val RECENT_MS = 2 * 60 * 1_000L

/** The most characters looked for: a phrase, not a pasted page. */
private const val MAX_QUERY = 200

private val ChosenSaver: Saver<SavedConversation?, String> = Saver(
    save = { chosen -> chosen?.let { Json.encodeToString(SavedConversation.serializer(), it) }.orEmpty() },
    restore = { text -> text.ifEmpty { null }?.let { Json.decodeFromString(SavedConversation.serializer(), it) } },
)

@Composable
private fun Conversations(
    results: HistoryResults,
    showProject: Boolean,
    padding: PaddingValues,
    onMore: () -> Unit,
    onAgain: () -> Unit,
    explain: (Exception) -> String,
    onChoose: (SavedConversation) -> Unit,
) {
    val now = rememberNow()
    // Another question's answers start at the top; the same one's stay where they were read to, as on coming back.
    val list = rememberSaveable(results.answers, saver = LazyListState.Saver) { LazyListState() }
    // Within a screen of the end, the next are asked for.
    val latestMore by rememberUpdatedState(onMore)
    LaunchedEffect(list, results.conversations.size, results.reading, results.searching) {
        snapshotFlow { list.layoutInfo.run { (visibleItemsInfo.lastOrNull()?.index ?: 0) >= totalItemsCount - AHEAD } }
            .collect { near -> if (near) latestMore() }
    }
    LazyColumn(
        state = list,
        contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + 16.dp),
        modifier = Modifier.fillMaxSize().consumeWindowInsets(padding).imePadding(),
    ) {
        results.failure?.takeUnless { results.failedMore }?.let { failure ->
            item(key = "failure", contentType = "failure") { HistoryProblem(explain(failure), onAgain) }
        }
        items(results.conversations, key = { it.id }, contentType = { "conversation" }) { conversation ->
            ConversationRow(conversation, showProject, now, onChoose)
        }
        if (results.more && !results.reading) {
            item(key = "more", contentType = "more") {
                val failure = results.failure?.takeIf { results.failedMore }
                if (failure != null) {
                    HistoryProblem(explain(failure), onAgain)
                } else {
                    Box(Modifier.fillMaxWidth().heightIn(min = 56.dp), Alignment.Center) {
                        if (results.searching) CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                    }
                }
            }
        }
    }
}

/** How many rows from the end the next page is asked for. */
private const val AHEAD = 8

/** What a conversation is called: by its title, or for one with none by its provider. */
private fun titleOf(conversation: SavedConversation): String =
    conversation.title.ifBlank { "Untitled ${conversation.providerLabel} conversation" }

/**
 * A conversation: its title, where it ran and when, and what was said where
 * the search found it, or last.
 */
@Composable
private fun ConversationRow(conversation: SavedConversation, showProject: Boolean, now: Long, onChoose: (SavedConversation) -> Unit) {
    val title = titleOf(conversation)
    val project = conversation.project.takeIf { showProject && it.isNotBlank() }
    // One that is open opens there; whether it could go on without that is for when it has stopped.
    val cant = conversation.unavailable.takeIf { conversation.session == null }
    val said = conversation.passage ?: conversation.lastReply ?: conversation.lastPrompt?.takeIf { it != conversation.title }
    val spoken = listOfNotNull(
        title,
        conversation.providerLabel,
        project,
        conversation.worktree?.let { "worktree $it" },
        "open".takeIf { conversation.session != null },
        spokenAge(conversation.updatedAt, now),
        said,
        cant,
    )
    Row(
        Modifier
            .fillMaxWidth()
            .clickable(onClickLabel = if (conversation.session != null) "Open" else "Show") { onChoose(conversation) }
            .clearAndSetSemantics { contentDescription = spoken.joinToString(", ") }
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 10.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Box(Modifier.size(24.dp), Alignment.Center) {
            if (hasProviderMark(conversation.provider)) {
                ProviderMark(conversation.provider, 18.dp)
            } else {
                Icon(DesktopMark.Chat, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    title,
                    style = MaterialTheme.typography.bodyLarge,
                    color = if (cant == null) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                relativeAge(conversation.updatedAt, now)?.let {
                    Text(it, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.padding(top = 4.dp))
                }
            }
            if (project != null || conversation.worktree != null || conversation.session != null || cant != null) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (conversation.session != null) {
                        Text("Open", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary)
                    } else if (cant != null) {
                        Text("Can't resume", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.error)
                    }
                    project?.let {
                        Text(
                            it,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                    }
                    conversation.worktree?.let { WorktreeChip(it) }
                }
            }
            said?.let {
                Text(
                    it,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

/**
 * Where a conversation left off, and a message to go on with. One that is
 * open on the computer but stopped is reopened where it is instead, and one
 * that can't go on says why.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SavedConversationSheet(
    vm: MainViewModel,
    conversation: SavedConversation,
    computer: String,
    link: Link,
    /** Whether the computer lists a session, so that it can be opened. */
    running: (session: String) -> Boolean,
    onOpen: (session: String) -> Unit,
    onDismiss: () -> Unit,
) {
    val now = rememberNow()
    val goingOn by vm.goingOn.collectAsStateWithLifecycle()
    val going = goingOn?.takeIf { it.conversation == conversation.id }
    val busy = going?.busy == true
    val message = remember(conversation.id) { vm.resumeMessages.open(conversation.id) }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { message.keep() }
    val dictating = rememberDictating(message, { message.input }) { message.input = it }
    val opened = { session: String ->
        dictating.stop()
        vm.resumeMessages.opened(conversation.id, session)
        vm.wentOn()
        onOpen(session)
    }
    val latestOpened by rememberUpdatedState(opened)
    val latestBusy by rememberUpdatedState(busy)
    LaunchedEffect(going?.session) { going?.session?.let { latestOpened(it) } }
    val focus = LocalFocusManager.current
    val dismiss = {
        if (!latestBusy) {
            dictating.stop()
            vm.resumeMessages.close()
            vm.wentOn()
            onDismiss()
        }
    }
    ModalBottomSheet(
        onDismissRequest = dismiss,
        // While it starts the sheet stays, to say how it went.
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true, confirmValueChange = { it != SheetValue.Hidden || !latestBusy }),
        contentWindowInsets = { WindowInsets.safeDrawing.only(WindowInsetsSides.Top) },
    ) {
        Column(
            Modifier
                .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
                .clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth)
                .padding(bottom = 16.dp),
        ) {
            // The message and its button stay in view below what was said.
            Column(
                Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()).padding(horizontal = 16.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                Text(titleOf(conversation), style = MaterialTheme.typography.titleLarge, modifier = Modifier.semantics { heading() })
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (hasProviderMark(conversation.provider)) ProviderMark(conversation.provider, 16.dp)
                    Text(
                        listOfNotNull(
                            conversation.providerLabel,
                            conversation.project.ifBlank { null },
                            relativeAge(conversation.updatedAt, now),
                            conversation.messages.takeIf { it > 0 }?.let { if (it == 1) "1 message" else "$it messages" },
                        ).joinToString(" · "),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                }
                conversation.worktree?.let { WorktreeChip(it) }
                conversation.passage?.let { Said("Found in", it) }
                conversation.lastPrompt?.let { Said("Asked", it) }
                conversation.lastReply?.let { Said("Replied", it) }
            }
            Spacer(Modifier.padding(top = 12.dp))
            // Opened since it was chosen, here or on the computer, whatever the answer was.
            val open = conversation.session?.takeIf(running)
            if (open == null) going?.error?.let { SheetProblem(it) }
            val cant = when {
                conversation.unavailable != null -> conversation.unavailable
                !link.startWork -> if (link.startWorkWithheld) pairAgainToStartWork(computer) else "Resume it on $computer."
                else -> null
            }
            if ((open != null || cant != null || conversation.session != null) && !busy) WrittenBefore(message)
            when {
                open != null -> GoOnButton("Open", "Opening…", busy, enabled = true) { opened(open) }
                cant != null -> SheetNote(cant)
                conversation.session != null -> {
                    SheetNote("It's open on $computer, but its agent has stopped.")
                    GoOnButton("Resume", "Resuming…", busy, enabled = link.live) { vm.reopen(conversation) }
                }
                else -> {
                    if (now - conversation.updatedAt < RECENT_MS) {
                        SheetNote("Active moments ago. It may still be running in another window or terminal.")
                    }
                    val tooLong = promptProblem(message.text) != null
                    DictationStatus(dictating)
                    Spacer(Modifier.height(8.dp))
                    MessageField(
                        value = message.input,
                        onValueChange = { message.input = it },
                        placeholder = "What should it do next?",
                        dictating = dictating,
                        readOnly = !message.restored,
                        enabled = !busy,
                        isError = tooLong,
                        minLines = 2,
                        keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp),
                    )
                    if (tooLong) Note("This message is too long to send from the phone.", error = true)
                    GoOnButton("Resume", "Resuming…", busy, enabled = link.live && message.text.isNotBlank() && !tooLong) {
                        dictating.stop()
                        focus.clearFocus()
                        message.keep()
                        vm.goOn(conversation, message.text)
                    }
                }
            }
        }
    }
}

/** The message written to resume a conversation that can't be resumed with it now, to take elsewhere or let go. */
@Composable
private fun WrittenBefore(message: ResumeMessage) {
    if (message.text.isBlank()) return
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(1500)
            copied = false
        }
    }
    Column(Modifier.padding(horizontal = 16.dp)) {
        Text(
            if (message.mayBeSent) "Your message, which may have been sent" else "Your message, not sent",
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.primary,
        )
        Text(
            message.text,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.heightIn(max = 160.dp).verticalScroll(rememberScrollState()),
        )
        Row {
            TextButton(onClick = {
                scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("Message", message.text)))
                    copied = true
                }
            }) { Text(if (copied) "Copied" else "Copy") }
            TextButton(onClick = { message.input = TextFieldValue() }) { Text("Discard") }
        }
    }
}

/** What was said last, or where the search found it, under [by]. */
@Composable
private fun Said(by: String, text: String) {
    Column(Modifier.padding(top = 8.dp)) {
        Text(by, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary)
        Text(text, style = MaterialTheme.typography.bodyMedium)
    }
}

@Composable
internal fun GoOnButton(label: String, busyLabel: String, busy: Boolean, enabled: Boolean, onClick: () -> Unit) {
    Button(onClick = onClick, enabled = enabled && !busy, modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp).padding(top = 12.dp).heightIn(min = 48.dp)) {
        if (busy) {
            CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp, color = LocalContentColor.current)
            Spacer(Modifier.width(12.dp))
        }
        Text(if (busy) busyLabel else label)
    }
}

/** What the sheet can't offer here, and where to go on instead. */
@Composable
internal fun SheetNote(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(horizontal = 16.dp),
    )
}

/** Why the last search failed, above what the one before found, or the next page did, below what was read. */
@Composable
private fun HistoryProblem(message: String, onAgain: () -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
        shape = MaterialTheme.shapes.medium,
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 8.dp),
    ) {
        Row(Modifier.padding(start = 12.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(message, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f).padding(vertical = 8.dp).semantics { liveRegion = LiveRegionMode.Polite })
            TextButton(onClick = onAgain) { Text("Try again", color = LocalContentColor.current) }
        }
    }
}
