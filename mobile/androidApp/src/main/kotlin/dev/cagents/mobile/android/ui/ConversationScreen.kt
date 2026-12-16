package dev.cagents.mobile.android.ui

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
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.ChecklistRtl
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Schedule
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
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
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.compose.ui.platform.LocalContext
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
import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.SettledRequest
import dev.cagents.mobile.client.TranscriptRow
import dev.cagents.mobile.client.transcriptRows
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.sendNowCaption
import dev.cagents.mobile.client.sendQueueNowLabel
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.SendMode
import kotlin.time.TimeMark
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.launch

/** How far from the newest item still counts as at the end. */
private const val END_SLOP_PX = 48

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ConversationScreen(
    vm: MainViewModel,
    session: String,
    snackbar: SnackbarHostState,
    /** Null while the list shows beside the conversation, which needs no way back to it. */
    onBack: (() -> Unit)?,
    onSettings: () -> Unit,
    /** Set when it shows as a tab of its channel, whose bar and tab name it. */
    inChannel: InChannel? = null,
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
    // A tab beside the one showing, as while swiping between them, isn't read.
    val visible = lifecycleState == Lifecycle.State.RESUMED && inChannel?.shown != false
    // Seeing it, not having it open beside the one shown, answers its notification.
    LaunchedEffect(session, visible) { if (visible) vm.sawSession(session) }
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
    val title = state.title ?: view.listedName?.text ?: "Conversation"
    val providerLabel = view.providerBeside(state.title)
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
        // One host for the channel's snackbar: the tab showing.
        snackbarHost = { if (inChannel?.shown != false) SnackbarHost(snackbar) },
        topBar = {
            Column(Modifier.onSizeChanged { topBar = with(density) { it.height.toDp() } }) {
                if (inChannel != null) {
                    if (conversation?.loaded == true) {
                        ConversationStatus(
                            title = inChannel.title?.let { state.title ?: it },
                            state = state,
                            providerLabel = view.providerLabel,
                            worktree = inChannel.worktree,
                            live = live,
                            onSettings = { watch.sheet = SheetFrom.Settings }.takeIf {
                                conversation.ended == null && !state.exited && state.readOnly == null &&
                                    view.capabilities.can(Feature.ChatSettings)
                            },
                        )
                    }
                } else TopAppBar(
                    navigationIcon = {
                        onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                    },
                    actions = {
                        val open = conversation?.loaded == true && conversation.ended == null && !state.exited && state.readOnly == null
                        if (open && view.capabilities.can(Feature.ChatSettings)) {
                            IconButton(onClick = { watch.sheet = SheetFrom.Settings }) {
                                Icon(Icons.Outlined.Tune, "Conversation settings")
                            }
                        }
                    },
                    title = {
                        Column {
                            Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            if (conversation?.loaded == true) {
                                Row(verticalAlignment = Alignment.CenterVertically) {
                                    if (asksPermission(state.exited, state.requests)) {
                                        // The desktop's shield, as its sidebar marks a permission it waits for.
                                        Icon(DesktopMark.Permission, null, Modifier.size(14.dp), tint = LocalStatusColors.current.attention)
                                    } else {
                                        CompositionLocalProvider(LocalLive provides live) {
                                            ActivityMark(state.activity, state.exited, Modifier.size(14.dp))
                                        }
                                    }
                                    Spacer(Modifier.width(6.dp))
                                    Text(
                                        listOfNotNull(
                                            conversationStatus(state.activity, state.exited, state.requests),
                                            providerLabel,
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
            // Only the bottom: the panel's tint reaches the window's sides, and
            // its content keeps clear of them itself.
            Column(Modifier.imePadding().windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom))) {
                if (conversation != null) {
                    // An ended conversation has nothing to update the computer for.
                    val caps = if (conversation.ended == null && !state.exited) view.capabilities else view.capabilities.withoutHints()
                    // Measured from the screen's top: in a channel, its bar and tabs are above this one.
                    val above = { topBar + (inChannel?.above?.invoke() ?: 0.dp) }
                    BottomPanel(vm, session, conversation, view.directory, view.leadingRequest, live, caps, watch, above) {
                        follow = true
                    }
                }
            }
        },
    ) { padding ->
        // The sheet closes when the conversation can no longer be changed. It
        // outlives a rotation or theme change, and goes with the screen's watch.
        val changeable = conversation?.loaded == true && conversation.ended == null && !state.exited && state.readOnly == null
        LaunchedEffect(changeable) { if (!changeable) watch.sheet = null }
        val context = LocalContext.current
        val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
            if (uri != null) watch.attach(context, uri)
        }
        val from = watch.sheet
        if (from != null && changeable) {
            ComposerSheet(vm, session, conversation, view.capabilities, live, watch, from) {
                picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
            }
        }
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
 * How a conversation shows as a tab of its channel: [above] is how much of
 * the screen the channel's bar and tabs take, [shown] whether it is the tab
 * showing rather than one beside it, as while swiping between them,
 * [title] its whole name, which its tab may cut short, unless the bar
 * names it already, and [worktree] where
 * it works when that isn't where its channel does.
 */
@Immutable
class InChannel(val above: () -> Dp, val shown: Boolean, val title: String?, val worktree: String?)

/**
 * A conversation's header beneath its channel's tabs: its whole name, what
 * it is doing, its provider and model, and its settings when they can change.
 */
@Composable
private fun ConversationStatus(
    title: String?,
    state: ConversationState,
    providerLabel: String?,
    worktree: String?,
    live: Boolean,
    onSettings: (() -> Unit)?,
) {
    PaneHeader(
        title,
        mark = {
            if (asksPermission(state.exited, state.requests)) {
                Icon(DesktopMark.Permission, null, Modifier.size(14.dp), tint = LocalStatusColors.current.attention)
            } else {
                CompositionLocalProvider(LocalLive provides live) {
                    ActivityMark(state.activity, state.exited, Modifier.size(14.dp))
                }
            }
        },
        status = listOfNotNull(conversationStatus(state.activity, state.exited, state.requests), providerLabel, state.model).joinToString(" · "),
        worktree = worktree,
        action = onSettings?.let { open -> { IconButton(onClick = open) { Icon(Icons.Outlined.Tune, "Conversation settings") } } },
    )
}

/**
 * What a conversation's screen shows of the remote state. Its conversation
 * is the controller's own, which stays the same object until it changes.
 */
internal data class ConversationView(
    val conversation: Conversation?,
    val listedName: SessionName?,
    val providerLabel: String?,
    /** Where the session works, which a command runs in unless its request names another. */
    val directory: String?,
    val connection: ConnectionState,
    val capabilities: Capabilities,
    val live: Boolean,
    val lastHeard: TimeMark?,
    /** The request the lists name for the session, which the decision sheet opens on. */
    val leadingRequest: String? = null,
) {
    val computer: String get() = capabilities.computer

    /**
     * The provider for the header's status line, beneath a title that is the
     * conversation's own ([ownTitle]) or else the listed name, which may say
     * it already.
     */
    fun providerBeside(ownTitle: String?): String? =
        if (ownTitle == null && listedName != null) listedName.besideIt(providerLabel) else providerLabel

    companion object {
        fun of(remote: RemoteState, settings: ConnectionSettings, session: String): ConversationView {
            val listed = remote.sessions?.firstOrNull { it.id == session }
            return ConversationView(
                remote.conversations[session], listed?.let(::sessionName), listed?.providerLabel, listed?.directory,
                remote.connection, Capabilities.of(remote, settings), remote.live, remote.lastHeard,
                leadingRequest = listed?.request?.id,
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
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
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

    /** Where the conversation's sheet was opened from, while it is open. */
    var sheet by mutableStateOf<SheetFrom?>(null)

    /** Asks the composer's field for focus, as choosing "Commands" does; counts requests. */
    var focusRequests by mutableIntStateOf(0)
        private set

    fun focusField() {
        focusRequests++
    }

    /** A photo being made ready to send, and why the last one couldn't be. */
    var preparing by mutableStateOf(false)
        private set
    var imageError by mutableStateOf<String?>(null)
        private set

    /** Makes the photo at [uri] the draft's, scaled and encoded to send. */
    fun attach(context: android.content.Context, uri: android.net.Uri) {
        val app = context.applicationContext
        preparing = true
        imageError = null
        viewModelScope.launch {
            try {
                image = prepareImage(app, uri)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                imageError = "Couldn’t prepare this image. Try a smaller photo."
            } finally {
                preparing = false
            }
        }
    }

    /**
     * Sends the draft in [mode]; [done] says whether the computer took it.
     * The computer decides, as the desktop does, whether it runs a command.
     */
    fun send(mode: SendMode, done: (Boolean) -> Unit) {
        val draft = Draft(this.text, image)
        sending = true
        val sent = { delivered: Boolean ->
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
        vm.send(session, draft.text.trim(), mode, listOfNotNull(draft.image), sent)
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
    // What this phone answered stays beneath the item it was answered after,
    // once its request is gone: the computer keeps no record of the answer.
    val allSettled by vm.settled.collectAsStateWithLifecycle()
    val settled = remember(allSettled, session) { allSettled.filter { it.session == session } }
    val pending = remember(conversation.state.requests) { conversation.state.requests.mapTo(HashSet()) { it.id } }
    val reversed = remember(conversation.items, settled, pending) {
        transcriptRows(conversation.items, settled, pending, now = System.currentTimeMillis()).asReversed()
    }
    val atEnd by remember {
        derivedStateOf { listState.firstVisibleItemIndex == 0 && listState.firstVisibleItemScrollOffset <= END_SLOP_PX }
    }

    // A lazy list keeps the item it shows in place when another is inserted
    // before it, so a new newest item would otherwise slide in out of view.
    // Asked for in the same frame, before layout, so it never shows the gap.
    val newest = reversed.firstOrNull()?.key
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
            items(reversed, key = { it.key }, contentType = { row ->
                when (row) {
                    is TranscriptRow.Of -> row.item.body::class
                    is TranscriptRow.Settled -> TranscriptRow.Settled::class
                }
            }) { row ->
                when (row) {
                    is TranscriptRow.Of -> TranscriptItem(
                        row.item, if (details) ({ detail = it }) else null,
                        streaming = row.item.id == conversation.streamingTextId,
                        updateOn = updateOn,
                    )
                    is TranscriptRow.Settled -> SettledRequestRow(row.request)
                }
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
                .clearOfSides()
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
    /** The request the Projects and Attention lists name for it. */
    leadingRequest: String?,
    connected: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    above: () -> Dp,
    onSent: () -> Unit,
) {
    val state = conversation.state
    // It opens on the request the lists name, which the person tapped the
    // row for, and keeps what it opened on in front: a request that comes
    // later and leads doesn't take its place under the person's finger.
    val decisions = rememberDecisionSheetState(session, request = leadingRequest)
    val requests = state.requests
    LaunchedEffect(requests.map { it.id }, leadingRequest) {
        decisions.keepInFront(requests, leadingRequest)
    }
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
                    onAnswer = { request, action, answers, note, done ->
                        val settled = requests.firstOrNull { it.id == request }?.let { pending ->
                            val choice = pending.actions.firstOrNull { it.id == action } ?: return@let null
                            SettledRequest.of(
                                session, Decision(pending, directory), choice, answers, note,
                                after = conversation.items.lastOrNull()?.id,
                                at = System.currentTimeMillis(),
                            )
                        }
                        vm.answer(session, request, action, answers, note, settled, done)
                    },
                    onReply = { decisions.replying = true },
                    // Only for a request that can't be answered here: otherwise deciding is how the wait ends.
                    onStop = { vm.interrupt(session); Unit }.takeIf { state.busy && connected },
                    above = above,
                )
                return@Column
            }
            Column(Modifier.clearOfSides()) {
                if (requests.isNotEmpty() && blocked == null) DecisionReminder(requests, decisions)

                if (state.queued.isNotEmpty()) QueuedMessages(vm, session, state, caps, connected)

                if (blocked != null) {
                    Text(
                        blocked,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.fillMaxWidth().padding(16.dp),
                    )
                } else {
                    Composer(vm, session, conversation, connected, caps, watch, waiting = requests.isNotEmpty(), onSent)
                }
            }
        }
    }
}

/**
 * What waits for the running turn to end. Where the provider can, each
 * message can be taken back, and the whole queue handed to the turn now.
 */
@Composable
private fun QueuedMessages(vm: MainViewModel, session: String, state: ConversationState, caps: Capabilities, connected: Boolean) {
    val controls = state.controls?.takeIf { caps.can(Feature.QueueControl) }
    val muted = MaterialTheme.colorScheme.onSurfaceVariant
    // Sent into the turn already: the agent reads them at its next step.
    val withAgent = state.queued.count { it.withAgent }
    val waiting = state.queued.size - withAgent
    Column(Modifier.padding(start = 16.dp, end = 4.dp, top = 4.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.heightIn(min = 40.dp)) {
            Text(
                when {
                    waiting == 0 && withAgent == 1 -> "Sent, read at the agent's next step"
                    waiting == 0 -> "$withAgent sent, read at the agent's next step"
                    !state.busy -> "${state.queued.size} queued, waiting for you"
                    waiting == 1 -> "Queued for after this turn"
                    else -> "$waiting queued for after this turn"
                },
                style = MaterialTheme.typography.labelMedium,
                color = muted,
                modifier = Modifier.weight(1f),
            )
            // The computer says when Send now can be asked for: into the turn, or a queue held after a stop.
            if (controls?.sendQueuedNow == true) {
                TextButton(onClick = { vm.sendQueuedNow(session) }, enabled = connected) {
                    Text(sendQueueNowLabel(waiting))
                }
            }
        }
        sendNowCaption(state.sendNow)?.let {
            Text(it, style = MaterialTheme.typography.bodySmall, color = muted, modifier = Modifier.padding(bottom = 4.dp))
        }
        state.queued.forEach { queued ->
            Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.heightIn(min = 40.dp)) {
                if (queued.withAgent) {
                    Icon(Icons.AutoMirrored.Outlined.Send, "With the agent", Modifier.size(14.dp), tint = muted)
                } else {
                    Icon(Icons.Outlined.Schedule, null, Modifier.size(14.dp), tint = muted)
                }
                Spacer(Modifier.width(8.dp))
                Text(
                    queued.text,
                    style = MaterialTheme.typography.bodySmall,
                    color = muted,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                if (controls?.removeQueued == true && !queued.withAgent) {
                    IconButton(onClick = { vm.removeQueued(session, queued.id) }, enabled = connected) {
                        Icon(Icons.Outlined.Close, "Remove “${queued.text.take(40)}” from the queue", Modifier.size(18.dp))
                    }
                }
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
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 12.dp, vertical = 6.dp),
    ) {
        Row(Modifier.padding(start = 14.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(text, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f).padding(vertical = 8.dp))
            action?.let { TextButton(onClick = onAction) { Text(it) } }
        }
    }
}
