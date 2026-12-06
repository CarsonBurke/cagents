package dev.cagents.mobile.android.ui

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.AttachFile
import androidx.compose.material.icons.outlined.ChecklistRtl
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Schedule
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SmallFloatingActionButton
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.SendMode
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch
import kotlin.time.TimeMark

/** How far from the newest item still counts as at the end. */
private const val END_SLOP_PX = 48
private val STOP_ARM_DELAY = 1500.milliseconds

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ConversationScreen(
    vm: MainViewModel,
    session: String,
    snackbar: SnackbarHostState,
    /** Null while the list shows beside the conversation, which needs no way back to it. */
    onBack: (() -> Unit)?,
    onSettings: () -> Unit,
) {
    // Watched for as long as this screen is on the back stack: across
    // configuration changes, not just while composed.
    val watch = viewModel(key = "watch/$session") { ConversationWatch(vm, session) }
    // Kept before Android may end the app in the background.
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { watch.keep() }
    // Only what this screen shows, so the session list and other
    // conversations changing don't recompose it.
    val view by remember(session) {
        combine(vm.remote, vm.settings) { remote, settings -> ConversationView.of(remote, settings, session) }
            .distinctUntilChanged()
    }.collectAsStateWithLifecycle(remember(session) { ConversationView.of(vm.remote.value, vm.settings.value, session) })
    val conversation = view.conversation
    val lifecycleState by LocalLifecycleOwner.current.lifecycle.currentStateFlow.collectAsStateWithLifecycle()
    val visible = lifecycleState == Lifecycle.State.RESUMED
    val checkpoint = conversation?.readCheckpoint
    val previouslyDisplayed = remember(session, visible) {
        vm.remote.value.conversations[session]?.readCheckpoint
    }
    // A back-stack watch can stay open while Settings covers this route.
    // Get a fresh checkpoint from the same watch before reporting a read.
    LaunchedEffect(session, visible, previouslyDisplayed) {
        if (visible && previouslyDisplayed != null) vm.refreshConversationForRead(session)
    }
    LaunchedEffect(session, visible, checkpoint) {
        if (visible && checkpoint != null && checkpoint != previouslyDisplayed &&
            view.connection == ConnectionState.Connected
        ) {
            vm.readConversation(session, checkpoint)
        }
    }

    val state = conversation?.state ?: ConversationState()
    val title = state.title ?: view.listedTitle ?: "Conversation"
    // Whether the transcript keeps to the newest item as items arrive. Only
    // the person scrolling changes it, and sending a message turns it back on.
    var follow by rememberSaveable(session) { mutableStateOf(true) }
    // What it shows is current, and an answer, message or stop reaches the
    // computer: not while the connection is gone, or since it came back but
    // before the conversation was sent afresh.
    val live = view.live && conversation?.stale == false
    // How much of the screen's top the title, banner and plan strip take,
    // which a decision sheet stays below.
    val density = LocalDensity.current
    var topBar by remember { mutableStateOf(Dp.Unspecified) }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            Column(Modifier.onSizeChanged { topBar = with(density) { it.height.toDp() } }) {
                TopAppBar(
                    navigationIcon = {
                        onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                    },
                    title = {
                        Column {
                            Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            if (conversation?.loaded == true) {
                                Row(verticalAlignment = Alignment.CenterVertically) {
                                    CompositionLocalProvider(LocalLive provides live) {
                                        ActivityMark(state.activity, state.exited, Modifier.size(14.dp))
                                    }
                                    Spacer(Modifier.width(6.dp))
                                    Text(
                                        listOfNotNull(
                                            activityLabel(state.activity, state.exited),
                                            view.providerLabel,
                                            state.model,
                                        ).joinToString(" · "),
                                        style = MaterialTheme.typography.labelMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                        }
                    },
                )
                ConnectionBanner(
                    connection = view.connection,
                    hasData = conversation?.loaded == true,
                    live = live,
                    lastHeard = view.lastHeard,
                    computer = view.computer,
                    onRetry = vm::retryNow,
                    onSettings = onSettings,
                    onReviewHostKey = vm::reviewHostKey,
                )
                if (conversation?.loaded == true) PlanStrip(state)
            }
        },
        bottomBar = {
            Column(Modifier.imePadding().navigationBarsPadding()) {
                if (conversation != null) {
                    // An ended conversation has nothing to update the computer for.
                    val caps = if (conversation.ended == null && !state.exited) view.capabilities else view.capabilities.withoutHints()
                    BottomPanel(vm, session, conversation, view.directory, live, caps, watch, { topBar }) { follow = true }
                }
            }
        },
    ) { padding ->
        Box(Modifier.fillMaxSize().padding(padding)) {
            when {
                conversation == null || (!conversation.loaded && conversation.ended == null) ->
                    Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
                else -> Transcript(
                    vm, session, conversation,
                    if (conversation.ended == null && !state.exited) view.capabilities else view.capabilities.none(),
                    follow,
                ) { follow = it }
            }
        }
    }
}

/**
 * What a conversation's screen shows of the remote state. Its conversation
 * is the controller's own, which stays the same object until it changes.
 */
internal data class ConversationView(
    val conversation: Conversation?,
    val listedTitle: String?,
    val providerLabel: String?,
    /** Where the session works, which a command runs in unless its request names another. */
    val directory: String?,
    val connection: ConnectionState,
    val capabilities: Capabilities,
    val live: Boolean,
    val lastHeard: TimeMark?,
) {
    val computer: String get() = capabilities.computer

    companion object {
        fun of(remote: RemoteState, settings: ConnectionSettings, session: String): ConversationView {
            val listed = remote.sessions?.firstOrNull { it.id == session }
            return ConversationView(
                remote.conversations[session], listed?.let(::sessionTitle), listed?.providerLabel, listed?.directory,
                remote.connection, Capabilities.of(remote, settings), remote.live, remote.lastHeard,
            )
        }
    }
}

/**
 * What the computer's cagents can do for this screen, by feature, and which
 * features it answered without, so a control can say to update [computer]
 * instead of failing. A later feature is another [Feature], not another
 * parameter down the screen.
 */
@Immutable
internal data class Capabilities(
    private val served: Set<Feature> = emptySet(),
    private val missing: Set<Feature> = emptySet(),
    val computer: String = "",
) {
    /** Whether the computer serves [feature]. */
    fun can(feature: Feature): Boolean = feature in served

    /** The computer to update for [feature], when it answered without it; else null. */
    fun updateFor(feature: Feature): String? = computer.takeIf { feature in missing }

    /** Serves nothing and says nothing, as for a conversation that has ended. */
    fun none(): Capabilities = Capabilities(computer = computer)

    /** Serves what it does, without saying what an update would add. */
    fun withoutHints(): Capabilities = copy(missing = emptySet())

    companion object {
        fun of(remote: RemoteState, settings: ConnectionSettings): Capabilities = Capabilities(
            served = Feature.entries.filterTo(mutableSetOf(), remote::supports),
            missing = Feature.entries.filterTo(mutableSetOf(), remote::lacks),
            computer = computerName(settings.name, remote.welcome?.host, settings.host),
        )
    }
}

/**
 * Follows one conversation from when its screen opens until it leaves the
 * back stack, and holds what the person is writing to it. That draft is
 * kept on the phone, so it is there again after leaving the conversation or
 * Android ending the app.
 */
private class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text
    var image by mutableStateOf<ImageAttachment?>(null)
    var sending by mutableStateOf(false)
        private set

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** For the computer it was opened on, even if the phone is set up for another meanwhile. */
    private val keeper = DraftKeeper(vm.drafts, vm.settings.value.computer, session, viewModelScope)

    init {
        vm.openConversation(session)
        // Sent from a screen of this conversation gone since: no longer a draft here either.
        viewModelScope.launch {
            keeper.deliveries.collect { sent -> if (Draft(text, image) == sent) cleared() }
        }
        viewModelScope.launch {
            val kept = keeper.restore()
            if (text.isEmpty()) input = TextFieldValue(kept.text, TextRange(kept.text.length))
            if (image == null) image = kept.image
            restored = true
            snapshotFlow { Draft(text, image) }.collect(keeper::edited)
        }
    }

    /** Sends the draft as [text]; [done] says whether the computer took it. */
    fun send(text: String, mode: SendMode, done: (Boolean) -> Unit) {
        val draft = Draft(this.text, image)
        sending = true
        vm.send(session, text, mode, draft.image) { delivered ->
            sending = false
            if (delivered) {
                // Also once this screen has gone: the draft kept as it went is forgotten.
                keeper.delivered(draft)
                if (this.text == draft.text) input = TextFieldValue()
                if (image === draft.image) image = null
                // Now, so neither an earlier pause's write nor one due lingers as the draft.
                keep()
            }
            done(delivered)
        }
    }

    private fun cleared() {
        input = TextFieldValue()
        image = null
        keep()
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(Draft(text, image))

    override fun onCleared() {
        keep()
        vm.closeConversation(session)
    }
}

@Composable
private fun Transcript(
    vm: MainViewModel,
    session: String,
    conversation: Conversation,
    caps: Capabilities,
    follow: Boolean,
    onFollow: (Boolean) -> Unit,
) {
    // Newest at the bottom: a reversed list, so text streaming into the newest
    // item grows upwards from the composer.
    val listState = rememberLazyListState()
    val scope = rememberCoroutineScope()
    val details = caps.can(Feature.ConversationDetails)
    val updateOn = caps.updateFor(Feature.ConversationDetails)
    var detail by remember(session) { mutableStateOf<TranscriptDetail?>(null) }
    detail?.takeIf { details }?.let { selected ->
        key(selected) { TranscriptDetailDialog(vm, session, selected) { detail = null } }
    }
    LaunchedEffect(details) { if (!details) detail = null }
    val reversed = remember(conversation.items) { conversation.items.asReversed() }
    val atEnd by remember {
        derivedStateOf { listState.firstVisibleItemIndex == 0 && listState.firstVisibleItemScrollOffset <= END_SLOP_PX }
    }

    // A lazy list keeps the item it shows in place when another is inserted
    // before it, so a new newest item would otherwise slide in out of view.
    // Asked for in the same frame, before layout, so it never shows the gap.
    val newest = conversation.items.lastOrNull()?.id
    val seenNewest = remember { arrayOf(newest) }
    SideEffect {
        if (newest != seenNewest[0]) {
            seenNewest[0] = newest
            if (follow) listState.requestScrollToItem(0)
        }
    }
    // Only scrolling decides whether to follow: leaving the end stops it, and
    // where a scroll comes to rest decides. Read on rest, not per frame, since a
    // fling's last frame can reach the end and stop in the same snapshot.
    LaunchedEffect(listState) {
        launch {
            snapshotFlow { listState.isScrollInProgress && !atEnd }
                .filter { it }
                .collect { onFollow(false) }
        }
        snapshotFlow { listState.isScrollInProgress }
            .drop(1)
            .filter { !it }
            .collect { onFollow(atEnd) }
    }

    Box(Modifier.fillMaxSize()) {
        LazyColumn(
            state = listState,
            reverseLayout = true,
            contentPadding = PaddingValues(vertical = 8.dp),
            modifier = Modifier.fillMaxSize(),
        ) {
            items(reversed, key = { it.id }, contentType = { it.body::class }) { item ->
                // Only the newest item of a working turn may still be arriving.
                val streaming = conversation.state.busy && item.id == newest
                TranscriptItem(
                    item, if (details) ({ detail = it }) else null, streaming,
                    updateOn = updateOn,
                )
            }
            val state = conversation.state
            if (state.hasEarlier || state.loadingEarlier) {
                item(key = "earlier") {
                    Box(Modifier.fillMaxWidth().padding(12.dp), Alignment.Center) {
                        if (state.loadingEarlier) {
                            CircularProgressIndicator(Modifier.size(24.dp))
                        } else {
                            TextButton(onClick = { vm.loadEarlier(session) }) { Text("Load earlier messages") }
                        }
                    }
                }
            }
            if (conversation.items.isEmpty() && !state.hasEarlier) {
                item(key = "empty") {
                    Text(
                        "Nothing here yet.",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.fillMaxWidth().padding(32.dp),
                    )
                }
            }
        }
        AnimatedVisibility(
            visible = !atEnd,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier.align(Alignment.BottomEnd).padding(16.dp),
        ) {
            SmallFloatingActionButton(
                onClick = {
                    onFollow(true)
                    scope.launch { listState.animateScrollToItem(0) }
                },
            ) {
                Icon(Icons.Outlined.KeyboardArrowDown, "Jump to latest")
            }
        }
    }
}

/** The plan, one line until opened. */
@Composable
private fun PlanStrip(state: ConversationState) {
    val plan = state.plan
    val running = state.subagents.count { !it.waiting && it.status == dev.cagents.mobile.protocol.ToolStatus.Running }
    if (plan.isEmpty() && running == 0) return
    var open by rememberSaveable { mutableStateOf(false) }
    Surface(color = MaterialTheme.colorScheme.surfaceContainer, modifier = Modifier.fillMaxWidth()) {
        Column(
            Modifier
                .clickable(enabled = plan.isNotEmpty()) { open = !open }
                .padding(horizontal = 16.dp, vertical = 8.dp)
                .animateContentSize(),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Outlined.ChecklistRtl, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                Spacer(Modifier.width(8.dp))
                val done = plan.count { it.status == PlanStatus.Done }
                val current = plan.firstOrNull { it.status == PlanStatus.Active } ?: plan.firstOrNull { it.status == PlanStatus.Pending }
                Text(
                    buildList {
                        if (plan.isNotEmpty()) add("$done of ${plan.size}" + (current?.let { " · ${it.text}" } ?: ""))
                        if (running > 0) add(if (running == 1) "1 agent running" else "$running agents running")
                    }.joinToString(" · "),
                    style = MaterialTheme.typography.labelMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            if (open) {
                plan.forEach { step ->
                    Text(
                        (if (step.status == PlanStatus.Done) "✓  " else if (step.status == PlanStatus.Active) "▸  " else "○  ") + step.text,
                        style = MaterialTheme.typography.bodySmall,
                        color = if (step.status == PlanStatus.Done) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.onSurface,
                        modifier = Modifier.padding(start = 24.dp, top = 4.dp),
                    )
                }
            }
        }
    }
}

/**
 * What waits for the person, what is queued, and the composer. While the
 * agent waits on a decision, the decision takes the composer's place until
 * the person chooses to reply instead.
 */
@Composable
private fun BottomPanel(
    vm: MainViewModel,
    session: String,
    conversation: Conversation,
    directory: String?,
    connected: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    above: () -> Dp,
    onSent: () -> Unit,
) {
    val state = conversation.state
    val decisions = rememberDecisionSheetState(session)
    val requests = state.requests
    // Answered or withdrawn: the next decision opens as a sheet again.
    LaunchedEffect(requests.isEmpty()) { if (requests.isEmpty()) decisions.replying = false }
    val blocked = state.readOnly ?: when {
        conversation.ended != null -> "This conversation can't be followed right now."
        state.exited -> "This conversation has ended."
        else -> null
    }
    val deciding = requests.isNotEmpty() && blocked == null && !decisions.replying

    Surface(tonalElevation = if (deciding) 0.dp else 2.dp) {
        Column {
            conversation.ended?.let { message ->
                Notice(message, action = "Try again") { vm.rewatch(session) }
            }
            state.error?.let { Notice(it, error = true) }

            if (deciding) {
                DecisionSheet(
                    requests = requests,
                    state = decisions,
                    directory = directory,
                    features = DecisionFeatures.of(caps),
                    enabled = connected,
                    onAnswer = { request, action, answers, note, done -> vm.answer(session, request, action, answers, note, done) },
                    onReply = { decisions.replying = true },
                    // Only for a request that can't be answered here: otherwise deciding is how the wait ends.
                    onStop = { vm.interrupt(session); Unit }.takeIf { state.busy && connected },
                    above = above,
                )
                return@Column
            }
            if (requests.isNotEmpty() && blocked == null) DecisionReminder(requests, decisions)

            if (state.queued.isNotEmpty()) {
                Column(Modifier.padding(horizontal = 16.dp, vertical = 6.dp)) {
                    state.queued.forEach { queued ->
                        Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.padding(vertical = 2.dp)) {
                            Icon(Icons.Outlined.Schedule, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                            Spacer(Modifier.width(8.dp))
                            Text(
                                queued.text,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
            }

            if (blocked != null) {
                Text(
                    blocked,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.fillMaxWidth().padding(16.dp),
                )
            } else {
                Composer(vm, session, state, connected, caps, watch, waiting = requests.isNotEmpty(), onSent)
            }
        }
    }
}

@Composable
private fun Notice(text: String, error: Boolean = false, action: String? = null, onAction: () -> Unit = {}) {
    Surface(
        color = if (error) MaterialTheme.colorScheme.errorContainer else MaterialTheme.colorScheme.secondaryContainer,
        contentColor = if (error) MaterialTheme.colorScheme.onErrorContainer else MaterialTheme.colorScheme.onSecondaryContainer,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
    ) {
        Row(Modifier.padding(start = 14.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(text, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f).padding(vertical = 8.dp))
            action?.let { TextButton(onClick = onAction) { Text(it) } }
        }
    }
}

/**
 * Writes to the conversation. While a turn runs, a message either steers it
 * or waits in the queue for it to end, and the stop button interrupts it.
 */
@Composable
private fun Composer(
    vm: MainViewModel,
    session: String,
    state: ConversationState,
    connected: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    /** Whether the agent waits on a decision, which a stop wouldn't end. */
    waiting: Boolean,
    onSent: () -> Unit,
) {
    var mode by rememberSaveable(session) { mutableStateOf(SendMode.Steer) }
    var preparing by remember { mutableStateOf(false) }
    var imageError by remember { mutableStateOf<String?>(null) }
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) {
            preparing = true
            imageError = null
            scope.launch {
                try {
                    watch.image = prepareImage(context, uri)
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    imageError = "Couldn’t prepare this image. Try a smaller photo."
                } finally {
                    preparing = false
                }
            }
        }
    }
    val text = watch.text
    val image = watch.image
    val sending = watch.sending
    // Stop takes Send's place once the text clears; a second tap meant for
    // Send mustn't interrupt the turn it just steered.
    var stopArmed by remember { mutableStateOf(true) }
    var lastSend by remember { mutableIntStateOf(0) }
    LaunchedEffect(lastSend) {
        if (lastSend == 0) return@LaunchedEffect
        stopArmed = false
        delay(STOP_ARM_DELAY)
        stopArmed = true
    }
    val busy = state.busy
    val hasDraft = text.isNotBlank() || image != null
    val canAttach = caps.can(Feature.ConversationDetails) && state.canAttachImage
    val photosOn = caps.updateFor(Feature.ConversationDetails)
    val canSend = connected && hasDraft && !sending && !preparing && watch.restored && (state.ready || busy)
        && (image == null || canAttach)

    Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
        image?.let {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    it.name, modifier = Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodySmall,
                )
                IconButton(onClick = { watch.image = null }, enabled = !sending && !preparing) {
                    Icon(Icons.Outlined.Close, "Remove image")
                }
            }
        }
        imageError?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        if (image != null && !canAttach && connected) {
            Text(
                "This conversation can’t take a photo now. Remove it to send.",
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                style = MaterialTheme.typography.bodySmall,
            )
        }
        AnimatedVisibility(visible = busy && hasDraft) {
            SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth().padding(bottom = 8.dp)) {
                listOf(SendMode.Steer to "Steer now", SendMode.Queue to "After this turn").forEachIndexed { index, (value, label) ->
                    SegmentedButton(
                        selected = mode == value,
                        onClick = { mode = value },
                        shape = SegmentedButtonDefaults.itemShape(index, 2),
                    ) { Text(label) }
                }
            }
        }
        Row(verticalAlignment = Alignment.Bottom) {
            if (photosOn != null) {
                // Where the photo button would be, say what would bring it.
                IconButton(onClick = { vm.tell(photoHint(photosOn)) }) {
                    Icon(
                        Icons.Outlined.AttachFile, "Attach image, needs a newer cagents on $photosOn",
                        tint = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                    )
                }
            } else if (canAttach) {
                if (preparing) {
                    CircularProgressIndicator(Modifier.padding(12.dp).size(20.dp), strokeWidth = 2.dp)
                } else {
                    IconButton(
                        onClick = { picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly)) },
                        enabled = connected && !sending,
                    ) { Icon(Icons.Outlined.AttachFile, if (image == null) "Attach image" else "Replace image") }
                }
            }
            OutlinedTextField(
                value = watch.input,
                onValueChange = { watch.input = it },
                readOnly = !watch.restored,
                placeholder = {
                    Text(
                        when {
                            !connected -> "Waiting for the connection…"
                            waiting -> "Reply without deciding"
                            busy -> "Steer or queue a message"
                            !state.ready -> "Starting…"
                            else -> "Message"
                        },
                    )
                },
                maxLines = 6,
                shape = RoundedCornerShape(24.dp),
                modifier = Modifier.weight(1f),
            )
            Spacer(Modifier.width(8.dp))
            if (busy && !hasDraft && !waiting) {
                FilledTonalIconButton(
                    onClick = { vm.interrupt(session) },
                    enabled = connected && stopArmed,
                    colors = IconButtonDefaults.filledTonalIconButtonColors(
                        containerColor = MaterialTheme.colorScheme.errorContainer,
                        contentColor = MaterialTheme.colorScheme.onErrorContainer,
                    ),
                    modifier = Modifier.size(52.dp),
                ) { Icon(Icons.Outlined.Stop, "Stop the turn") }
            } else {
                FilledIconButton(
                    onClick = {
                        stopArmed = false
                        lastSend++
                        watch.send(text.trim(), if (busy) mode else SendMode.Send) { delivered ->
                            if (delivered) {
                                onSent()
                                // Count the delay from when the text cleared and Stop appeared.
                                lastSend++
                            }
                        }
                    },
                    enabled = canSend,
                    modifier = Modifier.size(52.dp),
                ) { Icon(Icons.AutoMirrored.Outlined.Send, if (busy && mode == SendMode.Queue) "Queue" else "Send") }
            }
        }
    }
}
