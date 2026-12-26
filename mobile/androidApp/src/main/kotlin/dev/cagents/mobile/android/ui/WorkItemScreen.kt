package dev.cagents.mobile.android.ui

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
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
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.outlined.ArrowForward
import androidx.compose.material.icons.automirrored.outlined.NoteAdd
import androidx.compose.material.icons.automirrored.outlined.OpenInNew
import androidx.compose.material.icons.outlined.Block
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.DeleteOutline
import androidx.compose.material.icons.outlined.EditNote
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.HourglassEmpty
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.platform.UriHandler
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.compose.currentStateAsState
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.MergeQuestion
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.WorkFile
import dev.cagents.mobile.client.WorkReading
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.client.WorkSteps
import dev.cagents.mobile.client.allowToMerge
import dev.cagents.mobile.client.atWork
import dev.cagents.mobile.client.committedCount
import dev.cagents.mobile.client.everyFile
import dev.cagents.mobile.client.pairAgainToPublish
import dev.cagents.mobile.client.readWork
import dev.cagents.mobile.client.steps
import dev.cagents.mobile.client.takeStep
import dev.cagents.mobile.client.uncommittedCount
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ChangeKind
import dev.cagents.mobile.protocol.Check
import dev.cagents.mobile.protocol.CheckState
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.PullRequestPage
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WorkChanges
import dev.cagents.mobile.protocol.WorkCommit
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkNext
import dev.cagents.mobile.protocol.WorkPullRequest
import dev.cagents.mobile.protocol.WorkSize
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** What has been read of one item, kept while its page is on a back stack. */
internal class WorkItemModel(private val vm: MainViewModel, id: String) : ViewModel() {
    private data class Ask(val item: WorkItem, val number: Int)

    private val asks = MutableStateFlow<Ask?>(null)
    private val _reading = MutableStateFlow(WorkReading())
    val reading: StateFlow<WorkReading> = _reading.asStateFlow()

    /** The item as last listed: the page stays once it is merged and leaves the list. */
    var item: WorkItem? by mutableStateOf(null)
        private set

    /** The person asked for all of it anew. */
    private var refresh = false

    /** What the list said of the pull request and of the rest when each was last read. */
    private var pullRequestAs: WorkPullRequest? = null
    private var changesAs: WorkItem? = null

    private val _steps = MutableStateFlow(WorkSteps())
    val steps: StateFlow<WorkSteps> = _steps.asStateFlow()

    /** The step whose sheet is open. */
    var open: WorkStep? by mutableStateOf(null)

    /**
     * The sessions on it that finished, once the page has taken that as
     * read, and what each said last, where the computer sends that.
     */
    var news: Map<String, String?> by mutableStateOf(emptyMap())

    /** What the person has typed for a commit, kept while its sheet is closed or the computer is away. */
    internal var commitDraft by mutableStateOf(CommitDraft())

    /** As [commitDraft], for a pull request; null until something is changed. */
    internal var pullRequestDraft: PullRequestDraft? by mutableStateOf(null)

    /** Merging its pull request, which outlives this page. */
    val merge: PullRequestMerge = vm.merge(id)

    /** How it stands in the computer's steward queue. */
    internal val steward = WorkStewarding(id, viewModelScope, vm::stewarding, vm::stewardFailure, vm::tell)

    /** Whether the person went elsewhere since the page last showed, which an ended app forgets. */
    var left = false

    /** How many steps were tried: after each, its sheet shows the work as it is by then. */
    var tries by mutableIntStateOf(0)
        private set

    /** What to read the next steps of, counted so that each ask is another. */
    private val nextAsks = MutableStateFlow<Pair<String, Int>?>(null)

    init {
        viewModelScope.launch {
            nextAsks.filterNotNull().collect { (item) ->
                val next = try {
                    vm.workNext(item)
                } catch (e: CancellationException) {
                    throw e
                } catch (e: RequestFailed) {
                    WorkNext(blocked = e.message)
                } catch (_: Exception) {
                    // Read again once the computer is back.
                    return@collect
                }
                // A step under way reads them itself once it is done.
                _steps.update { if (it.taking == null) it.copy(next = next) else it }
            }
        }
        // Merged from here or elsewhere, the page says so too.
        viewModelScope.launch {
            merge.merged.drop(1).collect { if (_reading.value.pullRequest?.state != PullRequestState.Merged) refresh() }
        }
        // One at a time: an item its agent keeps changing is read again once
        // the read before has answered, rather than several beside each other.
        viewModelScope.launch {
            asks.filterNotNull().collect { (item) ->
                // Work on the computer asks nothing of GitHub, and coming back to the page nothing at all.
                val askGitHub = refresh || item.pullRequest != pullRequestAs
                refresh = false
                if (!askGitHub && item.apartFromGitHub() == changesAs) return@collect
                readWork(item, _reading.value, askGitHub, vm::pullRequest, vm::workChanges) { _reading.value = it }
                val read = _reading.value
                pullRequestAs = item.pullRequest.takeIf { read.pullRequestFailure == null }
                changesAs = item.apartFromGitHub().takeIf { read.pullRequestFailure == null && read.changesFailure == null }
            }
        }
    }

    /** Reads what [item], as it is listed now, says has changed or couldn't be read. */
    fun follow(item: WorkItem) {
        this.item = item
        asks.update { Ask(item, (it?.number ?: 0) + 1) }
    }

    /** Reads what can be done next with [item]. */
    fun readNext(item: String) = nextAsks.update { item to (it?.second ?: 0) + 1 }

    fun take(step: WorkStep, call: Call) {
        val item = item ?: return
        if (_steps.value.taking != null) return
        viewModelScope.launch {
            val done = takeStep(step, call, _steps.value, vm::takeStep, { vm.workNext(item.id) }, { vm.stepFailure(step, it) }) { _steps.value = it }
            tries++
            if (done != null) {
                open = null
                if (step == WorkStep.Commit) commitDraft = CommitDraft() else if (step == WorkStep.OpenPullRequest) pullRequestDraft = null
                vm.tell(done.text, done.url)
                // The list may say the same of it as before.
                changesAs = null
                this@WorkItemModel.item?.let(::follow)
            }
        }
    }

    /** Asks the person about merging the commit the page shows. */
    fun openMerge() = merge.open(_reading.value.pullRequest?.range?.substringAfter("..", "")?.ifEmpty { null })

    /** The page is gone: coming back to it later mustn't open the sheet unasked. */
    override fun onCleared() {
        merge.open = false
    }

    fun refresh() {
        refresh = true
        item?.let(::follow)
    }

    private fun WorkItem.apartFromGitHub() = copy(title = "", summary = null, pullRequest = null, stale = false, sessions = emptyList())
}

/**
 * A branch or pull request in progress, read in the order it is judged: what
 * it is, what is wrong with it, whose question it waits on, what it says it
 * does, who else is on it, then its checks, commits and files, each file
 * opening its patch.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun WorkItemScreen(
    vm: MainViewModel,
    id: String,
    snackbar: SnackbarHostState,
    /** Null while the list shows beside it, which needs no way back to it. */
    onBack: (() -> Unit)?,
    onOpenSession: (session: String) -> Unit,
    onSettings: () -> Unit,
    /** Whether it is the page that shows, rather than one beside it as while swiping. */
    shown: Boolean = true,
    /** Goes to the next item of the list it was opened from; null when it was opened by itself. */
    onNext: (() -> Unit)? = null,
    /** Whether there is a next one. */
    more: Boolean = false,
    /** Which of the list it is, as "2 of 5"; null when it was opened by itself. */
    position: String? = null,
    onUsage: () -> Unit = {},
    /** Starts a chat in its project, about the work the text names; null where the phone can't start any. */
    onStart: ((project: String, about: String) -> Unit)? = null,
) {
    FollowWork(vm)
    val link by vm.link.collectAsStateWithLifecycle()
    val work by vm.work.collectAsStateWithLifecycle()
    val agents by vm.agents.collectAsStateWithLifecycle()
    // Pages of several computers share one owner, and two may know the same branch by the same ID.
    val model = viewModel(key = "work/${vm.id}/$id") { WorkItemModel(vm, id) }
    val reading by model.reading.collectAsStateWithLifecycle()
    val listed = remember(work, id) { work.work?.items?.firstOrNull { it.id == id } }
    val item = listed ?: model.item
    LaunchedEffect(listed, link.live) { if (link.live && listed != null) model.follow(listed) }
    // Read here, what an agent finished on it is no longer news, here or on the computer.
    val inbox by vm.inbox.collectAsStateWithLifecycle()
    val finished = remember(inbox, listed) { inbox.finished.filter { it.ask == Ask.Finished && it.session?.id in listed?.sessions.orEmpty() } }
    val lifecycle by LocalLifecycleOwner.current.lifecycle.currentStateAsState()
    val seen = shown && link.live && lifecycle == Lifecycle.State.RESUMED
    LaunchedEffect(seen, finished) {
        if (!seen || finished.isEmpty()) return@LaunchedEffect
        model.news += finished.mapNotNull { entry -> entry.session?.let { it.id to entry.detail?.takeIf { said -> said != it.failure } } }
        // A problem its session reports as well is news still.
        vm.clear(finished.map { it.copy(problem = null) })
    }
    val steps by model.steps.collectAsStateWithLifecycle()
    val question by model.merge.question.collectAsStateWithLifecycle()
    val mergeButton = when {
        listed?.pullRequest == null -> MergeButton.None
        (reading.pullRequest?.state ?: listed.pullRequest?.state) != PullRequestState.Open -> MergeButton.None
        (reading.pullRequest?.draft ?: listed.pullRequest?.draft) == true -> MergeButton.None
        listed.nextStep?.group == NextStepGroup.ReadyToMerge -> MergeButton.Next
        else -> MergeButton.Offered
    }
    // A pull request whose branch isn't on the computer has nothing to commit or push there.
    val publishes = link.publish && item?.branch != null
    LaunchedEffect(listed, link.live, publishes) { if (link.live && publishes) model.readNext(id) }
    // The queue changes without the list saying so: what it said before the person looked away may be long past.
    val awake = lifecycle.isAtLeast(Lifecycle.State.STARTED)
    LaunchedEffect(listed, link.live, link.steward, awake) { if (link.live && link.steward && awake && listed != null) model.steward.read() }
    val moves = shown && awake && link.live && link.steward && listed != null && model.steward.said?.moves == true
    LaunchedEffect(moves) {
        while (moves) {
            delay(STEWARD_READ_EVERY)
            model.steward.read()
        }
    }
    var refreshing by remember { mutableStateOf(false) }
    LaunchedEffect(reading.reading) { if (!reading.reading) refreshing = false }

    val uris = LocalUriHandler.current
    val project = remember(work, item) { work.work?.projects?.firstOrNull { it.id == item?.project }?.name }
    val scroll = TopAppBarDefaults.pinnedScrollBehavior()
    val computer by vm.name.collectAsStateWithLifecycle()
    val among = vm.tellingApart(project)
    val sessions = remember(agents, item?.sessions) { agents?.tree?.sessions.orEmpty().filter { it.id in item?.sessions.orEmpty() } }
    if (publishes) {
        StepSheet(
            id, model, steps,
            working = remember(sessions) { sessions.any { !it.exited && it.activity == Activity.Working } },
            live = link.live,
        )
    }
    // Merged, closed or its branch deleted, as far as the list the computer read says.
    val gone = item != null && listed == null && work.work?.projects?.any { it.id == item.project && !it.reading && it.problem == null } == true
    question?.takeIf { model.merge.open }?.let {
        MergeSheet(model.merge, it, it.offer?.number ?: item?.pullRequest?.number ?: 0, gone, unpushed = item?.unpushed == true, live = link.live)
    }
    // Its agent is written to from here, so reading on takes no way back from its chat.
    var writingTo by rememberSaveable { mutableStateOf<String?>(null) }
    // Come back to from elsewhere, the page opens no sheet unasked; one the app was ended behind, as while choosing a photo, is there again.
    val writes = writingTo?.takeIf { shown && item != null && !model.left }
    DisposableEffect(model) {
        if (model.left) writingTo = null
        model.left = false
        onDispose { model.left = true }
    }
    val open = item != null && !gone
    val agentsOn = remember(sessions, open) { if (open) messageable(sessions) else emptyList() }
    writes?.let { session ->
        MessageSheet(
            vm, session,
            opening = remember(session) { item?.let { namesWork(it, session, work.work?.items.orEmpty()) } },
            onOpenChat = { onOpenSession(session) },
            onUsage = onUsage,
            snackbar = snackbar,
            onClose = { writingTo = null },
        )
    }
    CompositionLocalProvider(LocalLive provides link.live, LocalClockAhead provides link.clockAhead) {
        Scaffold(
            modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
            snackbarHost = { if (shown && writes == null) SnackbarHost(snackbar) },
            bottomBar = {
                val next = steps.next.takeIf { publishes && listed != null }
                val merges = mergeButton.takeIf { link.merge } ?: MergeButton.None
                val takesStep = next?.steps?.isNotEmpty() == true || merges != MergeButton.None
                // One with an agent still on it, though in a terminal, needs no other.
                val about = (reading.pullRequest?.url ?: item?.pullRequest?.url)?.takeIf(::isWebAddress) ?: item?.branch
                val start = if (onStart == null || item == null || about == null || !open || !link.canStartChat || sessions.any { !it.exited }) null else ({ onStart(item.project, about) })
                val messages = agentsOn.isNotEmpty() || start != null
                // Until it is read, too: the computer leaves one that is in the queue as it is.
                val stewards = link.steward && listed != null && model.steward.said?.canMark != false
                if (messages || stewards || takesStep) {
                    Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
                        Column(if (takesStep) Modifier else Modifier.windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom)).padding(bottom = 8.dp)) {
                            if (messages || stewards) {
                                Row(
                                    Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp).padding(top = 8.dp),
                                    Arrangement.spacedBy(8.dp),
                                    Alignment.CenterVertically,
                                ) {
                                    MessageBar(agentsOn, enabled = link.live, onAnswer = { onOpenSession(it.id) }, onStart = start, Modifier.weight(1f)) { writingTo = it.id }
                                    if (stewards) StewardButton(model.steward, enabled = link.live, if (messages) Modifier else Modifier.weight(1f))
                                }
                            }
                            if (takesStep) {
                                StepBar(next, merges, mergeUnderWay = question?.doing == MergeQuestion.Doing.Merging, enabled = link.live && steps.taking == null, onMerge = model::openMerge) { model.open = it }
                            }
                        }
                    }
                }
            },
            topBar = {
                Column {
                    TopAppBar(
                        navigationIcon = {
                            onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                        },
                        title = {
                            Column {
                                // A long project's name gives way, never the number that tells which one this is.
                                Row(Modifier.semantics(mergeDescendants = true) {}) {
                                    Text(
                                        project.orEmpty(),
                                        style = MaterialTheme.typography.titleMedium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                        modifier = Modifier.weight(1f, fill = false),
                                    )
                                    item?.pullRequest?.let { Text(" #${it.number}", style = MaterialTheme.typography.titleMedium, maxLines = 1) }
                                }
                                listOfNotNull(position, among).joinToString(" · ").ifEmpty { null }?.let {
                                    Text(it, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
                                }
                            }
                        },
                        actions = {
                            val url = reading.pullRequest?.url ?: item?.pullRequest?.url
                            if (url != null && isWebAddress(url)) {
                                IconButton(onClick = { uris.open(url, vm) }) { Icon(Icons.AutoMirrored.Outlined.OpenInNew, "Open on GitHub") }
                            }
                            onNext?.let { IconButton(onClick = it, enabled = more) { Icon(Icons.AutoMirrored.Outlined.ArrowForward, "Next") } }
                        },
                        scrollBehavior = scroll,
                    )
                    ConnectionBanner(
                        connection = link.connection,
                        hasData = item != null,
                        live = link.live,
                        lastHeard = link.lastHeard,
                        computer = computer,
                        onRetry = vm::retryNow,
                        onSettings = onSettings,
                        onReviewHostKey = vm::reviewHostKey,
                    )
                }
            },
        ) { padding ->
            when {
                item != null -> PullToRefreshBox(
                    isRefreshing = refreshing,
                    onRefresh = {
                        refreshing = link.live
                        if (link.live) {
                            model.refresh()
                            if (publishes) model.readNext(id)
                            if (link.steward) model.steward.read()
                        }
                    },
                    modifier = Modifier.fillMaxSize().padding(top = padding.calculateTopPadding()),
                ) {
                    Page(
                        vm, item, reading,
                        gone = gone,
                        sessions = sessions,
                        news = model.news,
                        note = when {
                            listed == null -> null
                            publishes && steps.next?.blocked != null -> steps.next?.blocked
                            link.publishWithheld && (item.uncommitted > 0 || item.unpushed) -> pairAgainToPublish(computer)
                            link.mergeWithheld && mergeButton == MergeButton.Next -> allowToMerge(computer)
                            else -> null
                        },
                        steward = model.steward.takeIf { link.steward && listed != null },
                        live = link.live,
                        bottom = padding.calculateBottomPadding(),
                        onOpenSession = onOpenSession,
                        onRetry = model::refresh.takeIf { link.live },
                    )
                }
                work.work == null && work.failure == null -> Box(Modifier.fillMaxSize().padding(padding), Alignment.Center) { CircularProgressIndicator() }
                else -> EmptyState(
                    DesktopMark.PullRequest,
                    if (work.work == null) "Couldn't list the work" else "No longer in progress",
                    work.failure.takeIf { work.work == null } ?: "It was merged, closed or deleted since.",
                    Modifier.padding(padding).clearOfSides(),
                )
            }
        }
    }
}

/** Opens [address] in the browser, saying so when the phone has none. */
private fun UriHandler.open(address: String, vm: MainViewModel) {
    if (isWebAddress(address) && !opened(address)) vm.tell(NO_BROWSER)
}

/** Opens a web [address] in the browser; false when the phone has none. */
internal fun UriHandler.opened(address: String): Boolean = try {
    openUri(address)
    true
} catch (_: IllegalArgumentException) {
    false
}

internal const val NO_BROWSER = "No app on this phone opens web pages."

@Composable
private fun Page(
    vm: MainViewModel,
    item: WorkItem,
    reading: WorkReading,
    /** It has left the computer's list since, and not because its project was closed or couldn't be read. */
    gone: Boolean,
    sessions: List<Session>,
    /** Those that finished, and what they said last; see [WorkItemModel.news]. */
    news: Map<String, String?>,
    /** What stands in the way of committing, pushing or opening its pull request. */
    note: String?,
    /** Null where the phone has nothing to do with the steward queue. */
    steward: WorkStewarding?,
    live: Boolean,
    bottom: Dp,
    onOpenSession: (String) -> Unit,
    onRetry: (() -> Unit)?,
) {
    val now = rememberNow()
    val uris = LocalUriHandler.current
    val page = reading.pullRequest
    val changes = reading.changes
    // One that only says its title again says nothing.
    val body = (page?.body ?: changes?.takeIf { item.pullRequest == null }?.commits?.singleOrNull()?.body)
        ?.let { if (it.trim() == (page?.title ?: item.title).trim()) "" else it }
    val summary = item.summary?.takeIf { it.isNotBlank() && it != item.title }
    val description = remember(body) { body?.let(Description::of) }
    val allOpen by vm.sectionsOpen.collectAsStateWithLifecycle()
    // Those opened or folded by hand, against how they all start.
    var turned by rememberSaveable(allOpen) { mutableStateOf(emptyList<String>()) }
    var checksOpen by rememberSaveable { mutableStateOf(false) }
    var commitsOpen by rememberSaveable { mutableStateOf(emptyList<String>()) }
    var allCommits by rememberSaveable { mutableStateOf(false) }
    var openFile by rememberSaveable(stateSaver = OpenFile.Saver) { mutableStateOf<OpenFile?>(null) }
    val files = remember(changes) { changes?.everyFile.orEmpty() }

    openFile?.let { open ->
        // One committed while it is read goes on as the commits' change.
        val index = files.indexOfFirst(open::isOf).takeIf { it >= 0 } ?: files.indexOfFirst { it.change.path == open.path }
        LaunchedEffect(index, files) {
            if (index >= 0) {
                openFile = OpenFile.of(files[index])
            } else if (changes != null) {
                openFile = null
                vm.tell("${open.path.substringAfterLast('/')} has no changes any more.")
            }
        }
        if (index >= 0) {
            WorkFileDialog(vm, item.id, files, index, onShow = { openFile = OpenFile.of(files[it]) }, onDismiss = { openFile = null })
        }
    }

    LazyColumn(contentPadding = PaddingValues(bottom = bottom + 24.dp), modifier = Modifier.fillMaxSize()) {
        item(key = "heading", contentType = "heading") { PageHeading(item, page, changes, gone, now) }

        problems(item, page, onOpen = { uris.open(it, vm) })
        note?.let { item(key = "note") { Quiet(it) } }
        steward?.said?.takeIf { it.state != null }?.let { said ->
            item(key = "steward", contentType = "steward") { StewardRow(said, enabled = live && !steward.changing, onRemove = steward::remove) }
        }
        reading.pullRequestFailure?.let { failure -> item(key = "pull request failure") { Failure(failure, onRetry) } }

        fun agents(some: List<Session>) = items(some, key = { "session/${it.id}" }, contentType = { "session" }) { session ->
            Column {
                SessionRow(session, session.worktree, channel = null, selected = false, now = now, onOpen = onOpenSession, showProvider = true)
                if (session.id in news && !session.atWork && !session.waiting) {
                    Text(
                        news[session.id] ?: "Finished since you last looked",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 4,
                        overflow = TextOverflow.Ellipsis,
                        // Beneath its name, past its mark.
                        modifier = Modifier.clearOfSides().padding(start = 52.dp, end = 16.dp, bottom = 8.dp),
                    )
                }
            }
        }
        // Nothing goes on until those are answered.
        val (asking, others) = sessions.partition { it.waiting }
        agents(asking)

        // What it says it does, then who is on it, before the detail.
        when {
            description == null -> when {
                item.pullRequest != null && reading.pullRequestFailure == null -> item(key = "description") {
                    Column(Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 12.dp)) {
                        summary?.let { Text(it, style = MaterialTheme.typography.bodyLarge) }
                        LinearProgressIndicator(Modifier.fillMaxWidth().padding(top = 16.dp).semantics { contentDescription = "Reading the description" })
                    }
                }
                summary != null -> item(key = "description") {
                    Text(summary, style = MaterialTheme.typography.bodyLarge, modifier = Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 12.dp))
                }
            }
            description.isBlank -> if (item.pullRequest != null) item(key = "description") { Quiet("No description") }
            else -> {
                if (description.opening.isNotEmpty()) {
                    item(key = "description") {
                        MarkdownBlocks(description.opening, Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 12.dp))
                    }
                }
                agents(others)
                itemsIndexed(description.sections, key = { index, _ -> "section/$index" }, contentType = { _, _ -> "section" }) { index, section ->
                    // By its place too: two may have one name.
                    val key = "$index/${section.title}"
                    SectionRow(section, open = allOpen != (key in turned)) {
                        turned = if (key in turned) turned - key else turned + key
                    }
                }
                if (description.sections.count { !it.whole } > 1) {
                    item(key = "sections") {
                        TextButton(onClick = { vm.openSections(!allOpen) }, modifier = Modifier.clearOfSides().padding(horizontal = 4.dp)) {
                            Text(if (allOpen) "Fold all sections" else "Open all sections")
                        }
                    }
                }
            }
        }

        if (description == null || description.isBlank) agents(others)

        page?.checks?.takeIf { it.isNotEmpty() }?.let { checks ->
            item(key = "checks", contentType = "part") {
                PartHeading("Checks", checksSummary(checks), open = checksOpen) { checksOpen = !checksOpen }
            }
            if (checksOpen) {
                itemsIndexed(checks, key = { index, _ -> "check/$index" }, contentType = { _, _ -> "check" }) { _, check ->
                    CheckRow(check, onOpen = check.url?.takeIf(::isWebAddress)?.let { url -> { uris.open(url, vm) } })
                }
            }
        }

        when {
            changes != null -> {
                if (changes.commits.isNotEmpty()) {
                    val shown = if (allCommits || changes.commits.size <= COMMITS_FOLDED + 1) changes.commits else changes.commits.take(COMMITS_FOLDED)
                    item(key = "commits", contentType = "part") {
                        PartHeading("Commits", if (changes.moreCommits) "${changes.commits.size}+" else changes.commits.size.toString())
                    }
                    items(shown, key = { "commit/${it.id}" }, contentType = { "commit" }) { commit ->
                        CommitRow(commit, now, open = commit.id in commitsOpen) {
                            commitsOpen = if (commit.id in commitsOpen) commitsOpen - commit.id else commitsOpen + commit.id
                        }
                    }
                    if (shown.size < changes.commits.size) {
                        item(key = "more commits") {
                            TextButton(onClick = { allCommits = true }, modifier = Modifier.clearOfSides().padding(horizontal = 4.dp)) {
                                Text("${changes.commits.size - shown.size} more commits")
                            }
                        }
                    }
                }
                files(changes) { openFile = OpenFile.of(it) }
                if (files.isEmpty() && changes.moreFiles == 0) item(key = "no files") { Quiet(if (changes.range == null) "The computer has nothing to compare these commits with" else "No files changed") }
            }
            reading.changesFailure != null -> Unit
            reading.reading && (item.pullRequest == null || page != null || reading.pullRequestFailure != null) -> item(key = "changes") {
                Box(Modifier.fillMaxWidth().padding(24.dp), Alignment.Center) { CircularProgressIndicator() }
            }
        }
        reading.changesFailure?.let { failure -> item(key = "changes failure") { Failure(failure, onRetry) } }
    }
}

/** The file whose patch is open, by what survives the lists being read again. */
private data class OpenFile(val path: String, val committed: Boolean) {
    fun isOf(file: WorkFile) = file.change.path == path && (file.range != null) == committed

    companion object {
        fun of(file: WorkFile) = OpenFile(file.change.path, file.range != null)
        val Saver = listSaver<OpenFile?, Any>(
            save = { open -> open?.let { listOf(it.path, it.committed) }.orEmpty() },
            restore = { saved -> saved.takeIf { it.size == 2 }?.let { OpenFile(it[0] as String, it[1] as Boolean) } },
        )
    }
}

@Composable
private fun PageHeading(item: WorkItem, page: PullRequestPage?, changes: WorkChanges?, gone: Boolean, now: Long) {
    // As GitHub has it now, once asked: the list may be a little behind.
    val pullRequest = item.pullRequest?.let { listed ->
        page?.let { listed.copy(state = it.state, draft = it.draft, conflicts = it.conflicts, review = it.review) } ?: listed
    }
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    val size = remember(item, changes) { sizeOf(changes) ?: item.size }
    val tint = if (gone && pullRequest?.state == PullRequestState.Open) quiet else workTint(pullRequest)
    // A branch no pull request names is known by its name, and one that doesn't go into the usual branch by where it goes.
    val branch = item.branch?.takeIf { pullRequest == null && it != item.title }
    val into = page?.base?.takeIf { it.isNotBlank() && it != "main" && it != "master" }?.let { "into $it" }
    val facts = listOfNotNull(
        branch ?: into,
        spokenAge(item.touchedAt, now),
        size?.files?.takeIf { it > 0 }?.let { count(it, "file") },
        size?.let(::lineCounts),
    ) + pullRequest?.takeUnless { gone }?.let { checkFacts(it, ready = item.nextStep?.group == NextStepGroup.ReadyToMerge) }.orEmpty() +
        listOfNotNull(page?.author?.let { "by $it" })
    Column(Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 8.dp)) {
        Row {
            Icon(workMark(pullRequest), null, Modifier.padding(top = 1.dp).size(18.dp), tint = tint)
            Spacer(Modifier.width(6.dp))
            Text(
                buildAnnotatedString {
                    withStyle(SpanStyle(color = tint)) { append(stateLabel(pullRequest, gone)) }
                    facts.forEach { append(" · $it") }
                },
                style = MaterialTheme.typography.bodyMedium,
                color = quiet,
            )
        }
        Text(
            page?.title?.ifBlank { null } ?: item.title,
            style = MaterialTheme.typography.headlineSmall,
            modifier = Modifier.padding(top = 6.dp).semantics { heading() },
        )
    }
}

private fun stateLabel(pullRequest: WorkPullRequest?, gone: Boolean): String = when {
    pullRequest == null -> if (gone) "Branch, no longer in progress" else "Branch"
    pullRequest.state == PullRequestState.Merged -> "Merged"
    pullRequest.state == PullRequestState.Closed -> "Closed"
    // The list drops one once it is merged or closed; which, GitHub wasn't asked.
    gone -> "No longer open"
    pullRequest.draft -> "Draft"
    pullRequest.review == ReviewState.Approved -> "Open, approved"
    else -> "Open"
}

/** What the commits of [changes] add and remove together; null until every file is known. */
private fun sizeOf(changes: WorkChanges?): WorkSize? = changes?.takeIf { it.range != null && it.moreFiles == 0 }?.let {
    WorkSize(it.files.sumOf(FileChange::addedLines), it.files.sumOf(FileChange::removedLines), it.files.size.toLong())
}

/** What stands in the way of landing it, before what it says about itself. */
private fun LazyListScope.problems(item: WorkItem, page: PullRequestPage?, onOpen: (String) -> Unit) {
    val open = (page?.state ?: item.pullRequest?.state) == PullRequestState.Open
    if (open && (page?.conflicts ?: item.pullRequest?.conflicts) == true) {
        item(key = "conflicts", contentType = "problem") { ProblemRow("Conflicts with ${page?.base?.ifBlank { null } ?: "its base branch"}") }
    }
    if (open && (page?.review ?: item.pullRequest?.review) == ReviewState.ChangesRequested) {
        item(key = "review", contentType = "problem") { ProblemRow("A reviewer asked for changes", onOpen = page?.url?.let { { onOpen(it) } }) }
    }
    val step = item.stepText()
    if (step != null && (open || item.pullRequest == null)) {
        item(key = "step", contentType = "step") {
            Text(
                step,
                style = MaterialTheme.typography.bodyMedium,
                color = if (item.stepNeedsYou) LocalStatusColors.current.attention else MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 8.dp),
            )
        }
    }
    val failed = page?.checks?.filter { it.state == CheckState.Failed }.orEmpty()
    if (open) {
        itemsIndexed(failed.take(FAILED_SHOWN), key = { index, _ -> "failed/$index" }, contentType = { _, _ -> "problem" }) { _, check ->
            ProblemRow("${check.name} failed", onOpen = check.url?.takeIf(::isWebAddress)?.let { { onOpen(it) } })
        }
        if (failed.size > FAILED_SHOWN) {
            item(key = "failed more", contentType = "problem") { ProblemRow("${count((failed.size - FAILED_SHOWN).toLong(), "more check")} failed") }
        }
    }
    if (item.unpushed && !(open && item.stepSaysUnpushed)) {
        item(key = "unpushed") { Quiet("The computer has commits this pull request lacks. They are shown here too.") }
    }
}

@Composable
private fun ProblemRow(text: String, onOpen: (() -> Unit)? = null) {
    val color = MaterialTheme.colorScheme.error
    Row(
        Modifier
            .fillMaxWidth()
            .then(if (onOpen != null) Modifier.clickable(onClickLabel = "Open on GitHub", role = Role.Button, onClick = onOpen) else Modifier)
            .heightIn(min = 40.dp)
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(Icons.Outlined.ErrorOutline, null, Modifier.size(20.dp), tint = color)
        Spacer(Modifier.width(12.dp))
        Text(text, style = MaterialTheme.typography.bodyMedium, color = color, modifier = Modifier.weight(1f))
        if (onOpen != null) Icon(Icons.AutoMirrored.Outlined.OpenInNew, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun Failure(message: String, onRetry: (() -> Unit)?) {
    Row(Modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(message, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.error, modifier = Modifier.weight(1f))
        onRetry?.let { TextButton(onClick = it) { Text("Try again") } }
    }
}

@Composable
private fun Quiet(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 8.dp),
    )
}

/** A section of the description: its heading and what it says first, opening in place. */
@Composable
private fun SectionRow(section: Description.Section, open: Boolean, onToggle: () -> Unit) {
    Column(Modifier.fillMaxWidth().animateContentSize()) {
        Row(
            Modifier
                .fillMaxWidth()
                .then(
                    if (section.whole) Modifier
                    else Modifier.clickable(onClickLabel = if (open) "Fold" else "Open", role = Role.Button, onClick = onToggle)
                        .semantics { stateDescription = if (open) "Open" else "Folded" },
                )
                .clearOfSides()
                .padding(start = 16.dp, end = 12.dp, top = 8.dp, bottom = 8.dp),
        ) {
            Column(Modifier.weight(1f)) {
                Text(section.title, style = MaterialTheme.typography.titleSmall, modifier = Modifier.semantics { heading() })
                if ((!open || section.whole) && section.line.isNotEmpty()) {
                    Text(
                        section.line,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = if (section.whole) Int.MAX_VALUE else 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            if (!section.whole) Turn(open)
        }
        if (open && !section.whole) {
            MarkdownBlocks(section.blocks, Modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 16.dp, bottom = 12.dp))
        }
    }
}

@Composable
private fun Turn(open: Boolean) =
    Icon(if (open) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)

/** A part of the page: its name and how much is in it. */
@Composable
private fun PartHeading(title: String, detail: String, open: Boolean = true, onToggle: (() -> Unit)? = null) {
    Column {
        HorizontalDivider(Modifier.padding(top = 8.dp))
        Row(
            Modifier
                .fillMaxWidth()
                .then(
                    if (onToggle == null) Modifier
                    else Modifier.clickable(onClickLabel = if (open) "Fold" else "Show", role = Role.Button, onClick = onToggle)
                        .semantics { stateDescription = if (open) "Open" else "Folded" },
                )
                .heightIn(min = 48.dp)
                .clearOfSides()
                .padding(start = 16.dp, end = 12.dp)
                .semantics(mergeDescendants = true) { heading() },
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(title, style = MaterialTheme.typography.titleSmall)
            Spacer(Modifier.width(8.dp))
            Text(
                detail,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            if (onToggle != null) Turn(open)
        }
    }
}

/** "1 failed, 3 passed", what matters first. */
internal fun checksSummary(checks: List<Check>): String {
    val counts = checks.groupingBy { it.state }.eachCount()
    return listOfNotNull(
        counts[CheckState.Failed]?.let { "$it failed" },
        counts[CheckState.Pending]?.let { "$it running" },
        counts[CheckState.Passed]?.let { "$it passed" },
        counts[CheckState.Cancelled]?.let { "$it cancelled" },
        counts[CheckState.Skipped]?.let { "$it skipped" },
        counts[CheckState.Unknown]?.let { "$it unknown" },
    ).joinToString(", ")
}

@Composable
private fun CheckRow(check: Check, onOpen: (() -> Unit)?) {
    val status = LocalStatusColors.current
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    val (icon, tint, state) = when (check.state) {
        CheckState.Failed -> Triple(Icons.Outlined.ErrorOutline, MaterialTheme.colorScheme.error, "failed")
        CheckState.Pending -> Triple(Icons.Outlined.HourglassEmpty, status.attention, "running")
        CheckState.Passed -> Triple(Icons.Outlined.CheckCircle, status.success, "passed")
        CheckState.Cancelled -> Triple(Icons.Outlined.Block, quiet, "cancelled")
        CheckState.Skipped -> Triple(Icons.Outlined.Block, quiet, "skipped")
        CheckState.Unknown -> Triple(Icons.Outlined.Block, quiet, "in an unknown state")
    }
    Row(
        Modifier
            .fillMaxWidth()
            .then(if (onOpen != null) Modifier.clickable(onClickLabel = "Open its log", onClick = onOpen) else Modifier)
            .clearAndSetSemantics { contentDescription = listOfNotNull(check.workflow, check.name, state).joinToString(", ") }
            .heightIn(min = 44.dp)
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(icon, null, Modifier.size(20.dp), tint = tint)
        Spacer(Modifier.width(12.dp))
        Text(check.name, style = MaterialTheme.typography.bodyMedium, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
        check.workflow?.takeIf { it != check.name }?.let {
            Spacer(Modifier.width(8.dp))
            Text(it, style = MaterialTheme.typography.labelMedium, color = quiet, maxLines = 1)
        }
    }
}

@Composable
private fun CommitRow(commit: WorkCommit, now: Long, open: Boolean, onToggle: () -> Unit) {
    val more = commit.body.isNotBlank()
    Column(
        Modifier
            .fillMaxWidth()
            .then(
                if (more) Modifier.clickable(onClickLabel = if (open) "Fold" else "Read", role = Role.Button, onClick = onToggle)
                    .semantics { stateDescription = if (open) "Open" else "Folded" }
                else Modifier,
            )
            .clearOfSides()
            .padding(start = 16.dp, end = 12.dp, top = 8.dp, bottom = 8.dp)
            .animateContentSize(),
    ) {
        Row {
            Column(Modifier.weight(1f)) {
                Text(commit.subject, style = MaterialTheme.typography.bodyMedium)
                Text(
                    listOfNotNull(commit.author.ifBlank { null }, spokenAge(commit.at, now), commit.id.take(8)).joinToString(" · "),
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (more) Turn(open)
        }
        if (open && more) {
            MarkdownText(commit.body, Modifier.fillMaxWidth().padding(top = 8.dp), style = MaterialTheme.typography.bodyMedium)
        }
    }
}

/**
 * What a part's heading says of its [files]: how many there are, [count]
 * with those too many to list, and the lines they change where all are listed.
 */
internal fun filesSummary(files: List<WorkFile>, count: Long?): String {
    val listed = files.size.toLong()
    if (count != listed) return count?.toString() ?: "$listed+"
    val size = WorkSize(files.sumOf { it.change.addedLines }, files.sumOf { it.change.removedLines }, listed)
    return listOfNotNull(listed.toString(), lineCounts(size)).joinToString(" · ")
}

/** The files: what is not committed yet, then what the commits change. */
private fun LazyListScope.files(changes: WorkChanges, onOpen: (WorkFile) -> Unit) {
    fun part(key: String, title: String, files: List<WorkFile>, count: Long?) {
        if (files.isEmpty()) return
        item(key = key, contentType = "part") { PartHeading(title, filesSummary(files, count)) }
        items(files, key = { "$key/${it.change.path}" }, contentType = { "file" }) { file -> FileRow(file.change) { onOpen(file) } }
    }
    val (uncommitted, committed) = changes.everyFile.partition { it.range == null }
    part("uncommitted", "Not committed", uncommitted, changes.uncommittedCount)
    part("files", "Files", committed, changes.committedCount)
    if (changes.moreFiles > 0) item(key = "more files") { Quiet("${count(changes.moreFiles.toLong(), "more file")} changed, too many to list") }
}

@Composable
internal fun FileRow(change: FileChange, onOpen: (() -> Unit)?) {
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    val note = editNote(change.change, change.from)
    val folder = change.path.substringBeforeLast('/', "")
    Row(
        Modifier
            .fillMaxWidth()
            .then(if (onOpen != null) Modifier.clickable(onClickLabel = "Read its changes", onClick = onOpen) else Modifier)
            .semantics(mergeDescendants = true) {}
            .heightIn(min = 48.dp)
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(changeIcon(change.change), null, Modifier.size(20.dp), tint = quiet)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Text(
                change.path.substringAfterLast('/'),
                style = MaterialTheme.typography.bodyMedium,
                fontFamily = FontFamily.Monospace,
                maxLines = 1,
                overflow = TextOverflow.MiddleEllipsis,
            )
            listOfNotNull(folder.ifEmpty { null }, note).joinToString(" · ").ifEmpty { null }?.let {
                Text(it, style = MaterialTheme.typography.labelMedium, color = quiet, maxLines = 1, overflow = TextOverflow.StartEllipsis)
            }
        }
        Spacer(Modifier.width(8.dp))
        LineCounts(change)
    }
}

/** A file's added and removed lines, each in its colour. */
@Composable
internal fun LineCounts(change: FileChange, style: TextStyle = MaterialTheme.typography.labelMedium) {
    val added = LocalStatusColors.current.success
    val removed: Color = MaterialTheme.colorScheme.error
    Text(
        buildAnnotatedString {
            if (change.addedLines > 0) withStyle(SpanStyle(color = added)) { append("+${change.addedLines}") }
            if (change.addedLines > 0 && change.removedLines > 0) append(' ')
            if (change.removedLines > 0) withStyle(SpanStyle(color = removed)) { append("−${change.removedLines}") }
        },
        style = style,
        fontFamily = FontFamily.Monospace,
    )
}

internal fun changeIcon(change: ChangeKind): ImageVector = when (change) {
    ChangeKind.Added -> Icons.AutoMirrored.Outlined.NoteAdd
    ChangeKind.Deleted -> Icons.Outlined.DeleteOutline
    else -> Icons.Outlined.EditNote
}

/** How many commits show before the rest are asked for. */
private const val COMMITS_FOLDED = 5

/** How many failed checks are named above the description; Checks has them all. */
private const val FAILED_SHOWN = 3
