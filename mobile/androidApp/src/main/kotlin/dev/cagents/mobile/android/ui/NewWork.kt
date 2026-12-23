package dev.cagents.mobile.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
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
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Computer
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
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
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.KeptStart
import dev.cagents.mobile.android.data.StartsUnderWay
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.Checkout
import dev.cagents.mobile.client.CheckoutChoice
import dev.cagents.mobile.client.ModelPick
import dev.cagents.mobile.client.ResolvedStart
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.client.StartFailed
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.StartRequest
import dev.cagents.mobile.client.StartStep
import dev.cagents.mobile.client.Started
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.client.automaticAccountDetail
import dev.cagents.mobile.client.automaticAccountLabel
import dev.cagents.mobile.client.automaticAccountProblem
import dev.cagents.mobile.client.branchProblem
import dev.cagents.mobile.client.changes
import dev.cagents.mobile.client.channelTitleInput
import dev.cagents.mobile.client.choice
import dev.cagents.mobile.client.defaultReasoningLabel
import dev.cagents.mobile.client.fixedTo
import dev.cagents.mobile.client.kinds
import dev.cagents.mobile.client.missing
import dev.cagents.mobile.client.modelRows
import dev.cagents.mobile.client.offersCheckouts
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.client.reasoningLabel
import dev.cagents.mobile.client.standing
import dev.cagents.mobile.client.startAttachmentsHint
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.MAX_UPLOAD_IMAGES
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import dev.cagents.mobile.protocol.WorkOptions
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/**
 * A New chat sheet to show: a new channel in [project], which the sheet asks
 * for where nothing says which, or with [channel] a new agent in that
 * channel, preset to [kind] when the person asked for one. [sheet] tells one
 * opening of the sheet from the next, so its retries keep their IDs and a
 * new opening starts afresh.
 */
internal data class NewWorkTarget(
    val sheet: String,
    val project: String?,
    val channel: String? = null,
    val kind: SessionSurface? = null,
    /** The computer it starts on, by its ID. */
    val computer: String = "",
) {
    /**
     * What its first message is kept as while it isn't sent, beside the
     * conversations' own drafts: one for a new channel, whichever project it
     * ends up in, and one for each channel an agent is added to.
     */
    val draft: String get() = if (channel == null) "new-chat" else "new-chat/$channel"

    companion object {
        fun of(project: String?, channel: String? = null, kind: SessionSurface? = null, computer: String) =
            NewWorkTarget(UUID.randomUUID().toString(), project, channel, kind, computer)

        val Saver: Saver<NewWorkTarget?, Any> = listSaver(
            save = { target -> target?.let { listOf(it.sheet, it.project.orEmpty(), it.channel.orEmpty(), it.kind?.wire.orEmpty(), it.computer) }.orEmpty() },
            restore = { saved ->
                if (saved.size < 4) {
                    null
                } else {
                    NewWorkTarget(
                        saved[0], saved[1].ifEmpty { null }, saved[2].ifEmpty { null },
                        SessionSurface.entries.firstOrNull { it.wire == saved[3] && it != SessionSurface.Unknown },
                        saved.getOrNull(4).orEmpty(),
                    )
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

/**
 * Where a chat not asked for in any one project starts: the project the
 * phone [last] started one in, or the only one of [projects]. Otherwise
 * null, for the person to choose.
 */
internal fun projectToStartIn(last: String?, projects: List<String>): String? = last?.takeIf { it in projects } ?: projects.singleOrNull()

/** Where an agent would work, whose options were asked for: a project's main checkout, or its [worktree]. */
internal data class OptionsPlace(val project: String, val worktree: String?)

/**
 * What the computer offers the sheet: what last loaded for [place]'s
 * project, whether more is loading, and why it couldn't.
 */
internal data class OptionsState(
    val place: OptionsPlace? = null,
    val options: WorkOptions? = null,
    val loading: Boolean = false,
    val error: String? = null,
) {
    /** Whether [options] are what can start in [project], or its [worktree], itself. */
    fun answers(project: String?, worktree: String?): Boolean =
        options != null && !loading && error == null && place?.project == project && place?.worktree == worktree
}

/** What an agent can start with where it will work, loaded as a sheet asks. */
internal class StartOptions(
    private val scope: CoroutineScope,
    private val loadOptions: suspend (project: String, worktree: String?) -> WorkOptions,
    private val describe: (Exception) -> String,
) {
    private val _state = MutableStateFlow(OptionsState())
    val state: StateFlow<OptionsState> = _state.asStateFlow()

    private var loading: Job? = null

    /**
     * Loads what can start in [project], or its [worktree], unless that is
     * loaded or loading already; [again] asks afresh, as after a failure.
     * Meanwhile what another of the project's checkouts offers stays, but
     * never another project's.
     */
    fun load(project: String, worktree: String?, again: Boolean = false) {
        val place = OptionsPlace(project, worktree)
        if (!again && place == _state.value.place && _state.value.error == null) return
        loading?.cancel()
        _state.update { OptionsState(place, it.options.takeIf { _ -> it.place?.project == project }, loading = true) }
        loading = scope.launch {
            val loaded = try {
                loadOptions(project, worktree)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                _state.update { it.copy(loading = false, error = describe(e)) }
                return@launch
            }
            _state.value = OptionsState(place, loaded)
        }
    }

    /** Asks afresh for what was last loaded, whose choices the computer may have changed since. */
    fun reload() {
        val place = _state.value.place ?: return
        load(place.project, place.worktree, again = true)
    }

    fun close() {
        loading?.cancel()
    }
}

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
    /** How much of the first message's files the computer has, from 0 to 1, while they go ahead of it. */
    val filesSent: Float? = null,
)

/**
 * One opening of the sheet, held by [NewWorkRuns] so rotation keeps it:
 * what can start there, and the start under way with the IDs its retries
 * reuse; see [WorkStarter].
 */
internal class NewWorkRun(
    val sheet: String,
    /** Keeps the first message until it is sent, as a conversation's draft is kept. */
    private val keeper: DraftKeeper,
    drafts: Drafts,
    private val scope: CoroutineScope,
    private val starter: WorkStarter,
    /** Why the last start failed, as it was kept while the app was ended. */
    restoredError: String?,
    /** A start that went through as the app was ended, so its message may still be kept as the draft. */
    finished: StartMemory? = null,
    /** What can start there. */
    val options: StartOptions,
    private val describe: (StartFailed) -> String,
    private val onStarted: (Started, label: String) -> Unit,
    /** Keeps what the start holds, and the error showing, where it outlives the app; see [StartsUnderWay]. */
    private val keep: suspend (StartMemory, error: String?) -> Unit,
) {
    /** The first message being written. */
    var input by mutableStateOf(TextFieldValue())
    val prompt: String get() = input.text

    /** The photos and files going with it. */
    val attached = Attachments(drafts, scope, restored = { restored })
    private val draft: Draft get() = Draft(prompt, attached.images, files = attached.files)

    /** Whether the message kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** The choice whose list is open in the sheet's place: across a rotation, but not the app being ended. */
    var picking by mutableStateOf<Picking?>(null)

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
        starter.onFiles = { sent -> _progress.update { it.copy(filesSent = sent) } }
    }

    private val drafting = scope.launch {
        val kept = keeper.restore()
        if (_progress.value.started != null) return@launch sent()
        if (finished?.sent(kept.text, kept.images, kept.files.map(drafts::outgoing)) == true) {
            sent()
        } else {
            input = TextFieldValue(kept.text, TextRange(kept.text.length))
            attached.restore(kept)
        }
        restored = true
        snapshotFlow { draft }.collect(keeper::edited)
    }

    /** Writes the message now rather than once typing pauses, unless it has been sent. */
    fun keepDraft() {
        if (restored && _progress.value.started == null) keeper.keep(draft)
    }

    /**
     * Takes [text], and [with] it photos and files, meant for a chat
     * elsewhere, after any message already kept here. False, leaving it all
     * where it was, when this message is already on its way or may have been
     * sent, or can't take that much.
     */
    suspend fun take(text: String, with: Attachments? = null): Boolean {
        snapshotFlow { restored || _progress.value.started != null }.first { it }
        if (_progress.value.run { busy || started != null || memory.agentFixed }) return false
        if (with != null && !attached.takeFrom(with)) return false
        val all = listOf(prompt.trimEnd(), text).filter(String::isNotBlank).joinToString("\n\n")
        input = TextFieldValue(all, TextRange(all.length))
        keepDraft()
        return true
    }

    /** What was written went on to another computer's chat: it is no draft here any more. */
    fun handedOver() {
        input = TextFieldValue()
        attached.clear()
        keepDraft()
    }

    /** The message went with the agent it started: it is no draft any more. */
    private fun sent() = keeper.keep(Draft())

    private var starting: Job? = null

    /** Stops the start while its files are still on their way, before anything is made; the message stays. */
    fun stopFiles() {
        if (_progress.value.filesSent != null) starting?.cancel()
    }

    /** Starts [request], once at a time; [label] names what starts while it does. */
    fun start(request: StartRequest, label: String) {
        if (_progress.value.busy || _progress.value.started != null) return
        _progress.update { it.copy(busy = true, error = null) }
        attached.dismissError()
        starting = scope.launch {
            try {
                val started = starter.start(request)
                onStarted(started, label)
                _progress.value = StartProgress(memory = starter.memory, started = started)
                sent()
            } catch (e: StartFailed) {
                // Refused now, an agent asked for before may still have started.
                val stillUnsure = !e.uncertain && starter.memory.agentFixed
                failed(if (stillUnsure) "${describe(e)} $EARLIER_MAY_HAVE_STARTED" else describe(e))
                // Refused for what the sheet showed, such as a default set since it opened.
                if (!e.uncertain && e.step == StartStep.Agent) options.reload()
            } catch (e: CancellationException) {
                _progress.update { it.copy(busy = false, memory = starter.memory, filesSent = null) }
                throw e
            } catch (e: Exception) {
                failed(e.message ?: "That didn't work.")
            }
        }
    }

    private suspend fun failed(error: String) {
        // Kept first: once the sheet can close, nothing of it is written after it is forgotten.
        keep(starter.memory, error)
        _progress.value = StartProgress(error = error, memory = starter.memory)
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

    /** Does [then] once no photo or file is still being read into the message. */
    fun onceRead(then: () -> Unit) {
        scope.launch {
            snapshotFlow { attached.reading }.first { !it }
            then()
        }
    }

    /** The sheet closed: a message not sent stays for the next one. */
    fun close() {
        keepDraft()
        drafting.cancel()
        options.close()
    }
}

/**
 * The New chat sheets' runs. A first message not sent yet has one, whichever
 * sheets show it: a start under way that a notification took the person away
 * from shows in the next sheet with that message, rather than a second being
 * asked for.
 */
internal class NewWorkRuns(
    private val starts: StartsUnderWay,
    /**
     * Makes a sheet's run from what a start kept before the app was ended,
     * or from one that went through then; it keeps what it holds with the
     * last argument.
     */
    private val make: (NewWorkTarget, KeptStart?, finished: StartMemory?, keep: suspend (StartMemory, String?) -> Unit) -> NewWorkRun,
) {
    private class Held(val run: NewWorkRun, val draft: String, val sheets: MutableSet<String>) {
        /** No sheet shows it any more: it goes once what was added to its message has been read. */
        var leaving = false
    }

    private val held = mutableListOf<Held>()

    /**
     * What [target]'s sheet has loaded and started on [computer]; the same
     * run while the sheet stays open. A sheet back after the app was ended
     * carries on from what its start kept, as does a new one showing the
     * message of a start the app was ended in the middle of.
     */
    fun open(target: NewWorkTarget, computer: String): NewWorkRun {
        val sheet = target.sheet
        val draft = StartsUnderWay.draftKey(computer, target.draft)
        // One that went through waits for its own sheet to come back and open it.
        val shown = held.firstOrNull { sheet in it.sheets }
            ?: held.firstOrNull { it.draft == draft && it.run.progress.value.started == null }?.also {
                it.sheets += sheet
                it.run.picking = null
            }
        // The rest go once nothing of theirs is only in memory.
        held.filter { it !== shown && it.run.progress.value.run { !busy && started == null } }.forEach {
            letGo(it)
        }
        if (shown != null) {
            shown.leaving = false
            return shown.run
        }
        val own = starts.read(sheet)
        val left = if (own == null) starts.takeOver(draft, sheet, held.mapTo(mutableSetOf()) { it.run.sheet }) else null
        // One that went through is among the chats already; there is only its message to let go.
        val finished = left?.memory?.takeIf { it.started != null }
        if (finished != null) starts.forget(sheet)
        val run = make(target, own ?: left?.takeIf { finished == null }, finished) { memory, error -> starts.write(sheet, draft, memory, error) }
        held += Held(run, draft, mutableSetOf(sheet))
        return run
    }

    /** [sheet] closed: what it loaded is let go. A start under way still finishes. */
    fun close(sheet: String) {
        starts.forget(sheet)
        val closed = held.firstOrNull { sheet in it.sheets } ?: return
        closed.sheets.forEach(starts::forget)
        letGo(closed)
    }

    /**
     * Closes [gone]'s run, once the photos and files being read into its
     * message are in the draft it keeps: a camera's photo is nowhere else.
     * A sheet opened on that message meanwhile takes the run over.
     */
    private fun letGo(gone: Held) {
        if (!gone.run.attached.reading) {
            held -= gone
            gone.run.close()
        } else if (!gone.leaving) {
            gone.leaving = true
            gone.run.onceRead { if (gone.leaving && gone in held) letGo(gone) }
        }
    }
}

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
            choices.account.orEmpty(),
            // Whether a model was chosen, since the provider's own default is a choice too.
            if (choices.model != null) "chosen" else "",
            choices.model?.model.orEmpty(),
            choices.model?.reasoning.orEmpty(),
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
            account = saved[4].ifEmpty { null },
            model = if (saved[5].isEmpty()) null else ModelPick(saved[6].ifEmpty { null }, saved[7].ifEmpty { null }),
        )
    },
)

/** What is open in the sheet's place: the list of one of its choices, or, as [More], the choices that aren't on the sheet itself. */
internal enum class Picking {
    Attach, Project, Agent, More, Computer, Checkout, Account, Model, Effort, Permissions;

    /** Where Back goes from here; null for the sheet. */
    val from: Picking? get() = when (this) {
        Attach, Project, Agent, More -> null
        Computer, Checkout, Account, Model, Effort, Permissions -> More
    }
}

/** What a kind of agent is called in the sheet. */
private fun kindLabel(kind: SessionSurface): String = if (kind == SessionSurface.Terminal) "Terminal agent" else "Chat"

/**
 * Starting an agent, as the desktop's new chat does: its project and which
 * agent, over the first message, which Send starts it with. Whatever else
 * can be chosen starts as the computer has it, and is behind one button,
 * which names what the person changed and what has to be chosen before
 * anything starts. The message is written in the same field as a
 * conversation's, dictation included. What the computer offers loads as the
 * sheet opens, and again for each project and checkout chosen, since what
 * may run can differ between them; the message can be written meanwhile.
 * Everything typed stays across rotation and a failed attempt; a retry
 * carries on with the same IDs, so nothing is made twice.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun NewWorkSheet(
    vm: MainViewModel,
    target: NewWorkTarget,
    /** The channel's title, for a new agent in it. */
    channelTitle: String? = null,
    /** The worktree the channel works in, for a new agent in it. */
    channelWorktree: String? = null,
    /** The computers it could start on instead; empty when there is no choice. */
    computers: List<Standing> = emptyList(),
    onComputer: (String) -> Unit = {},
    onStarted: (Started) -> Unit,
    onDismiss: () -> Unit,
) {
    val link by vm.link.collectAsStateWithLifecycle()
    val where by vm.name.collectAsStateWithLifecycle()
    val live = link.live
    // The message, and what the start holds between presses, are kept by the run, outliving the app.
    val run = remember(vm, target.sheet) { vm.newWork(target) }
    // The sheet stays open as it goes on with another computer's.
    val latestRun by rememberUpdatedState(run)
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { run.keepDraft() }
    val optionsState by run.options.state.collectAsStateWithLifecycle()
    val progress by run.progress.collectAsStateWithLifecycle()
    val newChannel = target.channel == null

    var chosenProject by rememberSaveable(target.sheet) { mutableStateOf(target.project) }
    var title by rememberSaveable(target.sheet) { mutableStateOf("") }
    var branch by rememberSaveable(target.sheet) { mutableStateOf("") }
    val prompt = run.prompt
    var choices by rememberSaveable(target.sheet, stateSaver = ChoicesSaver) { mutableStateOf(StartChoices(kind = target.kind)) }
    val remote by vm.remote.collectAsStateWithLifecycle()

    // While the channel or agent may have been made, the sheet shows what a retry asks for again.
    val fixedPlace = progress.memory.place
    val projects = link.projects.orEmpty()
    // One closed on the computer since can't take a new channel: another is chosen.
    val project = fixedPlace?.project
        ?: chosenProject?.takeIf { id -> !newChannel || link.projects == null || projects.any { it.id == id } }
    // Until the computer has named its projects, back after the app was ended, there is none to show.
    val projectName = if (link.projects == null) "Project" else project?.let { id -> projects.firstOrNull { it.id == id }?.name?.ifBlank { null } ?: "Untitled project" }
    val options = optionsState.options.takeIf { optionsState.place?.project == project }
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
            CheckoutChoice.New -> progress.memory.worktrees.firstOrNull { it.project == project && it.branch == shownBranch }?.name
        }
    } else {
        channelWorktree
    }
    LaunchedEffect(run, live, project, worktree) { if (live && project != null) run.options.load(project, worktree) }

    val started = progress.started
    // A new worktree was just asked for, whose branch takes the keyboard as its field shows, but not again after each list.
    var namesBranch by remember { mutableStateOf(false) }
    val latestStarted by rememberUpdatedState(onStarted)
    val latestDismiss by rememberUpdatedState(onDismiss)
    LaunchedEffect(started) {
        if (started != null) {
            project?.let(vm::startedIn)
            latestStarted(started)
            vm.closeNewWork(target.sheet)
            latestDismiss()
        }
    }

    // What another app shared goes to a sheet or chat of its own. This one's message stays, as when a notification opens another.
    LaunchedEffect(target.sheet) { vm.sharedOpened.collect { if (it != target.sheet) latestDismiss() } }

    val busy = progress.busy
    val latestBusy by rememberUpdatedState(busy || started != null)
    // Once something may have been made, leaving forgets the IDs that would find it again.
    val mayHaveMade = progress.memory.placeFixed || progress.memory.agentFixed
    val latestMayHaveMade by rememberUpdatedState(mayHaveMade)
    var confirmLeave by rememberSaveable { mutableStateOf(false) }
    var confirmStartOver by rememberSaveable(target.sheet) { mutableStateOf(false) }
    val sheetState = rememberModalBottomSheetState(
        skipPartiallyExpanded = true,
        // While a start is under way the sheet stays, to say how it went.
        confirmValueChange = { value ->
            when {
                value != SheetValue.Hidden -> true
                latestBusy -> false
                // A tap or swipe away from a list goes to the sheet, not out of it.
                latestRun.picking != null -> {
                    latestRun.picking = null
                    false
                }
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
    val attached = run.attached
    val request = {
        project?.let { resolved?.request(it, target.channel, shownTitle, shownBranch, run.prompt, attached.images, attached.outgoing) }
    }
    val startsWithFiles = !remote.lacks(Feature.StartAttachments)
    // They live with the sheet rather than its list, so their answer outlasts it.
    val photos = rememberPhotoSources(attached, MAX_UPLOAD_IMAGES, attached::say)
    val chooseFiles = rememberFilePicker(attached, MAX_UPLOAD_IMAGES, attached::say)
    // Ended mid-start before the message could be kept, a retry needs it again.
    val lacksPrompt = run.restored && progress.memory.lacksPrompt(prompt, attached.images, attached.outgoing)
    // The message is fixed only once the agent may have been asked for with it.
    val writable = !busy && (!progress.memory.agentUnsure || lacksPrompt)
    val canStart = live && !busy && started == null && optionsState.answers(project, worktree) &&
        !attached.reading && (attached.isEmpty || startsWithFiles) && request() != null
    val focus = LocalFocusManager.current
    val scroll = rememberScrollState()
    val field = remember { FocusRequester() }
    // Ready to write at once, as the desktop's is, once there is a project to work in.
    var opened by rememberSaveable(target.sheet) { mutableStateOf(false) }
    val dictating = rememberDictating(run, { run.input }) { run.input = it }
    val pick = { what: Picking ->
        dictating.stop()
        focus.clearFocus()
        run.picking = what
    }
    val start = {
        if (canStart) {
            dictating.stop()
            focus.clearFocus()
            request()?.let { run.start(it, resolved?.provider?.label ?: "the agent") }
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
        // The keyboard and navigation bar, which the sheet's own insets leave to its content.
        val content = Modifier
            .keepSheetInView(sheetState)
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
            .clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth)
            .padding(bottom = 16.dp)
        // A list that no longer applies, as once a start is under way, gives way to the sheet.
        // Added after the sheet's own, this is asked first, so Back out of a list goes to the sheet.
        BackHandler(enabled = run.picking != null) { run.picking = run.picking?.from }
        val back = { run.picking = run.picking?.from }
        val open = run.picking?.takeIf { when (it) {
                Picking.Attach -> writable
                Picking.Computer -> computers.isNotEmpty() && !placeFixed && !agentFixed
                Picking.Project, Picking.Checkout -> !placeFixed
                Picking.More -> !placeFixed || !agentFixed
                else -> !agentFixed
            } }
        LaunchedEffect(open) { run.picking = open }
        if (open == Picking.Computer) {
            ComputerPicker(
                computers, target.computer,
                onChoose = {
                    // The sheet goes on with that computer's projects and agents, so it is the sheet that shows.
                    run.picking = null
                    onComputer(it)
                },
                onBack = back, content,
            )
            return@ModalBottomSheet
        }
        if (open == Picking.Attach) {
            Column(content.verticalScroll(rememberScrollState())) {
                PageTitle("Add to the message") { run.picking = null }
                AddActions(
                    attached, MAX_UPLOAD_IMAGES, files = true, enabled = true, photos,
                    chooseFiles = chooseFiles, onChosen = { run.picking = null },
                )
            }
            return@ModalBottomSheet
        }
        if (open == Picking.Project) {
            ProjectPicker(
                projects, project,
                onChoose = {
                    // A checkout is one project's own.
                    if (it != chosenProject) choices = choices.copy(checkout = CheckoutChoice.Main)
                    chosenProject = it
                },
                onBack = { run.picking = null },
                content,
            )
            return@ModalBottomSheet
        }
        if (open != null && open != Picking.More && options != null && resolved != null) {
            CompositionLocalProvider(LocalClockAhead provides link.clockAhead) {
                StartPicker(open, options, resolved, choices, where, onChoose = {
                    if (it.checkout == CheckoutChoice.New && choices.checkout != it.checkout) namesBranch = true
                    choices = it
                }, onBack = back, content)
            }
            return@ModalBottomSheet
        }
        if (open == Picking.More) {
            MoreChoices(
                resolved, options, where,
                computers = newChannel && computers.isNotEmpty(),
                newChannel = newChannel,
                channelWorktree = channelWorktree,
                title = shownTitle,
                onTitle = { title = channelTitleInput(it) },
                branch = shownBranch,
                onBranch = { branch = it.filterNot(Char::isISOControl) },
                namesBranch = namesBranch,
                onNamingBranch = { namesBranch = false },
                placeFixed = placeFixed,
                agentFixed = agentFixed,
                loading = optionsState.loading,
                choosesModel = !remote.lacks(Feature.StartChoices),
                onKind = { kind -> options?.let { choices = choices.withKind(kind, it) } },
                pick = pick,
                onBack = back,
                modifier = content,
            )
            return@ModalBottomSheet
        }
        LaunchedEffect(run.restored) {
            if (!opened && run.restored && project != null) {
                opened = true
                runCatching { field.requestFocus() }
            }
        }
        Column(content.verticalScroll(scroll)) {
            val kind = resolved?.kind ?: choices.kind
            Column(Modifier.padding(horizontal = 16.dp).padding(bottom = 4.dp)) {
                Text(
                    if (kind == SessionSurface.Terminal) "New terminal agent" else "New chat",
                    style = MaterialTheme.typography.titleLarge,
                    modifier = Modifier.semantics { heading() },
                )
                Text(
                    if (newChannel) "On $where" else "In ${channelTitle?.ifBlank { null } ?: "New channel"}, on $where",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            // What it works in and who does it, above the composer, as on the desktop.
            FlowRow(Modifier.padding(horizontal = 8.dp), itemVerticalAlignment = Alignment.CenterVertically) {
                val folder = @Composable { ScopeMark(DesktopMark.Folder) }
                if (newChannel) {
                    Scope("Project", projectName ?: "Choose a project", !placeFixed, folder) { pick(Picking.Project) }
                } else {
                    Scope("Project", projectName ?: "Untitled project", enabled = null, folder) {}
                }
                if (resolved != null && resolved.providers.isNotEmpty()) {
                    val provider = resolved.provider
                    Scope(
                        "Agent", provider?.label ?: "Choose an agent", !agentFixed,
                        mark = { if (provider != null && hasProviderMark(provider.id)) ProviderMark(provider.id, 18.dp) else ScopeMark(DesktopMark.Chat) },
                    ) { pick(Picking.Agent) }
                }
                MoreButton(
                    changes = if (options != null && resolved != null) resolved.changes(options, shownTitle, shownBranch) else listOfNotNull(shownTitle.trim().ifEmpty { null }),
                    missing = resolved?.missing(shownBranch),
                    enabled = !placeFixed || !agentFixed,
                ) { pick(Picking.More) }
            }
            if (newChannel && placeFixed && !busy) {
                Hint(if (channelFixed) "The channel is made; the agent starts in it." else "Kept as it was, in case the computer made it.")
            }

            // Above the message, so the field keeps its place over the keyboard as this shows.
            resolved?.replaced?.takeIf { it.isNotEmpty() }?.let { StandIns(it) }
            // By the composer, so it is in view with what to do about it.
            progress.error?.let { message ->
                SheetProblem(message)
                // What may have been made can be left behind, when it can't be found or finished.
                Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp), horizontalArrangement = Arrangement.End) {
                    if (mayHaveMade && !busy && started == null) {
                        TextButton(onClick = { confirmStartOver = true }) { Text("Start over") }
                    }
                    TextButton(onClick = start, enabled = canStart) { Text("Try again") }
                }
            }
            val starting = busy || started != null
            val promptProblem = promptProblem(prompt, attached = !attached.isEmpty)
            val terminal = kind == SessionSurface.Terminal
            Column(Modifier.padding(horizontal = 12.dp)) {
                if (attached.images.isNotEmpty() || attached.preparing > 0) {
                    PhotoStrip(attached.images, attached.preparing, removable = writable, onRemove = attached::remove)
                }
                if (attached.files.isNotEmpty() || attached.preparingFiles > 0) {
                    FileStrip(attached.files, attached.preparingFiles, removable = writable, onRemove = attached::remove)
                }
            }
            when {
                attached.isEmpty -> Unit
                terminal -> Hint("Photos and files go with a chat. Choose Chat under More, or remove them to start.")
                !startsWithFiles -> Hint(startAttachmentsHint(where))
            }
            progress.filesSent?.let { SendingFiles(it, onCancel = run::stopFiles) }
            attached.error?.let { Note(it, error = true, onDismiss = attached::dismissError) }
            DictationStatus(dictating)
            // A terminal agent's first message is typed for it, so it is words alone.
            val adds = !terminal
            Row(Modifier.padding(start = if (adds) 4.dp else 12.dp, end = 8.dp, top = 4.dp), verticalAlignment = Alignment.Bottom) {
                if (adds) {
                    IconButton(
                        onClick = { if (startsWithFiles) pick(Picking.Attach) else attached.say(startAttachmentsHint(where)) },
                        enabled = writable && run.restored,
                    ) {
                        Icon(
                            Icons.Outlined.Add, if (startsWithFiles) "Add photos or files" else "Add photos or files, needs a newer cagents on $where",
                            tint = LocalContentColor.current.let { if (startsWithFiles) it else it.copy(alpha = 0.6f * it.alpha) },
                        )
                    }
                }
                MessageField(
                    value = run.input,
                    onValueChange = { run.input = it },
                    placeholder = "What should it do?",
                    dictating = dictating,
                    readOnly = !run.restored,
                    enabled = writable,
                    isError = promptProblem != null,
                    minLines = 2,
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                    modifier = Modifier.weight(1f).focusRequester(field),
                )
                Spacer(Modifier.width(6.dp))
                if (starting) {
                    Box(Modifier.size(48.dp).semantics {
                        contentDescription = "Starting"
                        liveRegion = LiveRegionMode.Polite
                    }, Alignment.Center) {
                        CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp)
                    }
                } else {
                    SendButton(SendMode.Send, enabled = canStart, others = emptyList(), onStop = null) { start() }
                }
            }
            (
                promptProblem
                    ?: "The app was closed before it could keep the first message. Write the same one to find out whether the agent started, or start over."
                        .takeIf { lacksPrompt && !busy }
                )?.let { Note(it, error = promptProblem != null) }

            Spacer(Modifier.height(4.dp))
            val reload = { project?.let { run.options.load(it, worktree, again = true) } }
            // The checkout may be why, such as a worktree removed since.
            val fromMain = { choices = choices.copy(checkout = CheckoutChoice.Main) }.takeIf { newChannel && !placeFixed && worktree != null }
            when {
                project == null -> Hint("Choose a project for this chat, then send.")
                options == null && optionsState.error != null -> LoadProblem(optionsState.error!!, fromMain) { reload() }
                options == null -> Row(
                    Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(horizontal = 16.dp).semantics { liveRegion = LiveRegionMode.Polite },
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (live) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                        Spacer(Modifier.width(12.dp))
                        Text("Finding what can start on $where…", style = MaterialTheme.typography.bodyMedium)
                    } else {
                        Text("Waiting for $where to connect…", style = MaterialTheme.typography.bodyMedium)
                    }
                }
                resolved == null || resolved.providers.isEmpty() ->
                    Hint("No agent can start here. Install one, or turn one on in cagents' settings on $where.")
                else -> {
                    CompositionLocalProvider(LocalClockAhead provides link.clockAhead) {
                        AccountHints(resolved)
                    }
                    if (progress.memory.agentFixed && !busy) {
                        Hint("Kept as it was, in case it started. Trying again finds out without starting a second.")
                    }
                }
            }
            if (options != null) {
                optionsState.error?.let { LoadProblem(it, fromMain) { reload() } }
                if (optionsState.loading) LinearProgressIndicator(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp))
            }
            // Under way, the request answers or fails by itself; "once connected" would contradict "Starting".
            if (!live && options != null && !starting) Hint("You can start once $where is connected.")
        }
    }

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

/**
 * What an agent works in, or which it is, as the desktop's row above its
 * composer has it: a mark, a name and an arrow, with nothing around them.
 * [enabled] is null for one that says so without being a choice.
 */
@Composable
private fun Scope(label: String, value: String, enabled: Boolean?, mark: @Composable () -> Unit, onClick: () -> Unit) {
    val color = MaterialTheme.colorScheme.onSurfaceVariant.let { if (enabled == false) it.copy(alpha = 0.38f) else it }
    Row(
        Modifier
            .clip(RoundedCornerShape(8.dp))
            .then(if (enabled == null) Modifier else Modifier.clickable(enabled = enabled, role = Role.DropdownList, onClick = onClick))
            .heightIn(min = 48.dp)
            .padding(horizontal = 8.dp)
            .clearAndSetSemantics { contentDescription = "$label: $value" },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CompositionLocalProvider(LocalContentColor provides color) {
            mark()
            Spacer(Modifier.width(6.dp))
            Text(
                value,
                style = MaterialTheme.typography.labelLarge,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false),
            )
            if (enabled != null) ScopeMark(Icons.Outlined.KeyboardArrowDown)
        }
    }
}

@Composable
private fun ScopeMark(icon: ImageVector) = Icon(icon, null, Modifier.size(18.dp))

/** Opens every other choice. It says what was [changed][changes] there, or, before anything can start, what is [missing]. */
@Composable
private fun MoreButton(changes: List<String>, missing: String?, enabled: Boolean, onOpen: () -> Unit) {
    val value = missing ?: changes.joinToString(" · ").ifEmpty { "More" }
    TextButton(
        onClick = onOpen,
        enabled = enabled,
        contentPadding = PaddingValues(horizontal = 8.dp),
        colors = if (missing != null) ButtonDefaults.textButtonColors() else ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.onSurfaceVariant),
        modifier = Modifier.heightIn(min = 48.dp).semantics {
            contentDescription = when {
                missing != null -> "More: $missing"
                changes.isEmpty() -> "More choices"
                else -> "More choices: ${changes.joinToString()}"
            }
        },
    ) {
        ScopeMark(Icons.Outlined.Tune)
        Spacer(Modifier.width(6.dp))
        Text(value, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.clearAndSetSemantics {})
    }
}

/**
 * Everything about a start that isn't on the sheet: what it is now, each
 * opening the list of what else it can be with [pick]. A computer that can't
 * take a choice still says what would start.
 */
@Composable
private fun MoreChoices(
    /** Null, as [options] is, until the computer has said what can start. */
    shown: ResolvedStart?,
    options: WorkOptions?,
    where: String,
    /** Whether there is another to start on. */
    computers: Boolean,
    newChannel: Boolean,
    channelWorktree: String?,
    title: String,
    onTitle: (String) -> Unit,
    branch: String,
    onBranch: (String) -> Unit,
    /** Whether the branch is what to write now; [onNamingBranch] once its field has the keyboard. */
    namesBranch: Boolean,
    onNamingBranch: () -> Unit,
    placeFixed: Boolean,
    agentFixed: Boolean,
    loading: Boolean,
    choosesModel: Boolean,
    onKind: (SessionSurface) -> Unit,
    pick: (Picking) -> Unit,
    onBack: () -> Unit,
    modifier: Modifier,
) {
    val focus = LocalFocusManager.current
    Column(modifier.verticalScroll(rememberScrollState())) {
        PageTitle("More", onBack)
        if (loading) LinearProgressIndicator(Modifier.fillMaxWidth().padding(horizontal = 16.dp))
        if (shown != null && shown.kinds.size > 1) {
            Row(
                Modifier.padding(horizontal = 16.dp).selectableGroup(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                shown.kinds.forEach { each ->
                    FilterChip(
                        selected = shown.kind == each,
                        onClick = { onKind(each) },
                        enabled = !agentFixed,
                        label = { Text(kindLabel(each)) },
                        leadingIcon = { ScopeMark(if (each == SessionSurface.Terminal) DesktopMark.Terminal else DesktopMark.Chat) },
                    )
                }
            }
        }
        val provider = shown?.provider
        if (shown != null && provider != null) {
            val chooses = choosesModel && !agentFixed
            MoreChoice("Model", shown.modelRow.label, chooses) { pick(Picking.Model) }
            if (shown.modelRow.reasoning.isNotEmpty() || shown.reasoning != null) {
                MoreChoice("Effort", shown.reasoning?.let(::reasoningLabel) ?: shown.modelRow.defaultReasoningLabel, chooses) { pick(Picking.Effort) }
            }
            if (provider.accounts.isNotEmpty() || shown.account != null) {
                MoreChoice("Account", shown.account?.label ?: shown.automaticAccountLabel, !agentFixed) { pick(Picking.Account) }
            }
            if (shown.offer.permissionModes.isNotEmpty()) {
                MoreChoice(
                    "Permissions",
                    shown.permissionMode?.label ?: if (shown.mustChoosePermissions) "Choose permissions" else "${provider.label}'s default",
                    !agentFixed,
                ) { pick(Picking.Permissions) }
            }
            if (!choosesModel) Hint("Update cagents on ${where.ifBlank { "the computer" }} to choose the model and account from here.")
        }
        if (newChannel) {
            if (computers) MoreChoice("Computer", where, !placeFixed && !agentFixed) { pick(Picking.Computer) }
            if (shown != null && (options?.offersCheckouts() == true || shown.checkout != CheckoutChoice.Main)) {
                MoreChoice("Checkout", checkoutTitle(shown.checkout), !placeFixed) { pick(Picking.Checkout) }
            }
            if (shown?.checkout == CheckoutChoice.New) {
                val problem = branchProblem(branch)
                val name = remember { FocusRequester() }
                LaunchedEffect(namesBranch) {
                    if (namesBranch) {
                        runCatching { name.requestFocus() }
                        onNamingBranch()
                    }
                }
                OutlinedTextField(
                    value = branch,
                    onValueChange = onBranch,
                    label = { Text("Branch") },
                    placeholder = { Text("fix/totals") },
                    isError = problem != null,
                    supportingText = { Text(
                            problem ?: "Name its branch to start.".takeIf { branch.isEmpty() } ?: "Made in the project's .worktrees folder",
                        ) },
                    singleLine = true,
                    enabled = !placeFixed,
                    keyboardOptions = KeyboardOptions(
                        capitalization = KeyboardCapitalization.None,
                        autoCorrectEnabled = false,
                        keyboardType = KeyboardType.Ascii,
                        imeAction = ImeAction.Next,
                    ),
                    modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, bottom = 8.dp).focusRequester(name).escapeLeavesField(focus),
                )
            }
            OutlinedTextField(
                value = title,
                onValueChange = onTitle,
                label = { Text("Channel name") },
                placeholder = { Text("Named by its first message") },
                singleLine = true,
                enabled = !placeFixed,
                keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences, imeAction = ImeAction.Done),
                modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp).escapeLeavesField(focus),
            )
        } else {
            channelWorktree?.let { MoreChoice("Checkout", it, enabled = null) {} }
        }
    }
}

/** One of [MoreChoices]: what [label] is now, opening the list of what else it can be. [enabled] is null for one that is no choice. */
@Composable
private fun MoreChoice(label: String, value: String, enabled: Boolean?, onOpen: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    val fade = if (enabled == false) 0.38f else 1f
    Row(
        Modifier
            .fillMaxWidth()
            .then(if (enabled == null) Modifier else Modifier.clickable(enabled = enabled, role = Role.DropdownList, onClick = onOpen))
            .heightIn(min = 56.dp)
            .padding(horizontal = 16.dp, vertical = 8.dp)
            .semantics(mergeDescendants = true) {},
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Text(label, style = MaterialTheme.typography.bodyLarge, color = colors.onSurface.copy(alpha = fade))
        Text(
            value,
            style = MaterialTheme.typography.bodyMedium,
            color = colors.onSurfaceVariant.copy(alpha = fade),
            textAlign = TextAlign.End,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        if (enabled != null) Icon(Icons.Outlined.KeyboardArrowDown, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant.copy(alpha = fade))
    }
}

/** Why the message would wait on the account it starts with, or go to another. */
@Composable
private fun AccountHints(shown: ResolvedStart) {
    shown.account?.takeIf { it.signedOut || it.limited }?.let { account ->
        Hint("${account.label}: ${account.standing(rememberNow() + LocalClockAhead.current).orEmpty()}")
    }
    shown.automaticAccountProblem?.let { Hint("$it.") }
}

/**
 * The New chat sheet on the computer [target] says, which the person can
 * change in it: [onChange] has the sheet go on there with what was written.
 */
@Composable
internal fun NewChatSheet(
    app: AppViewModel,
    target: NewWorkTarget,
    onChange: (NewWorkTarget) -> Unit,
    /** Opens the channel it started in, by its [dev.cagents.mobile.client.ChannelPlace] key. */
    onStarted: (computer: String, place: String) -> Unit,
    onDismiss: () -> Unit,
) {
    val standings by app.standings.collectAsStateWithLifecycle()
    val vm = app.byId(target.computer)
    if (vm == null) {
        // Taken off the phone meanwhile, or from before sheets said which.
        val latestDismiss by rememberUpdatedState(onDismiss)
        LaunchedEffect(target) { latestDismiss() }
        return
    }
    NewWorkSheet(
        vm, target,
        computers = standings.takeIf { it.size > 1 }.orEmpty(),
        onComputer = { chosen -> if (chosen != target.computer) app.startOn(target, chosen)?.let(onChange) },
        onStarted = { onStarted(target.computer, ChannelPlace.channelKey(it.channel)) },
        onDismiss = onDismiss,
    )
}

/** The computers a new chat can start on, and why one can't. */
@Composable
private fun ComputerPicker(computers: List<Standing>, chosen: String, onChoose: (String) -> Unit, onBack: () -> Unit, modifier: Modifier) {
    PickerPage(
        "Computer",
        computers.map { each ->
            val link = each.link
            val note = when {
                each.away -> "Can’t be reached"
                !link.loaded -> "Connecting…"
                link.startWorkWithheld -> "Pair again to start agents there"
                !link.startWork -> "Can’t start agents from the phone"
                !link.canStartChat -> "No projects open"
                else -> null
            }
            PickerOption(each.id, each.name, note, each.id == chosen, enabled = link.canStartChat) { onChoose(each.id) }
        },
        search = null, onBack, modifier,
    )
}

/** The projects a new channel can be in. */
@Composable
private fun ProjectPicker(projects: List<Project>, chosen: String?, onChoose: (String) -> Unit, onBack: () -> Unit, modifier: Modifier) {
    val names = projects.groupingBy { it.name }.eachCount()
    PickerPage(
        "Project",
        projects.map { project ->
            // Its folder only where the name doesn't tell it from another.
            val folder = project.id.removeSuffix("/.git").takeIf { project.name.isBlank() || names.getValue(project.name) > 1 }
            PickerOption(project.id, project.name.ifBlank { "Untitled project" }, folder, project.id == chosen) { onChoose(project.id) }
        },
        PickerSearch("Search projects", "No project matches that."), onBack, modifier,
    )
}

private fun checkoutTitle(checkout: CheckoutChoice): String = when (checkout) {
    CheckoutChoice.Main -> "Main checkout"
    is CheckoutChoice.Worktree -> checkout.name
    CheckoutChoice.New -> "New worktree"
}

private fun checkoutDetail(checkout: CheckoutChoice): String? = when (checkout) {
    CheckoutChoice.Main -> null
    is CheckoutChoice.Worktree -> "Worktree"
    CheckoutChoice.New -> "On a new branch"
}

/** The list of what [picking] can be, by [options] and what [shown] says is chosen of them. */
@Composable
internal fun StartPicker(
    picking: Picking,
    options: WorkOptions,
    shown: ResolvedStart,
    choices: StartChoices,
    computer: String,
    onChoose: (StartChoices) -> Unit,
    onBack: () -> Unit,
    modifier: Modifier,
) {
    val where = computer.ifBlank { "the computer" }
    val provider = shown.provider
    when (picking) {
        // Listed by the sheet itself, before the computer has said what can start there.
        Picking.Attach, Picking.More, Picking.Computer, Picking.Project -> Unit
        Picking.Checkout -> {
            val checkouts = listOf(CheckoutChoice.Main) + listOfNotNull(CheckoutChoice.New.takeIf { options.canCreateWorktrees }) +
                options.worktrees.distinct().map(CheckoutChoice::Worktree)
            PickerPage(
                "Checkout",
                checkouts.map { checkout ->
                    val new = checkout == CheckoutChoice.New
                    PickerOption(
                        if (checkout is CheckoutChoice.Worktree) "worktree:${checkout.name}" else "$checkout",
                        checkoutTitle(checkout), checkoutDetail(checkout), shown.checkout == checkout,
                        mark = if (new) ({ Icon(DesktopMark.WorktreeAdd, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant) }) else null,
                    ) { onChoose(choices.copy(checkout = checkout)) }
                },
                PickerSearch("Search worktrees", "No worktree matches that."), onBack, modifier,
            )
        }
        Picking.Agent -> PickerPage(
            "Agent",
            shown.providers.map { each ->
                val note = each.surfaces.takeIf { shown.kind != null && shown.kind !in it }?.let { "${kindLabel(each.kinds.first())} only" }
                PickerOption(
                    each.id, each.label, note, provider?.id == each.id,
                    mark = if (hasProviderMark(each.id)) ({ ProviderMark(each.id, 20.dp) }) else null,
                ) { onChoose(choices.withProvider(each, options)) }
            },
            search = null, onBack, modifier,
        )
        Picking.Account -> {
            val now = rememberNow() + LocalClockAhead.current
            val unnamed = choices.copy(account = null).resolve(options)
            // Where the computer keeps to one account, that account is listed as the one chosen.
            val automatic = PickerOption("automatic", unnamed.automaticAccountLabel, unnamed.automaticAccountDetail, shown.account == null) {
                onChoose(choices.copy(account = null))
            }.takeIf { provider?.defaultAccount == null }
            PickerPage(
                "Account",
                listOfNotNull(automatic) + provider?.accounts.orEmpty().map { account ->
                    PickerOption(account.id, account.label, account.standing(now), shown.account?.id == account.id) {
                        onChoose(choices.copy(account = account.id))
                    }
                },
                PickerSearch("Search accounts", "No account matches that."), onBack, modifier,
            )
        }
        Picking.Model -> PickerPage(
            "Model",
            shown.offer.modelRows(shown.model).map { row ->
                val note = when {
                    row.id != null || row.label != "Default model" -> null
                    shown.offer.models.isEmpty() -> "Its models are listed once it has run on $where"
                    else -> "Whichever its settings choose"
                }
                PickerOption(row.id ?: "", row.label, note, row == shown.modelRow) { onChoose(choices.withModel(row, shown)) }
            },
            PickerSearch("Search models", "No model matches that."), onBack, modifier,
        )
        Picking.Effort -> {
            val row = shown.modelRow
            PickerPage(
                "Effort",
                listOf(PickerOption("", row.defaultReasoningLabel, null, shown.reasoning == null) { onChoose(choices.withReasoning(null, shown)) }) +
                    row.reasoning.map { level ->
                        PickerOption(level, reasoningLabel(level), null, shown.reasoning == level) { onChoose(choices.withReasoning(level, shown)) }
                    },
                search = null, onBack, modifier,
            )
        }
        Picking.Permissions -> {
            val modes = shown.offer.permissionModes
            // With no mode remembered on the computer, the agent starts in
            // the one its own settings choose, as the desktop's would; say
            // so rather than select nothing.
            val own = PickerOption(
                "", "${provider?.label ?: "The agent"}'s default", "As its own settings on $where choose", shown.permissionMode == null,
            ) { onChoose(choices.copy(permissionMode = null)) }
                // Never where that could allow more than the person chose for new chats.
                .takeIf { !shown.offer.mustChoosePermissionMode && (shown.permissionMode == null || modes.none { it.id == shown.offer.defaultPermissionMode }) }
            PickerPage(
                "Permissions",
                listOfNotNull(own) + modes.map { mode ->
                    PickerOption(mode.id, mode.label, mode.description.ifEmpty { null }, shown.permissionMode == mode) {
                        onChoose(choices.copy(permissionMode = mode.id))
                    }
                },
                search = null, onBack, modifier,
            )
        }
    }
}

/** What the chat starts with in place of what the person chose for new chats, until they choose here. */
@Composable
internal fun StandIns(replaced: List<String>) {
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHighest,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 12.dp),
    ) {
        Column(
            Modifier.padding(12.dp).semantics { liveRegion = LiveRegionMode.Polite },
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            replaced.forEach { Text(it, style = MaterialTheme.typography.bodyMedium) }
        }
    }
}

/** Why what the sheet asked for didn't happen. */
@Composable
internal fun SheetProblem(message: String) {
    // Capped, so a long message leaves room for the field being edited.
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

/** Why what can start couldn't be found out, with a way to ask again, or [onMain] in the main checkout instead. */
@Composable
internal fun LoadProblem(message: String, onMain: (() -> Unit)? = null, onRetry: () -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
    ) {
        FlowRow(
            Modifier.padding(start = 12.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
            horizontalArrangement = Arrangement.End,
            itemVerticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                message,
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.weight(1f).padding(vertical = 8.dp).semantics { liveRegion = LiveRegionMode.Polite },
            )
            onMain?.let { TextButton(onClick = it) { Text("Use the main checkout", color = LocalContentColor.current) } }
            TextButton(onClick = onRetry) { Text("Try again", color = LocalContentColor.current) }
        }
    }
}

/**
 * An empty channel's way to start something in it: a chat, or an agent in
 * a terminal, each opening the New chat sheet preset to that kind.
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
