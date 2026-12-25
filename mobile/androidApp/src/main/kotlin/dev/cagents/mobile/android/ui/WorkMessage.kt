package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WorkItem
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first

/** Those of an item's [sessions] that a message can go to from its page: chats still there, in the order the page has them. */
internal fun messageable(sessions: List<Session>): List<Session> = sessions.filter { !it.exited && showsConversation(it) }

/**
 * What a message on [item] to [session] begins with, so that an agent with
 * several pieces of work among [all] knows which is meant; null for one with
 * only this.
 */
internal fun namesWork(item: WorkItem, session: String, all: List<WorkItem>): String? {
    if (all.none { it.id != item.id && session in it.sessions }) return null
    return (item.pullRequest?.let { "#${it.number}" } ?: item.branch ?: return null) + ": "
}

/**
 * Where a message about the work begins, in the message box's place: to the
 * agent on it, or to one of the [agents] chosen from a list. An agent that
 * waits for an answer is answered in its chat, where all it asks shows.
 */
@Composable
internal fun MessageBar(agents: List<Session>, enabled: Boolean, onAnswer: (Session) -> Unit, onStart: (() -> Unit)?, onMessage: (Session) -> Unit) {
    val only = agents.singleOrNull()
    val choose = { agent: Session -> if (agent.waiting) onAnswer(agent) else onMessage(agent) }
    var choosing by remember { mutableStateOf(false) }
    if (agents.isEmpty() && onStart == null) return
    Box(Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp).padding(top = 8.dp)) {
        Surface(
            onClick = { if (only != null) choose(only) else if (agents.isEmpty()) onStart?.invoke() else choosing = true },
            enabled = enabled,
            shape = CircleShape,
            color = MaterialTheme.colorScheme.surfaceContainerHighest,
            contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.fillMaxWidth().semantics { role = Role.Button },
        ) {
            Box(Modifier.heightIn(min = 48.dp).padding(horizontal = 18.dp, vertical = 8.dp), Alignment.CenterStart) {
                Text(
                    when {
                        only != null -> if (only.waiting) "Answer the agent" else "Message the agent"
                        agents.isEmpty() -> "Start a chat about this"
                        else -> "Message an agent"
                    },
                    style = MaterialTheme.typography.bodyLarge,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        DropdownMenu(expanded = choosing && agents.size > 1, onDismissRequest = { choosing = false }) {
            agents.forEach { agent ->
                DropdownMenuItem(
                    text = { Text(sessionName(agent).text.let { if (agent.waiting) "Answer $it" else it }) },
                    onClick = {
                        choosing = false
                        choose(agent)
                    },
                )
            }
        }
    }
}

/**
 * The message box of [session]'s chat over the page of what it works on. It
 * has the chat's own draft, and closes once the computer has the message;
 * one that can't be sent stays in it.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun MessageSheet(
    vm: MainViewModel,
    session: String,
    /** What a message that isn't begun yet begins with; see [namesWork]. */
    opening: String?,
    onOpenChat: () -> Unit,
    onUsage: () -> Unit,
    /** Where what the page says shows, such as why a message wasn't sent: over the sheet while it is open. */
    snackbar: SnackbarHostState,
    onClose: () -> Unit,
) {
    // Its own, and gone with the sheet, though the draft is the one any open screen of the chat has.
    val owner = remember(vm, session) {
        object : ViewModelStoreOwner {
            override val viewModelStore = ViewModelStore()
        }
    }
    val watch = viewModel(viewModelStoreOwner = owner, key = "watch") { ConversationWatch(vm, session) }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { watch.keep() }
    val view by remember(vm, session) {
        combine(vm.remote, vm.name) { remote, computer -> ConversationView.of(remote, computer, session) }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(remember(vm, session) { ConversationView.of(vm.remote.value, vm.name.value, session) })
    val conversation = view.conversation
    val live = view.live && conversation?.stale == false
    val name = view.listedName?.text ?: conversation?.state?.title ?: "Chat"

    DisposableEffect(owner) {
        onDispose {
            // Named but nothing said about it: that is no draft of the chat, however the sheet went.
            if (watch.text == opening) watch.input = TextFieldValue()
            owner.viewModelStore.clear()
        }
    }
    var sent by remember { mutableIntStateOf(0) }
    val latestName by rememberUpdatedState(name)
    val latestOnClose by rememberUpdatedState(onClose)
    LaunchedEffect(sent) {
        if (sent == 0) return@LaunchedEffect
        snapshotFlow { watch.sending }.first { !it }
        // Left there, it wasn't sent, or the person is asked about it first.
        if (watch.text.isNotBlank() || !watch.attached.isEmpty || watch.doubt != null) return@LaunchedEffect
        latestOnClose()
        vm.tell("Sent to $latestName")
    }
    // Ready to write in at once.
    LaunchedEffect(watch, conversation?.loaded) {
        if (conversation?.loaded != true) return@LaunchedEffect
        snapshotFlow { watch.restored }.first { it }
        if (opening != null && watch.text.isBlank() && !watch.sending) watch.input = TextFieldValue(opening, TextRange(opening.length))
        watch.focusField()
    }

    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(
        onDismissRequest = onClose,
        sheetState = sheet,
        contentWindowInsets = { WindowInsets.safeDrawing.only(WindowInsetsSides.Top) },
    ) {
        Column(
            Modifier
                .keepSheetInView(sheet)
                .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
                .clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth)
                .padding(bottom = 8.dp),
        ) {
            Text(
                name,
                style = MaterialTheme.typography.titleMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp).semantics { heading() },
            )
            if (conversation == null || (!conversation.loaded && conversation.ended == null)) {
                Box(Modifier.fillMaxWidth().padding(24.dp), Alignment.Center) { CircularProgressIndicator() }
            } else {
                // It asked something since: that is answered where all of it shows.
                if (conversation.state.requests.isNotEmpty()) {
                    Notice("It is waiting for your answer.", action = "Open chat") {
                        onClose()
                        onOpenChat()
                    }
                }
                WritingPanel(
                    vm, session, conversation, view.provider, live, visible = true, view.capabilities, watch,
                    limited = {
                        LimitNoticeBar(vm, watch.limitWaits, view, name, live) {
                            onClose()
                            onUsage()
                        }
                    },
                ) { sent++ }
            }
            SnackbarHost(snackbar)
        }
    }
    ComposerSheets(vm, session, view, live, watch)
}
