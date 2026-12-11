package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.Checkout
import dev.cagents.mobile.client.CheckoutChoice
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.client.StartFailed
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.StartRequest
import dev.cagents.mobile.client.StartStep
import dev.cagents.mobile.client.Started
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.client.branchProblem
import dev.cagents.mobile.client.channelTitleInput
import dev.cagents.mobile.client.choice
import dev.cagents.mobile.client.kinds
import dev.cagents.mobile.client.fixedTo
import dev.cagents.mobile.client.modelLabel
import dev.cagents.mobile.client.offersCheckouts
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import dev.cagents.mobile.protocol.WorkOptions
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import java.util.UUID

/**
 * A New channel or New tab sheet to show: in [project], a new channel, or
 * with [channel] a new agent in that channel, preset to [kind] when the
 * person asked for one. [sheet] tells one opening of the sheet from the
 * next, so its retries keep their IDs and a new opening starts afresh.
 */
internal data class NewWorkTarget(
    val sheet: String,
    val project: String,
    val channel: String? = null,
    val kind: SessionSurface? = null,
) {
    companion object {
        fun of(project: String, channel: String? = null, kind: SessionSurface? = null) =
            NewWorkTarget(UUID.randomUUID().toString(), project, channel, kind)

        val Saver: Saver<NewWorkTarget?, Any> = listSaver(
            save = { target -> target?.let { listOf(it.sheet, it.project, it.channel.orEmpty(), it.kind?.wire.orEmpty()) }.orEmpty() },
            restore = { saved ->
                if (saved.size < 4) {
                    null
                } else {
                    NewWorkTarget(saved[0], saved[1], saved[2].ifEmpty { null }, SessionSurface.entries.firstOrNull { it.wire == saved[3] && it != SessionSurface.Unknown })
                }
            },
        )
    }
}

/** An agent started from the phone, until its channel shows its tab; [listed] is its session once the computer lists it. */
internal data class PendingStart(
    val channel: String,
    val agent: String,
    val session: String?,
    /** What started, such as "Claude Code". */
    val label: String,
    val listed: String? = null,
    /** Not listed in the time an agent takes to start. */
    val late: Boolean = false,
) {
    fun isOf(session: Session): Boolean = session.id == this.session || session.agent?.id == agent
}

/** What the computer offers the sheet: what last loaded, whether more is loading, and why it couldn't. */
internal data class OptionsState(val options: WorkOptions? = null, val loading: Boolean = false, val error: String? = null)

/**
 * Where a start stands: under way, why it failed, what it holds between
 * presses (the channel it has made, and what is fixed because it may have
 * been made), and what it started.
 */
internal data class StartProgress(
    val busy: Boolean = false,
    val error: String? = null,
    val memory: StartMemory = StartMemory(),
    val started: Started? = null,
)

/**
 * One opening of the sheet, held by the ViewModel so rotation keeps it:
 * what can start there, and the start under way with the IDs its retries
 * reuse; see [WorkStarter].
 */
internal class NewWorkRun(
    val sheet: String,
    private val scope: CoroutineScope,
    private val starter: WorkStarter,
    /** Why the last start failed, as it was kept while the app was ended. */
    restoredError: String?,
    /** The first message, as the sheet kept it while the app was ended. */
    restoredPrompt: String,
    private val loadOptions: suspend (project: String, worktree: String?) -> WorkOptions,
    private val describe: (StartFailed) -> String,
    private val describeLoad: (Exception) -> String,
    private val onStarted: (Started, label: String) -> Unit,
    /** Keeps what the start holds, and the error showing, where it outlives the app; see [StartsUnderWay]. */
    private val keep: suspend (StartMemory, error: String?) -> Unit,
) {
    /**
     * The first message being written. Held here rather than only in the
     * sheet's saved state, which a long message would overflow: a rotation
     * keeps it whatever its length; see [SmallText].
     */
    var prompt by mutableStateOf(restoredPrompt)

    private val _options = MutableStateFlow(OptionsState())
    val options: StateFlow<OptionsState> = _options.asStateFlow()

    private val _progress = MutableStateFlow(
        StartProgress(
            // Ended mid-start, the app never heard how it went.
            error = if (starter.memory.started != null) null else restoredError ?: starter.memory.let { memory ->
                when {
                    memory.agentFixed -> STOPPED_MID_START
                    memory.madeChannel != null -> STOPPED_CHANNEL_MADE
                    memory.placeUnsure -> STOPPED_MID_CHANNEL
                    else -> null
                }
            },
            memory = starter.memory,
            started = starter.memory.started,
        ),
    )
    val progress: StateFlow<StartProgress> = _progress.asStateFlow()

    init {
        // Started while the app was in the background, before Android ended
        // it: the sheet closes onto the agent, as if it had stayed open.
        starter.memory.started?.let { onStarted(it, "the agent") }
        // What is under way is kept before each request is sent.
        starter.onMemory = { memory ->
            _progress.update { it.copy(memory = memory) }
            keep(memory, null)
        }
    }

    private var asked: Pair<String, String?>? = null
    private var loading: Job? = null

    /**
     * Loads what can start in [project], or its [worktree], unless that is
     * loaded or loading already; [again] asks afresh, as after a failure.
     */
    fun load(project: String, worktree: String?, again: Boolean = false) {
        val ask = project to worktree
        if (!again && ask == asked && _options.value.error == null) return
        asked = ask
        loading?.cancel()
        _options.update { it.copy(loading = true, error = null) }
        loading = scope.launch {
            val loaded = try {
                loadOptions(project, worktree)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                _options.update { it.copy(loading = false, error = describeLoad(e)) }
                return@launch
            }
            _options.value = OptionsState(loaded)
        }
    }

    /** Starts [request], once at a time; [label] names what starts while it does. */
    fun start(request: StartRequest, label: String) {
        if (_progress.value.busy || _progress.value.started != null) return
        _progress.update { it.copy(busy = true, error = null) }
        scope.launch {
            try {
                val started = starter.start(request)
                onStarted(started, label)
                _progress.value = StartProgress(memory = starter.memory, started = started)
            } catch (e: StartFailed) {
                // Refused now, an agent asked for before may still have started.
                val stillUnsure = !e.uncertain && e.step == StartStep.Agent && starter.memory.agentFixed
                failed(if (stillUnsure) "${describe(e)} $EARLIER_MAY_HAVE_STARTED" else describe(e))
            } catch (e: CancellationException) {
                _progress.update { it.copy(busy = false, memory = starter.memory) }
                throw e
            } catch (e: Exception) {
                failed(e.message ?: "That didn't work.")
            }
        }
    }

    private suspend fun failed(error: String) {
        _progress.value = StartProgress(error = error, memory = starter.memory)
        keep(starter.memory, error)
    }

    /** Forgets the start under way, so the next is a new one; see [WorkStarter.startOver]. */
    fun startOver() {
        if (_progress.value.busy || _progress.value.started != null) return
        _progress.update { it.copy(busy = true) }
        scope.launch {
            starter.startOver()
            _progress.value = StartProgress(memory = starter.memory)
        }
    }

    fun close() {
        loading?.cancel()
    }
}

/**
 * Text kept in a sheet's saved state only while it is short: all of an app's
 * saved state shares Binder's limit of about a megabyte. A longer first
 * message is kept by its [NewWorkRun] across rotation, and lost only if the
 * system ends the app.
 */
internal val SmallText: Saver<String, String> = Saver(
    save = { text -> text.takeIf { it.length <= MAX_SAVED_CHARS && it.encodeToByteArray().size <= MAX_SAVED_BYTES } },
    restore = { it },
)

private const val MAX_SAVED_BYTES = 32 * 1024
private const val MAX_SAVED_CHARS = MAX_SAVED_BYTES

private const val STOPPED_MID_START =
    "The app was closed before it heard back, so the agent may have started. Try again to find out; it won't start a second."

private const val STOPPED_CHANNEL_MADE =
    "The app was closed while starting. The channel is made; Try again carries on in it."

private const val STOPPED_MID_CHANNEL =
    "The app was closed before it heard back, so the channel may have been made. Try again carries on without making it twice."

private const val EARLIER_MAY_HAVE_STARTED =
    "An earlier try may have started it all the same, so look in the channel before starting over."

internal val ChoicesSaver: Saver<StartChoices, Any> = listSaver(
    save = { choices ->
        listOf(
            choices.kind?.wire.orEmpty(),
            choices.provider.orEmpty(),
            choices.permissionMode.orEmpty(),
            when (val checkout = choices.checkout) {
                CheckoutChoice.Main -> "main"
                CheckoutChoice.New -> "new"
                is CheckoutChoice.Worktree -> "worktree:${checkout.name}"
            },
        )
    },
    restore = { saved ->
        StartChoices(
            kind = SessionSurface.entries.firstOrNull { it.wire == saved[0] && it != SessionSurface.Unknown },
            provider = saved[1].ifEmpty { null },
            permissionMode = saved[2].ifEmpty { null },
            checkout = when {
                saved[3] == "new" -> CheckoutChoice.New
                saved[3].startsWith("worktree:") -> CheckoutChoice.Worktree(saved[3].removePrefix("worktree:"))
                else -> CheckoutChoice.Main
            },
        )
    },
)

/** What a kind of agent is called in the sheet. */
private fun kindLabel(kind: SessionSurface): String = if (kind == SessionSurface.Terminal) "Terminal agent" else "Chat"

/**
 * Starting work, as the desktop's New channel and New tab do: the channel's
 * name and checkout when it is new, what kind of agent on which provider
 * and in which permission mode, and its first message, which Start sends.
 * What the computer offers loads as the sheet opens, and again for the
 * checkout chosen, since what may run can differ between them. Everything
 * typed stays across rotation and a failed attempt; a retry carries on with
 * the same IDs, so nothing is made twice.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun NewWorkSheet(
    vm: MainViewModel,
    target: NewWorkTarget,
    projectName: String,
    /** The channel's title, for a new tab in it. */
    channelTitle: String?,
    /** The worktree the channel works in, for a new tab in it. */
    channelWorktree: String?,
    computer: String,
    live: Boolean,
    onStarted: (Started) -> Unit,
    onDismiss: () -> Unit,
) {
    // What the start holds between presses is kept by the run, outliving the app; the message here.
    var savedPrompt by rememberSaveable(target.sheet, stateSaver = SmallText) { mutableStateOf("") }
    val run = remember(target.sheet) { vm.newWork(target.sheet, savedPrompt) }
    val optionsState by run.options.collectAsStateWithLifecycle()
    val progress by run.progress.collectAsStateWithLifecycle()
    val newChannel = target.channel == null

    var title by rememberSaveable(target.sheet) { mutableStateOf("") }
    var branch by rememberSaveable(target.sheet) { mutableStateOf("") }
    val prompt = run.prompt
    var choices by rememberSaveable(target.sheet, stateSaver = ChoicesSaver) { mutableStateOf(StartChoices(kind = target.kind)) }

    val options = optionsState.options
    // While the channel or agent may have been made, the sheet shows what a retry asks for again.
    val fixedPlace = progress.memory.place
    val shownTitle = fixedPlace?.title ?: title
    val shownBranch = (fixedPlace?.checkout as? Checkout.NewWorktree)?.branch ?: branch
    val resolved = options?.let { choices.resolve(it) }
        ?.let { resolved -> fixedPlace?.let(resolved::fixedTo) ?: resolved }
        ?.let { resolved -> progress.memory.agent?.let(resolved::fixedTo) ?: resolved }
    // Policy can differ between checkouts: the modes are asked for where the agent will work.
    val worktree = if (newChannel) {
        when (val checkout = resolved?.checkout ?: fixedPlace?.checkout?.choice ?: choices.checkout) {
            CheckoutChoice.Main -> null
            is CheckoutChoice.Worktree -> checkout.name
            // Once made, the new worktree's own.
            CheckoutChoice.New -> progress.memory.worktrees.firstOrNull { it.project == target.project && it.branch == shownBranch }?.name
        }
    } else {
        channelWorktree
    }
    LaunchedEffect(run, live, worktree) { if (live) run.load(target.project, worktree) }

    val started = progress.started
    val latestStarted by rememberUpdatedState(onStarted)
    val latestDismiss by rememberUpdatedState(onDismiss)
    LaunchedEffect(started) {
        if (started != null) {
            latestStarted(started)
            vm.closeNewWork(target.sheet)
            latestDismiss()
        }
    }

    val busy = progress.busy
    val latestBusy by rememberUpdatedState(busy || started != null)
    // Once something may have been made, leaving forgets the IDs that would find it again.
    val mayHaveMade = progress.memory.placeFixed || progress.memory.agentFixed
    val latestMayHaveMade by rememberUpdatedState(mayHaveMade)
    var confirmLeave by rememberSaveable(target.sheet) { mutableStateOf(false) }
    var confirmStartOver by rememberSaveable(target.sheet) { mutableStateOf(false) }
    val sheetState = rememberModalBottomSheetState(
        skipPartiallyExpanded = true,
        // While a start is under way the sheet stays, to say how it went.
        confirmValueChange = { value ->
            when {
                value != SheetValue.Hidden -> true
                latestBusy -> false
                latestMayHaveMade -> {
                    confirmLeave = true
                    false
                }
                else -> true
            }
        },
    )
    val leave = {
        vm.closeNewWork(target.sheet)
        latestDismiss()
    }
    // What may have been made is asked for again as it was; see WorkStarter.
    val channelFixed = progress.memory.madeChannel != null
    val placeFixed = busy || progress.memory.placeFixed
    val agentFixed = busy || progress.memory.agentFixed
    val request = resolved?.request(target.project, target.channel, shownTitle, shownBranch, prompt)
    // Ended mid-start, a first message too long to keep is lost; a retry needs it again.
    val lacksPrompt = progress.memory.lacksPrompt(prompt)
    // Options that failed to load again may be another checkout's.
    val canStart = request != null && live && !busy && !optionsState.loading && optionsState.error == null && started == null
    val focus = LocalFocusManager.current
    val start = {
        if (request != null && canStart) {
            focus.clearFocus()
            run.start(request, resolved.provider?.label ?: "the agent")
        }
    }

    ModalBottomSheet(
        onDismissRequest = {
            when {
                latestBusy -> Unit
                mayHaveMade -> confirmLeave = true
                else -> leave()
            }
        },
        sheetState = sheetState,
        contentWindowInsets = { WindowInsets.safeDrawing.only(WindowInsetsSides.Top) },
    ) {
        Column(
            Modifier
                // The keyboard and navigation bar, which the sheet's own insets leave to its content.
                .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
                .clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth)
                .padding(bottom = 16.dp),
        ) {
            // The choices scroll; how the start went and Start stay in view below them.
            Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
                Column(Modifier.padding(horizontal = 16.dp).padding(bottom = 8.dp)) {
                    Text(
                        if (newChannel) "New channel in $projectName" else "New tab in ${channelTitle?.ifBlank { null } ?: "New channel"}",
                        style = MaterialTheme.typography.titleLarge,
                        modifier = Modifier.semantics { heading() },
                    )
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(
                            listOfNotNull(projectName.takeIf { !newChannel }, "on ${computer.ifBlank { "the computer" }}").joinToString(" "),
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        if (!newChannel) channelWorktree?.let { WorktreeChip(it) }
                    }
                }
                if (optionsState.loading && options != null) {
                    LinearProgressIndicator(Modifier.fillMaxWidth().padding(horizontal = 16.dp))
                }

                if (newChannel) {
                    OutlinedTextField(
                        value = shownTitle,
                        onValueChange = { title = channelTitleInput(it) },
                        label = { Text("Name") },
                        placeholder = { Text("Named by its first message") },
                        supportingText = when {
                            channelFixed -> ({ Text("The channel is made; the agent starts in it.") })
                            progress.memory.placeFixed -> ({ Text("Kept as it was, in case the computer made it.") })
                            else -> null
                        },
                        singleLine = true,
                        enabled = !placeFixed,
                        keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences, imeAction = ImeAction.Next),
                        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp).escapeLeavesField(focus),
                    )
                }

                when {
                    options == null && optionsState.error != null -> LoadProblem(optionsState.error!!) { run.load(target.project, worktree, again = true) }
                    options == null -> Row(
                        Modifier.fillMaxWidth().heightIn(min = 56.dp).padding(horizontal = 16.dp).semantics { liveRegion = LiveRegionMode.Polite },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        if (live) {
                            CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                            Spacer(Modifier.width(12.dp))
                            Text("Finding what can start on ${computer.ifBlank { "the computer" }}…", style = MaterialTheme.typography.bodyMedium)
                        } else {
                            Text("Waiting for ${computer.ifBlank { "the computer" }} to connect…", style = MaterialTheme.typography.bodyMedium)
                        }
                    }
                    else -> {
                        optionsState.error?.let { LoadProblem(it) { run.load(target.project, worktree, again = true) } }
                        val shown = resolved!!
                        if (newChannel && (options.offersCheckouts() || shown.checkout != CheckoutChoice.Main)) {
                            SheetSection("Checkout")
                            Column(Modifier.selectableGroup()) {
                                val enabled = !placeFixed
                                SheetChoice("Main checkout", null, shown.checkout == CheckoutChoice.Main, enabled) {
                                    choices = choices.copy(checkout = CheckoutChoice.Main)
                                }
                                val fixedWorktree = (shown.checkout as? CheckoutChoice.Worktree)?.name
                                (options.worktrees + listOfNotNull(fixedWorktree)).distinct().forEach { name ->
                                    SheetChoice(name, "Worktree", shown.checkout == CheckoutChoice.Worktree(name), enabled) {
                                        choices = choices.copy(checkout = CheckoutChoice.Worktree(name))
                                    }
                                }
                                if (options.canCreateWorktrees || shown.checkout == CheckoutChoice.New) {
                                    SheetChoice(
                                        "New worktree", "On a new branch", shown.checkout == CheckoutChoice.New, enabled,
                                        mark = { Icon(DesktopMark.WorktreeAdd, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant) },
                                    ) { choices = choices.copy(checkout = CheckoutChoice.New) }
                                }
                            }
                            if (shown.checkout == CheckoutChoice.New) {
                                val problem = branchProblem(branch)
                                OutlinedTextField(
                                    value = shownBranch,
                                    onValueChange = { branch = it.filterNot(Char::isISOControl) },
                                    label = { Text("Branch") },
                                    placeholder = { Text("fix/totals") },
                                    isError = problem != null,
                                    supportingText = { Text(problem ?: "Made in the project's .worktrees folder") },
                                    singleLine = true,
                                    enabled = !placeFixed,
                                    keyboardOptions = KeyboardOptions(
                                        capitalization = KeyboardCapitalization.None,
                                        autoCorrectEnabled = false,
                                        keyboardType = KeyboardType.Ascii,
                                        imeAction = ImeAction.Next,
                                    ),
                                    modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, bottom = 8.dp).escapeLeavesField(focus),
                                )
                            }
                        }

                        if (shown.providers.isEmpty()) {
                            SheetSection("Agent")
                            SheetHint("No agent can start here. Install one, or turn one on in cagents' settings on ${computer.ifBlank { "the computer" }}.")
                        } else {
                            SheetSection("Kind")
                            Row(
                                Modifier.padding(horizontal = 16.dp).selectableGroup(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                listOf(SessionSurface.Chat, SessionSurface.Terminal).forEach { kind ->
                                    FilterChip(
                                        selected = shown.kind == kind,
                                        onClick = { choices = choices.withKind(kind, options) },
                                        enabled = !agentFixed && kind in shown.kinds,
                                        label = { Text(kindLabel(kind)) },
                                        leadingIcon = {
                                            Icon(if (kind == SessionSurface.Terminal) DesktopMark.Terminal else DesktopMark.Chat, null, Modifier.size(18.dp))
                                        },
                                    )
                                }
                            }

                            SheetSection("Agent")
                            Column(Modifier.selectableGroup()) {
                                shown.providers.forEach { provider ->
                                    val note = provider.surfaces.takeIf { shown.kind != null && shown.kind !in it }
                                        ?.let { "${kindLabel(provider.kinds.first())} only" }
                                    SheetChoice(
                                        provider.label, note, shown.provider == provider, !agentFixed,
                                        mark = if (hasProviderMark(provider.id)) ({ ProviderMark(provider.id, 20.dp) }) else null,
                                    ) { choices = choices.withProvider(provider, options) }
                                }
                            }
                            // What the agent starts on, as the desktop would; sent as shown.
                            shown.provider?.let { provider -> SheetHint("Model: ${provider.modelLabel ?: "${provider.label}'s default"}") }
                            if (progress.memory.agentFixed && !busy) {
                                SheetHint("Kept as it was, in case it started. Trying again finds out without starting a second.")
                            }

                            val modes = shown.provider?.permissionModes.orEmpty()
                            if (modes.isNotEmpty()) {
                                SheetSection("Permissions")
                                Column(Modifier.selectableGroup()) {
                                    // With no mode remembered on the computer, the agent
                                    // starts in the one its own settings choose, as the
                                    // desktop's would; say so rather than select nothing.
                                    val provider = shown.provider
                                    if (provider != null && (shown.permissionMode == null || modes.none { it.id == provider.defaultPermissionMode })) {
                                        SheetChoice(
                                            "${provider.label}'s default",
                                            "As its own settings on ${computer.ifBlank { "the computer" }} choose",
                                            shown.permissionMode == null, !agentFixed,
                                        ) { choices = choices.copy(permissionMode = null) }
                                    }
                                    modes.forEach { mode ->
                                        SheetChoice(mode.label, mode.description.ifEmpty { null }, shown.permissionMode == mode, !agentFixed) {
                                            choices = choices.copy(permissionMode = mode.id)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                SheetSection("First message")
                val promptProblem = promptProblem(prompt)
                OutlinedTextField(
                    value = prompt,
                    onValueChange = {
                        run.prompt = it
                        savedPrompt = it
                    },
                    placeholder = { Text("What should it do?") },
                    isError = promptProblem != null,
                    supportingText = (
                        promptProblem
                            ?: "The app was closed and couldn't keep a message this long. Paste the same one to find out whether the agent started, or start over."
                                .takeIf { lacksPrompt && !busy }
                        )?.let { { Text(it) } },
                    minLines = 3,
                    maxLines = 8,
                    // Fixed only once the agent may have been asked for with it.
                enabled = !busy && (!progress.memory.agentUnsure || lacksPrompt),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp).escapeLeavesField(focus),
                )
            }

            progress.error?.let { message ->
                // Capped, so a long message leaves room for the field being edited above.
                Surface(
                    color = MaterialTheme.colorScheme.errorContainer,
                    contentColor = MaterialTheme.colorScheme.onErrorContainer,
                    shape = RoundedCornerShape(12.dp),
                    modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 12.dp).heightIn(max = 120.dp),
                ) {
                    Text(
                        message,
                        style = MaterialTheme.typography.bodyMedium,
                        modifier = Modifier.verticalScroll(rememberScrollState()).padding(12.dp).semantics { liveRegion = LiveRegionMode.Polite },
                    )
                }
            }

            Button(
                onClick = start,
                enabled = canStart,
                modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 16.dp).heightIn(min = 48.dp),
            ) {
                if (busy || started != null) {
                    CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp, color = LocalContentColor.current)
                    Spacer(Modifier.width(12.dp))
                    Text("Starting…")
                } else {
                    Text(if (progress.error != null) "Try again" else "Start")
                }
            }
            // What may have been made can be left behind, when it can't be found or finished.
            if (progress.error != null && mayHaveMade && !busy && started == null) {
                TextButton(
                    onClick = { confirmStartOver = true },
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp).heightIn(min = 48.dp),
                ) { Text("Start over") }
            }
            // Under way, the request answers or fails by itself; "once connected" would contradict "Starting…".
            if (!live && !busy && started == null) {
                Text(
                    "You can start once ${computer.ifBlank { "the computer" }} is connected.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
                )
            }
        }
    }

    val where = computer.ifBlank { "the computer" }
    val (leaveText, startOverText) = when {
        progress.memory.agentFixed -> Pair(
            "On $where, the agent may have started. If you leave, look for it in the project before starting again, or you may start a second.",
            "On $where, the agent may have started. Starting over asks for a new one, so if the first did start, you'll have two.",
        )
        progress.memory.madeChannel != null -> Pair(
            "The channel is made on $where. If you leave, it stays in the project, empty.",
            "The channel is made on $where. Starting over adds another; the first stays, empty.",
        )
        else -> Pair(
            "On $where, the channel may have been made. If you leave, look for it in the project before starting again.",
            "On $where, the channel may have been made. Starting over adds a new one, so you may have two.",
        )
    }
    if (confirmLeave) {
        AlertDialog(
            onDismissRequest = { confirmLeave = false },
            title = { Text("Leave this start?") },
            text = { Text(leaveText) },
            confirmButton = {
                TextButton(onClick = {
                    confirmLeave = false
                    leave()
                }) { Text("Leave") }
            },
            dismissButton = { TextButton(onClick = { confirmLeave = false }) { Text("Stay") } },
        )
    }
    if (confirmStartOver) {
        AlertDialog(
            onDismissRequest = { confirmStartOver = false },
            title = { Text("Start over?") },
            text = { Text(startOverText) },
            confirmButton = {
                TextButton(onClick = {
                    confirmStartOver = false
                    run.startOver()
                }) { Text("Start over") }
            },
            dismissButton = { TextButton(onClick = { confirmStartOver = false }) { Text("Cancel") } },
        )
    }
}

/** Why what can start couldn't be found out, with a way to ask again. */
@Composable
private fun LoadProblem(message: String, onRetry: () -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
    ) {
        Row(Modifier.padding(start = 12.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(
                message,
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.weight(1f).padding(vertical = 8.dp).semantics { liveRegion = LiveRegionMode.Polite },
            )
            TextButton(onClick = onRetry) { Text("Try again", color = LocalContentColor.current) }
        }
    }
}

/**
 * An empty channel's way to start something in it: a chat, or an agent in
 * a terminal, each opening the New tab sheet preset to that kind.
 */
@Composable
internal fun StartInChannel(onStart: (SessionSurface) -> Unit) {
    Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
        Button(onClick = { onStart(SessionSurface.Chat) }) {
            Icon(DesktopMark.Chat, null, Modifier.size(18.dp))
            Spacer(Modifier.width(8.dp))
            Text("New chat")
        }
        OutlinedButton(onClick = { onStart(SessionSurface.Terminal) }) {
            Icon(DesktopMark.Terminal, null, Modifier.size(18.dp))
            Spacer(Modifier.width(8.dp))
            Text("New terminal agent")
        }
    }
}
