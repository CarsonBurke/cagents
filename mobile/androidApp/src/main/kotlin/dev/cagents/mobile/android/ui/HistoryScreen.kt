package dev.cagents.mobile.android.ui

import android.content.ClipData
import androidx.compose.foundation.clickable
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
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.History
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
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
import androidx.compose.runtime.key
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
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.historyHint
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.protocol.SavedConversation
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * The conversations the computers' providers keep, the newest first: one open
 * on its computer opens on its tab, and any other shows where it left off, to
 * go on with. They are searched with everything else, from Projects.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun HistoryScreen(
    app: AppViewModel,
    snackbar: SnackbarHostState,
    /** Null where the list it came from shows beside it. */
    onBack: (() -> Unit)?,
    /** Opens a session on its tab. */
    onOpen: (MainViewModel, session: String) -> Unit,
    /** Goes on to search them. */
    onSearch: () -> Unit,
    /** Shows what to know or change of a computer. */
    onComputer: (String) -> Unit,
) {
    val all = everyComputer(app)
    val wanted = HistoryQuery()
    val found = all.filter { it.link.history || !it.link.loaded }.map { on ->
        key(on.id) {
            val search = on.vm.history
            // Coming back to the screen, or to the computer, looks again: what it lists may have been gone on with.
            LaunchedEffect(search, on.link.live, on.link.history) { if (on.link.live && on.link.history) search.ask(wanted, again = true) }
            val results by search.results.collectAsStateWithLifecycle()
            FoundOn(on, search, results)
        }
    }
    val chats = remember(found.map { it.results }) { SavedChats.of(found.map { it.on.id to it.results }) }
    val several = all.sumOf { it.link.projects.orEmpty().size } > 1

    var chosen by rememberSaveable(stateSaver = SavedChat.Saver) { mutableStateOf<SavedChat?>(null) }
    val scope = rememberCoroutineScope()
    chosen?.let { kept ->
        val one = found.firstOrNull { it.on.id == kept.computer }
        if (one == null) {
            LaunchedEffect(kept) { chosen = null }
        } else {
            val agents by one.on.vm.agents.collectAsStateWithLifecycle()
            SavedConversationSheet(
                vm = one.on.vm,
                // As the last search has it: gone on with elsewhere meanwhile, it is open now.
                conversation = one.results.conversations.firstOrNull { it.id == kept.chat.id } ?: kept.chat,
                computer = one.on.name,
                link = one.on.link,
                running = { agents?.tree?.placeOf(it) != null },
                onOpen = {
                    chosen = null
                    onOpen(one.on.vm, it)
                },
                onDismiss = { chosen = null },
            )
        }
    }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            Column {
                TopAppBar(
                    navigationIcon = {
                        onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                    },
                    title = { Text("Resume chat", maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    actions = { IconButton(onClick = onSearch) { Icon(Icons.Outlined.Search, "Search chats") } },
                )
                ConnectionsBanner(all, onComputer, hasData = found.any { it.results.answers != null })
                // In a place of its own, so the list doesn't move as each search starts and ends.
                Box(Modifier.fillMaxWidth().clearOfSides().heightIn(min = 4.dp)) {
                    if (found.any { it.results.searching || it.results.reading }) LinearProgressIndicator(Modifier.fillMaxWidth())
                }
            }
        },
    ) { padding ->
        val asked = found.filter { it.on.link.live }
        when {
            chats.chats.isNotEmpty() || (all.size > 1 && found.any { (it.on.standing.away && it.on.link.connection != ConnectionState.Offline) || it.results.failure != null }) ->
                Conversations(found, chats, all, onComputer, place = { placeOf(it, all, several) }, padding) { picked ->
                    val vm = all.firstOrNull { it.id == picked.computer }?.vm
                    if (vm != null) scope.launch { vm.openFor(picked.chat)?.let { onOpen(vm, it) } ?: run { chosen = picked } }
                }
            asked.isEmpty() -> EmptyState(
                Icons.Outlined.History,
                "Not connected",
                "Your chats are listed once connected again.",
                Modifier.padding(padding),
            )
            asked.any { it.results.failure != null } -> asked.first { it.results.failure != null }.let { one ->
                EmptyState(
                    Icons.Outlined.History,
                    "No chats could be listed",
                    one.on.vm.explainHistory(one.results.failure!!),
                    Modifier.padding(padding),
                    action = { TextButton(onClick = one.search::again) { Text("Try again") } },
                )
            }
            // Until the computers have read everything, nothing found yet isn't nothing to find.
            asked.any { it.results.pending(wanted) } ->
                if (asked.any { it.results.reading }) {
                    EmptyState(Icons.Outlined.History, "Looking for chats…", "They haven't all been read yet.", Modifier.padding(padding))
                }
            else -> EmptyState(
                Icons.Outlined.History,
                "No chats yet",
                listOfNotNull("Chats with your agents appear here once they have started.", withoutHistory(all)).joinToString(" "),
                Modifier.padding(padding),
            )
        }
    }
}

/** What to update for the saved chats of every one of [all] to be found; null when they are. */
internal fun withoutHistory(all: List<OnComputer>): String? =
    all.filter { it.link.loaded && !it.link.history }.ifEmpty { null }?.let { old -> historyHint(old.joinToString(" and ") { it.name }) }

/** Where a saved chat ran, with [several] projects to tell it from, and on which computer, where another has a project of that name. */
@Composable
internal fun placeOf(saved: SavedChat, all: List<OnComputer>, several: Boolean): String? {
    val project = saved.chat.project.ifBlank { null }
    val computer = all.firstOrNull { it.id == saved.computer }?.let { on -> key(on.id) { on.vm.tellingApart(project) } }
    return listOfNotNull(project.takeIf { several }, computer).joinToString(" · ").ifEmpty { null }
}

/** One written to this recently may still be running elsewhere, as the desktop's Resume conversation says. */
private const val RECENT_MS = 2 * 60 * 1_000L

/** The most characters looked for: a phrase, not a pasted page. */
internal const val MAX_QUERY = 200

@Composable
private fun Conversations(
    found: List<FoundOn>,
    chats: SavedChats,
    all: List<OnComputer>,
    onComputer: (String) -> Unit,
    place: @Composable (SavedChat) -> String?,
    padding: PaddingValues,
    onChoose: (SavedChat) -> Unit,
) {
    val now = rememberNow()
    val list = rememberLazyListState()
    AskForMore(list, chats, found)
    LazyColumn(
        state = list,
        contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + 16.dp),
        modifier = Modifier.fillMaxSize().consumeWindowInsets(padding).imePadding(),
    ) {
        historyProblems(found.filter { !it.results.failedMore }, several = found.size > 1)
        items(chats.chats, key = { it.key }, contentType = { "conversation" }) { ConversationRow(it.chat, place(it), now) { _ -> onChoose(it) } }
        historyProblems(found.filter { it.results.failedMore }, several = found.size > 1)
        if (chats.waitsFor != null) moreConversations()
        withoutHistory(all)?.let { item(key = "outdated", contentType = "note") { FindNote(it) } }
        unreached(all, onComputer)
    }
}

/** Asks the computer [chats] waits for its next ones, once [list] shows within a screen of its end. */
@Composable
internal fun AskForMore(list: LazyListState, chats: SavedChats, found: List<FoundOn>) {
    val one = found.firstOrNull { it.on.id == chats.waitsFor }
    // Asked while an earlier answer is awaited, it would be dropped: it is asked again after that one.
    LaunchedEffect(list, chats, one?.search, one?.results?.searching, one?.results?.reading, one?.on?.link?.live) {
        val search = one?.takeIf { !it.results.searching }?.search ?: return@LaunchedEffect
        snapshotFlow { list.layoutInfo.run { (visibleItemsInfo.lastOrNull()?.index ?: 0) >= totalItemsCount - AHEAD } }
            .collect { near -> if (near) search.more() }
    }
}

/** The end of a list with more to come. */
internal fun LazyListScope.moreConversations() {
    item(key = "more", contentType = "more") {
        Box(Modifier.fillMaxWidth().heightIn(min = 56.dp), Alignment.Center) { CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp) }
    }
}

/** How many rows from the end the next page is asked for. */
private const val AHEAD = 8

/** What a conversation is called: by its title, or for one with none by its provider. */
private fun titleOf(conversation: SavedConversation): String =
    conversation.title.ifBlank { "Untitled ${conversation.providerLabel} chat" }

/**
 * A conversation: its title, where it ran and when, and what was said where
 * the search found it, or last.
 */
@Composable
internal fun ConversationRow(
    conversation: SavedConversation,
    /** Where it ran, where that tells it from others. */
    place: String?,
    now: Long,
    onChoose: (SavedConversation) -> Unit,
) {
    val title = titleOf(conversation)
    // One that is open opens there; whether it could go on without that is for when it has stopped.
    val cant = conversation.unavailable.takeIf { conversation.session == null }
    val said = conversation.passage ?: conversation.lastReply ?: conversation.lastPrompt?.takeIf { it != conversation.title }
    val spoken = listOfNotNull(
        title,
        conversation.providerLabel,
        place,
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
            if (place != null || conversation.worktree != null || conversation.session != null || cant != null) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (conversation.session != null) {
                        Text("Open", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary)
                    } else if (cant != null) {
                        Text("Can't resume", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.error)
                    }
                    place?.let {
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
internal fun SavedConversationSheet(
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
    // While it starts the sheet stays, to say how it went.
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true, confirmValueChange = { it != SheetValue.Hidden || !latestBusy })
    ModalBottomSheet(
        onDismissRequest = dismiss,
        sheetState = sheet,
        contentWindowInsets = { WindowInsets.safeDrawing.only(WindowInsetsSides.Top) },
    ) {
        Column(
            Modifier
                .keepSheetInView(sheet)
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
                            conversation.model,
                            conversation.project.ifBlank { null },
                            relativeAge(conversation.updatedAt, now),
                            conversation.messages.takeIf { it > 0 }?.let { if (it == 1) "1 message" else "$it messages" },
                        ).joinToString(" · "),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                }
                val worktree = conversation.worktree
                if (worktree != null) {
                    WorktreeChip(worktree)
                } else {
                    conversation.branch?.let {
                        Text("On branch $it", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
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
internal fun HistoryProblem(message: String, onAgain: () -> Unit) {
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
