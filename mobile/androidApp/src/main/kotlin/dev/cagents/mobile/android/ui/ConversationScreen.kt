package dev.cagents.mobile.android.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Schedule
import androidx.compose.material3.AlertDialog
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
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.SettledRequest
import dev.cagents.mobile.client.TimelineMemo
import dev.cagents.mobile.client.WorkShown
import dev.cagents.mobile.client.TimelineRow
import dev.cagents.mobile.client.allowPicturesHint
import dev.cagents.mobile.client.firstMessage
import dev.cagents.mobile.client.leavesBehind
import dev.cagents.mobile.client.pictureHint
import dev.cagents.mobile.client.queueTitle
import dev.cagents.mobile.client.sendNowCaption
import dev.cagents.mobile.client.sendQueueNowLabel
import dev.cagents.mobile.client.transcriptRows
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.MAX_UPLOAD_IMAGES
import dev.cagents.mobile.protocol.SessionLimit
import kotlin.time.TimeMark
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.first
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
    onUsage: () -> Unit,
    /** Set when it shows as a tab of its channel, whose bar and tab name it. */
    inChannel: InChannel? = null,
) {
    // Watched for as long as this screen is on the back stack: across
    // configuration changes, not just while composed.
    val watch = viewModel(key = "watch/${vm.id}/$session") { ConversationWatch(vm, session) }
    // Kept before Android may end the app in the background.
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { watch.keep() }
    // Only what this screen shows, so the session list and other
    // conversations changing don't recompose it.
    val view by remember(vm, session) {
        combine(vm.remote, vm.name) { remote, computer -> ConversationView.of(remote, computer, session) }
            .distinctUntilChanged()
    }.collectAsStateWithLifecycle(remember(vm, session) { ConversationView.of(vm.remote.value, vm.name.value, session) })
    val conversation = view.conversation
    val among = whereItRuns(vm, view)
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
    // What ends while it is watched is read too, though the checkpoint is
    // from before it: a fresh one is asked for, which covers it.
    val covered = remember(session, visible, checkpoint) { view.outcomes }
    LaunchedEffect(session, visible, checkpoint, view.outcomes, view.connection) {
        if (visible && checkpoint != null && view.connection == ConnectionState.Connected && !covered.containsAll(view.outcomes)) {
            vm.refreshConversationForRead(session)
        }
    }

    val state = conversation?.state ?: ConversationState()
    val title = state.title ?: view.listedName?.text ?: "Chat"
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
                // In a channel, the channel's bar names the tab showing.
                if (inChannel == null) {
                    SessionBar(
                        heading = if (conversation?.loaded == true) SessionHeading.of(view, state, worktree = null, catalog = conversation.catalog) else null,
                        fallbackTitle = title,
                        onBack = onBack,
                        live = live,
                        plan = if (conversation?.loaded == true) state.plan else emptyList(),
                        place = listOfNotNull(among?.let { "on $it" }),
                    )
                }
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
                    BottomPanel(
                        vm, session, conversation, view.directory, view.provider, view.leadingRequest, live, visible, caps, watch, snackbar, above,
                        limited = { LimitNoticeBar(vm, watch.limitWaits, view, title, live, onUsage) },
                    ) {
                        follow = true
                    }
                }
            }
        },
    ) { padding ->
        ComposerSheets(vm, session, view, live, watch)
        // Put here by the person from another app's share sheet. Until the
        // computer has said it takes only one photo, it isn't held to that.
        val given by vm.sharedGiven.collectAsStateWithLifecycle()
        val context = LocalContext.current
        val room = if (view.capabilities.updateFor(Feature.MultipleImages) == null) MAX_UPLOAD_IMAGES else photoLimit(view.capabilities)
        LaunchedEffect(watch, given) { watch.addShared(context, room) }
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

/** What the message box of a conversation opens: photos, files and settings, and its models. */
@Composable
internal fun ComposerSheets(vm: MainViewModel, session: String, view: ConversationView, live: Boolean, watch: ConversationWatch) {
    val conversation = view.conversation
    // The sheet closes when the conversation can no longer be changed. It
    // outlives a rotation or theme change, and goes with the screen's watch.
    val changeable = conversation?.loaded == true && conversation.ended == null && conversation.state.run { !exited && readOnly == null }
    LaunchedEffect(changeable) { if (!changeable) watch.sheet = null }
    val photoLimit = photoLimit(view.capabilities)
    val photos = rememberPhotoSources(watch.attached, photoLimit, vm::tell, onAdded = watch::focusField)
    val chooseFiles = rememberFilePicker(watch.attached, photoLimit, vm::tell, onAdded = watch::focusField)
    if (conversation == null || !changeable) return
    when (watch.sheet) {
        ChatSheet.Add -> ComposerSheet(vm, session, conversation, view.capabilities, live, watch, photos, photoLimit, chooseFiles)
        ChatSheet.Model -> ChatModelSheet(vm, session, conversation, live) { watch.sheet = null }
        null -> Unit
    }
}

/**
 * How a conversation shows as a tab of its channel: [above] is how much of
 * the screen the channel's bar takes, and [shown] whether it is the tab
 * showing rather than one beside it, as while swiping between them.
 */
@Immutable
class InChannel(val above: () -> Dp, val shown: Boolean)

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
    /** When what is shown of the conversation dates from, once it isn't [live]. */
    val lastHeard: TimeMark?,
    /** The request the lists name for the session, which the decision sheet opens on. */
    val leadingRequest: String? = null,
    /** What it asked to save or schedule, which its conversation doesn't show and the computer decides. */
    val savedRequest: String? = null,
    /** The provider, as the bridge names it, for its mark. */
    val provider: String? = null,
    /** The usage limit that stopped its agent. */
    val limit: SessionLimit? = null,
    /** Whether this phone can't have it go on until it is paired again. */
    val startWorkWithheld: Boolean = false,
    /** The name of the project it is in, if any. */
    val project: String? = null,
    /** The notices, by ID, that say how its turns ended and that nobody has read. */
    val outcomes: Set<String> = emptySet(),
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
        fun of(remote: RemoteState, computer: String, session: String): ConversationView {
            val listed = remote.sessions?.firstOrNull { it.id == session }
            return ConversationView(
                remote.conversations[session], listed?.let(::sessionName), listed?.providerLabel, listed?.directory,
                remote.connection, Capabilities.of(remote, computer), remote.live,
                remote.conversations[session]?.staleSince ?: remote.lastHeard,
                leadingRequest = listed?.request?.id,
                savedRequest = listed?.savedRequest,
                provider = listed?.provider,
                limit = listed?.limit,
                startWorkWithheld = remote.withholds(Feature.StartWork),
                project = listed?.project,
                outcomes = remote.notices.filter { it.session == session && !it.asks }.mapTo(HashSet()) { it.id },
            )
        }
    }
}

/** How many photos one message takes on a computer with [caps]: several where it can send them together. */
internal fun photoLimit(caps: Capabilities): Int = if (caps.can(Feature.MultipleImages)) MAX_UPLOAD_IMAGES else 1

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
    private val withheld: Set<Feature> = emptySet(),
) {
    /** Whether the computer serves [feature]. */
    fun can(feature: Feature): Boolean = feature in served

    /** The computer to update for [feature], when it answered without it; else null. */
    fun updateFor(feature: Feature): String? = computer.takeIf { feature in missing }

    /** The computer to allow this phone [feature] on, when it serves it to others; else null. */
    fun allowOn(feature: Feature): String? = computer.takeIf { feature in withheld }

    /** Serves nothing and says nothing, as for a conversation that has ended. */
    fun none(): Capabilities = Capabilities(computer = computer)

    /** Serves what it does, without saying what an update would add. */
    fun withoutHints(): Capabilities = copy(missing = emptySet(), withheld = emptySet())

    companion object {
        fun of(remote: RemoteState, computer: String): Capabilities = Capabilities(
            served = Feature.entries.filterTo(mutableSetOf(), remote::supports),
            // An update wouldn't add what this phone isn't allowed.
            missing = Feature.entries.filterTo(mutableSetOf()) { remote.lacks(it) && !remote.withholds(it) },
            computer = computer,
            withheld = Feature.entries.filterTo(mutableSetOf(), remote::withholds),
        )
    }
}

/**
 * The computer's name, for the title of a chat: where its project leaves
 * open whose it is, and while it asks for something, since where that would
 * be done is part of what is asked.
 */
@Composable
internal fun whereItRuns(vm: MainViewModel, view: ConversationView): String? {
    val among by vm.among.collectAsStateWithLifecycle()
    return when {
        view.conversation?.state?.requests?.isNotEmpty() == true -> among
        // Its project is known once the computer has listed it.
        view.listedName != null -> vm.tellingApart(view.project)
        else -> null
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
    var opened by remember(session) { mutableStateOf<OpenFigures?>(null) }
    val pictures = remember(vm, session) { ChatPictures(vm, session) { opened = it } }
    opened?.let { figures -> key(figures) { PictureViewer(figures, pictures) { opened = null } } }
    val noPictures = caps.updateFor(Feature.Pictures)?.let(::pictureHint) ?: caps.allowOn(Feature.Pictures)?.let(::allowPicturesHint)
    // What this phone answered stays beneath the item it was answered after,
    // once its request is gone: the computer keeps no record of the answer.
    val allSettled by vm.settled.collectAsStateWithLifecycle()
    val settled = remember(allSettled, session) { allSettled.filter { it.session == session } }
    val pending = remember(conversation.state.requests) { conversation.state.requests.mapTo(HashSet()) { it.id } }
    val memo = remember { TimelineMemo() }
    // Kept with the list's place, which counts the rows it holds open.
    val workShown = rememberSaveable(session, saver = listSaver({ it.opened }, { WorkShown(it) })) { WorkShown() }
    var chosen by rememberSaveable(session) { mutableStateOf(mapOf<String, Boolean>()) }
    val reversed = remember(conversation.items, conversation.state, settled, pending, chosen) {
        // Rows a regrouping left as they were stay the same objects, so only the changed ones redraw.
        memo.keep(
            workShown.timeline(
                transcriptRows(conversation.items, settled, pending, now = System.currentTimeMillis()),
                conversation.state,
                chosen,
                reading = !follow,
            ),
        ).asReversed()
    }
    // In the same frame as the computer's own copy of each, which takes its place.
    val sending = vm.outgoing.unshown(session, conversation).filterNot { it.draft.isEmpty }
    // The end of what is shown isn't the newest message where the computer
    // left newer ones out, so it is asked for those too.
    val hasLater by rememberUpdatedState(conversation.state.hasLater)
    var leftOut by rememberSaveable(session) { mutableStateOf(hasLater) }
    LaunchedEffect(session, hasLater) {
        if (conversation.state.leavesBehind(leftOut, follow)) vm.followLatest(session)
        leftOut = hasLater
    }
    val currentOnFollow by rememberUpdatedState(onFollow)
    val toNewest: () -> Unit = remember(vm, session, listState, scope) {
        {
            currentOnFollow(true)
            if (hasLater) vm.showLatest(session)
            scope.launch { listState.animateScrollToItem(0) }
        }
    }
    val atEnd by remember {
        derivedStateOf { listState.firstVisibleItemIndex == 0 && listState.firstVisibleItemScrollOffset <= END_SLOP_PX }
    }
    // The list grows from its end, so what opens beneath a line would push it out of view: the line stays under the
    // finger instead, asked for in the frame its rows change.
    val held = remember(session) { arrayOfNulls<Pair<String, Int>>(1) }
    val onWorked: (TimelineRow.Worked) -> Unit = remember(session, listState, scope) {
        { row ->
            held[0] = listState.layoutInfo.visibleItemsInfo.firstOrNull { it.key == row.key }?.let { row.key to it.offset }
            chosen = chosen + (row.key to !row.open)
        }
    }
    SideEffect {
        held[0]?.let { (key, offset) ->
            held[0] = null
            val index = reversed.indexOfFirst { it.key == key }
            if (index >= 0) {
                listState.requestScrollToItem(sending.size + index, -offset)
                // The end may have left the view, or come into it, without the person scrolling.
                scope.launch {
                    withFrameNanos { }
                    withFrameNanos { }
                    currentOnFollow(atEnd)
                }
            }
        }
    }
    val agents = remember(conversation.state.subagents) { conversation.state.subagents.associate { it.id to it.description } }
    val rowContext = remember(details, updateOn, conversation.streamingTextId, toNewest, onWorked, pictures, noPictures, agents) {
        TimelineContext(
            if (details) ({ detail = it }) else null, updateOn, conversation.streamingTextId, toNewest, onWorked,
            pictures.takeIf { noPictures == null }, noPictures, agents,
        )
    }

    // A lazy list keeps the item it shows in place when another is inserted
    // before it, so a new newest item would otherwise slide in out of view.
    // Asked for in the same frame, before layout, so it never shows the gap.
    val newest = sending.lastOrNull()?.key ?: reversed.firstOrNull()?.key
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

    // Marked once the chat's start is out of view: one that fits the view shows that there is no more, and the
    // mark would push its messages down.
    val start = conversation.firstMessage?.id
    var startPassed by rememberSaveable(session, start) { mutableStateOf(false) }
    LaunchedEffect(listState, start) {
        if (start != null) {
            // The list still has the layout of whatever it held before.
            withFrameNanos { }
            snapshotFlow { listState.canScrollForward }.first { it }
            startPassed = true
        }
    }

    Box(Modifier.fillMaxSize()) {
        LazyColumn(
            state = listState,
            reverseLayout = true,
            contentPadding = PaddingValues(vertical = 8.dp),
            modifier = Modifier.fillMaxSize(),
        ) {
            sending.asReversed().forEach { message ->
                item(key = message.key) { SendingMessage(message, onCancel = { vm.stopSending(session) }) }
            }
            items(reversed, key = { it.key }, contentType = { row ->
                when (row) {
                    is TimelineRow.Prose -> row.item.body::class
                    else -> row::class
                }
            }) { row -> TimelineRowView(row, rowContext) }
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
            if (start != null && startPassed) {
                item(key = "beginning") {
                    Text(
                        "Beginning of chat",
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        textAlign = TextAlign.Center,
                        modifier = Modifier.fillMaxWidth().padding(12.dp),
                    )
                }
            }
            if (conversation.items.isEmpty() && !state.hasEarlier && sending.isEmpty()) {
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
            SmallFloatingActionButton(onClick = toNewest) {
                Icon(Icons.Outlined.KeyboardArrowDown, "Jump to latest")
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
    provider: String?,
    /** The request the Projects and Attention lists name for it. */
    leadingRequest: String?,
    connected: Boolean,
    /** Whether the person sees it, rather than a tab beside it. */
    visible: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    snackbar: SnackbarHostState,
    above: () -> Dp,
    /** What it waits for once it ran out of usage. */
    limited: @Composable () -> Unit,
    onSent: () -> Unit,
) {
    val state = conversation.state
    // It opens on the request the lists name, which the person tapped the
    // row for, and keeps what it opened on in front: a request that comes
    // later and leads doesn't take its place under the person's finger.
    val decisions = rememberDecisionSheetState(session, request = leadingRequest)
    val requests = state.requests
    val blocked = whyClosed(conversation, watch)
    val deciding = requests.isNotEmpty() && blocked == null && !decisions.replying
    decisions.onLeft = { vm.leftAnswers.leave(session, it, boxShows = visible && blocked == null && !deciding) }
    // Not of what is stale: what it lacks may only not have come back yet.
    if (conversation.loaded && !conversation.stale) LaunchedEffect(requests) { decisions.keepOnly(requests) }
    LaunchedEffect(requests.map { it.id }, leadingRequest) {
        decisions.keepInFront(requests, leadingRequest)
    }
    // Answered or withdrawn: the next decision opens as a sheet again.
    LaunchedEffect(requests.isEmpty()) { if (requests.isEmpty()) decisions.replying = false }
    LaunchedEffect(watch.showDraft) {
        if (watch.showDraft) {
            decisions.replying = requests.isNotEmpty()
            watch.showDraft = false
        }
    }

    // On the chat's own ground: the message box is what stands out.
    Surface {
        Column {
            conversation.ended?.let { message ->
                Notice(message, action = "Try again") { vm.rewatch(session) }
            }

            if (deciding) {
                DecisionSheet(
                    requests = requests,
                    state = decisions,
                    directory = directory,
                    features = DecisionFeatures.of(caps),
                    enabled = connected,
                    onAnswer = answering(vm, conversation, directory),
                    onReply = { decisions.replying = true },
                    // Only for a request that can't be answered here: otherwise deciding is how the wait ends.
                    onStop = { vm.interrupt(session); Unit }.takeIf { state.busy && connected },
                    snackbar = snackbar,
                    above = above,
                )
                return@Column
            }
            Column(Modifier.clearOfSides()) {
                if (requests.isNotEmpty() && blocked == null) DecisionReminder(requests, decisions)
                WritingPanel(vm, session, conversation, provider, connected, visible, caps, watch, blocked, limited, onSent)
            }
        }
    }
}

/** Why [conversation] takes no message now, or null when it does. */
@Composable
private fun whyClosed(conversation: Conversation, watch: ConversationWatch): String? {
    val waiting by watch.limitWaits.state.collectAsStateWithLifecycle()
    val state = conversation.state
    return state.readOnly ?: when {
        conversation.ended != null -> "This chat can't be followed right now."
        // A chat waits for usage without its agent, which the computer starts again.
        state.exited && waiting.wait != null -> "Its agent has stopped."
        state.exited -> "This chat has ended."
        else -> null
    }
}

/** The message box of [conversation], beneath what is known of the messages before; or why it is [blocked]. */
@Composable
internal fun WritingPanel(
    vm: MainViewModel,
    session: String,
    conversation: Conversation,
    provider: String?,
    connected: Boolean,
    visible: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    blocked: String? = whyClosed(conversation, watch),
    limited: @Composable () -> Unit,
    onSent: () -> Unit,
) {
    val state = conversation.state
    // Also for one that has ended: it may be why, and may go on by itself.
    if (state.readOnly == null) limited()

    if (blocked == null) {
        UnconfirmedNotice(vm, session, watch, connected, visible)
        LeftAnswerNotice(vm, session)
    }
    SendAgainDialog(vm, watch, connected && blocked == null, onSent)

    if (state.queued.isNotEmpty()) QueuedMessages(vm, session, state, caps, connected)

    if (blocked != null) {
        Text(
            blocked,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.fillMaxWidth().padding(16.dp),
        )
    } else {
        Composer(vm, session, conversation, connected, caps, provider, watch, waiting = state.requests.isNotEmpty(), onSent)
    }
}

/**
 * How a decision sheet answers one of [conversation]'s requests: on the
 * computer, and kept for its transcript once the computer took it.
 */
internal fun answering(vm: MainViewModel, conversation: Conversation, directory: String?): DecisionAnswer =
    { request, action, answers, note, done ->
        val settled = conversation.state.requests.firstOrNull { it.id == request }?.let { pending ->
            val choice = pending.actions.firstOrNull { it.id == action } ?: return@let null
            SettledRequest.of(
                conversation.session, Decision(pending, directory), choice, answers, note,
                after = conversation.items.lastOrNull()?.id,
                at = System.currentTimeMillis(),
            )
        }
        vm.answer(conversation.session, request, action, answers, note, settled, done)
    }

/**
 * Messages the agent hasn't read: those it already has, and those waiting
 * for the turn to end, or for the person if none runs. Where the provider
 * can, a waiting one can be taken back, and all the waiting ones sent now.
 */
@Composable
private fun QueuedMessages(vm: MainViewModel, session: String, state: ConversationState, caps: Capabilities, connected: Boolean) {
    val controls = state.controls?.takeIf { caps.can(Feature.QueueControl) }
    val muted = MaterialTheme.colorScheme.onSurfaceVariant
    // Already with the agent, so they can't be taken back: it reads them at its next step.
    val withAgent = state.queued.count { it.withAgent }
    val waiting = state.queued.size - withAgent
    Column(Modifier.padding(start = 16.dp, end = 4.dp, top = 4.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.heightIn(min = 40.dp)) {
            Text(
                queueTitle(waiting, withAgent, state.busy),
                style = MaterialTheme.typography.labelMedium,
                color = muted,
                modifier = Modifier.weight(1f),
            )
            // The computer says when Send now can be asked for: into the turn, or a queue held after a stop.
            if (controls?.sendQueuedNow == true) {
                TextButton(onClick = { vm.sendQueuedNow(session) }, enabled = connected) {
                    Text(sendQueueNowLabel(waiting, withAgent))
                }
            }
        }
        sendNowCaption(state.sendNow)?.let {
            Text(it, style = MaterialTheme.typography.bodySmall, color = muted, modifier = Modifier.padding(bottom = 4.dp))
        }
        state.queued.forEach { queued ->
            val said = (listOf(queued.text) + queued.files).filter(String::isNotBlank).joinToString(" · ")
            Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.heightIn(min = 40.dp)) {
                if (queued.withAgent) {
                    val taken = "With the agent, which reads it at its next step; it can't be taken back"
                    Icon(Icons.AutoMirrored.Outlined.Send, taken, Modifier.size(14.dp), tint = muted)
                } else {
                    Icon(Icons.Outlined.Schedule, null, Modifier.size(14.dp), tint = muted)
                }
                Spacer(Modifier.width(8.dp))
                Text(
                    said,
                    style = MaterialTheme.typography.bodySmall,
                    color = muted,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                if (controls?.removeQueued == true && !queued.withAgent) {
                    IconButton(onClick = { vm.removeQueued(session, queued.id) }, enabled = connected) {
                        Icon(Icons.Outlined.Close, "Remove “${said.take(40)}” from the queue", Modifier.size(18.dp))
                    }
                }
            }
        }
    }
}

/** Says of the draft below that it wasn't sent, or may have been, until it is sent again or the person knows. */
@Composable
private fun UnconfirmedNotice(vm: MainViewModel, session: String, watch: ConversationWatch, connected: Boolean, visible: Boolean) {
    DisposableEffect(vm, session, visible) {
        if (visible) vm.unconfirmed.noteIn = session
        onDispose { if (vm.unconfirmed.noteIn == session) vm.unconfirmed.noteIn = null }
    }
    val left by vm.unconfirmed.left.collectAsStateWithLifecycle()
    val unconfirmed = left.firstOrNull { it.message.session == session } ?: return
    val holds by produceState(false, unconfirmed.message, watch.text, watch.attached.images, watch.attached.files) { value = watch.holds(unconfirmed.message) }
    if (!holds) return
    val asking = unconfirmed.askable && connected && vm.remote.value.supports(Feature.MessageKeys)
    // Read out by itself, as it alone says so.
    Box(Modifier.semantics { liveRegion = LiveRegionMode.Polite }) {
        Notice(
            when {
                asking -> "Checking whether this message was sent…"
                unconfirmed.maybeSent -> "This message may have been sent. Check the chat before sending it again."
                else -> "This message wasn’t sent. It is ready to send again."
            },
            action = "OK".takeUnless { asking },
        ) { vm.unconfirmed.dismiss(unconfirmed.message.key) }
    }
}

/** Offers what was typed towards a question that is gone, which the message box had no room for: it has a message of its own. */
@Composable
private fun LeftAnswerNotice(vm: MainViewModel, session: String) {
    val waiting by vm.leftAnswers.waiting.collectAsStateWithLifecycle()
    val left = waiting[vm.now(session)] ?: return
    Box(Modifier.semantics { liveRegion = LiveRegionMode.Polite }) {
        Notice(leftAnswerNote(left.inDoubt, LeftPlace.Beside), action = "Add to message") { vm.leftAnswers.bringBack(session) }
    }
}

/**
 * Asks whether to send a message that may have been sent already, for as
 * long as nobody can say: the computer's answer can still come and settle it.
 */
@Composable
private fun SendAgainDialog(vm: MainViewModel, watch: ConversationWatch, enabled: Boolean, onSent: () -> Unit) {
    val doubt = watch.doubt ?: return
    val left by vm.unconfirmed.left.collectAsStateWithLifecycle()
    if (left.none { it.message.key == doubt.key && it.maybeSent }) {
        LaunchedEffect(doubt) { watch.dontSendAgain() }
        return
    }
    AlertDialog(
        onDismissRequest = watch::dontSendAgain,
        title = { Text("Send it again?") },
        text = { Text("This message may have been sent already. Check the chat first: if it is there, your agent would get it twice.") },
        confirmButton = {
            TextButton(
                onClick = {
                    watch.sendAgain()
                    onSent()
                },
                enabled = enabled,
            ) { Text("Send again") }
        },
        dismissButton = { TextButton(onClick = watch::dontSendAgain) { Text("Don’t send") } },
    )
}

@Composable
internal fun Notice(text: String, error: Boolean = false, action: String? = null, onAction: () -> Unit = {}) {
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
