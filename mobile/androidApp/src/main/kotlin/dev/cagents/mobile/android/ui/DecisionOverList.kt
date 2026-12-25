package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.exclude
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.zIndex
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged

/** The sheet's first line, naming the agent. */
private val NAME_ROOM = 56.dp

/**
 * The decisions [session] waits on, over the list that names it: the same
 * sheet its conversation shows, so a plan, a patch or a question whose
 * choices need explaining is read in full and answered without leaving the
 * list. It closes once nothing waits.
 */
@Composable
internal fun DecisionOverList(vm: MainViewModel, session: String, snackbar: SnackbarHostState, onOpen: () -> Unit, onClose: () -> Unit) {
    // Followed only while it shows, unless its conversation is open too.
    DisposableEffect(session) {
        vm.openConversation(session)
        onDispose { vm.closeConversation(session) }
    }
    val view by remember(session) {
        combine(vm.remote, vm.name) { remote, computer -> ConversationView.of(remote, computer, session) }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(remember(session) { ConversationView.of(vm.remote.value, vm.name.value, session) })
    val conversation = view.conversation?.takeIf { it.loaded }
    val among by vm.among.collectAsStateWithLifecycle()
    val decisions = rememberDecisionSheetState(session, request = view.leadingRequest)
    decisions.onLeft = { vm.leftAnswers.leave(session, it, boxShows = false) }
    val requests = conversation?.state?.requests.orEmpty()
    // Before it closes, which it does once nothing waits.
    if (conversation != null && !conversation.stale) LaunchedEffect(requests) { decisions.keepOnly(requests) }
    LaunchedEffect(requests.map { it.id }, view.leadingRequest) { decisions.keepInFront(requests, view.leadingRequest) }
    // Not on what is stale: it may take answers again since.
    val blocked = view.conversation?.ended != null ||
        conversation?.takeUnless { it.stale }?.state?.let { it.exited || it.readOnly != null } == true
    LaunchedEffect(conversation != null, conversation?.stale, requests.isEmpty(), blocked) {
        when {
            // Its conversation says why it can't be answered.
            blocked -> onOpen()
            // Answered here, or elsewhere meanwhile. What is stale may only not have come back yet.
            conversation != null && !conversation.stale && requests.isEmpty() -> onClose()
        }
    }

    // What the sheet can't take of the window: the status bar and, while the
    // keyboard doesn't cover it, the navigation bar the sheet ends above.
    val bars = with(LocalDensity.current) {
        (WindowInsets.statusBars.getTop(this) + WindowInsets.navigationBars.exclude(WindowInsets.ime).getBottom(this)).toDp()
    }
    Dialog(
        onDismissRequest = onClose,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
    ) {
        Box(Modifier.fillMaxSize(), Alignment.BottomCenter) {
            // The dimmed list: tapping it goes back to it, as Back does.
            Box(
                Modifier.fillMaxSize()
                    .clearAndSetSemantics {}
                    .clickable(remember { MutableInteractionSource() }, indication = null, onClick = onClose),
            )
            // Why an answer didn't go through, which the list's own would show
            // under this. At the top, it never covers what answers.
            SnackbarHost(snackbar, Modifier.align(Alignment.TopCenter).windowInsetsPadding(WindowInsets.statusBars).zIndex(1f))
            val bottom = Modifier.imePadding()
            if (conversation == null || requests.isEmpty()) {
                Surface(
                    color = MaterialTheme.colorScheme.surfaceContainerLow,
                    shape = RoundedCornerShape(topStart = 28.dp, topEnd = 28.dp),
                    modifier = bottom.fillMaxWidth(),
                ) {
                    Box(
                        Modifier.windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom)).heightIn(min = 160.dp),
                        Alignment.Center,
                    ) {
                        if (view.live) {
                            CircularProgressIndicator()
                        } else {
                            Text(
                                "Not connected. You can answer once the computer is back.",
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.padding(horizontal = 20.dp),
                            )
                        }
                    }
                }
                return@Box
            }
            DecisionSheet(
                requests = requests,
                state = decisions,
                directory = view.directory,
                features = DecisionFeatures.of(view.capabilities),
                enabled = view.live && !conversation.stale,
                onAnswer = answering(vm, conversation, view.directory),
                onReply = null,
                onStop = { vm.interrupt(session); Unit }.takeIf { conversation.state.busy && view.live },
                snackbar = snackbar,
                modifier = bottom,
                above = { bars + NAME_ROOM },
                leading = {
                    Row(
                        Modifier.fillMaxWidth().heightIn(min = NAME_ROOM).padding(start = 20.dp, end = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            listOfNotNull(conversation.state.title ?: view.listedName?.text ?: "Chat", among?.let { "on $it" }).joinToString(" · "),
                            style = MaterialTheme.typography.titleSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        TextButton(onClick = onOpen, modifier = Modifier.heightIn(min = 48.dp)) { Text("Open chat") }
                    }
                },
                trailing = { Box(Modifier.windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom))) },
            )
        }
    }
}
