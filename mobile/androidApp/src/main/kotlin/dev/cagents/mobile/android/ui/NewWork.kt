package dev.cagents.mobile.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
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
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material3.AlertDialog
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
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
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
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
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
import dev.cagents.mobile.client.AgentChoice
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.Checkout
import dev.cagents.mobile.client.CheckoutChoice
import dev.cagents.mobile.client.LastStart
import dev.cagents.mobile.client.ModePick
import dev.cagents.mobile.client.ModelPick
import dev.cagents.mobile.client.ResolvedStart
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.client.StartFailed
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.StartPlace
import dev.cagents.mobile.client.StartRequest
import dev.cagents.mobile.client.StartStep
import dev.cagents.mobile.client.Started
import dev.cagents.mobile.client.Suggestion
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.client.agent
import dev.cagents.mobile.client.automaticAccountDetail
import dev.cagents.mobile.client.automaticAccountLabel
import dev.cagents.mobile.client.automaticAccountProblem
import dev.cagents.mobile.client.changes
import dev.cagents.mobile.client.choice
import dev.cagents.mobile.client.fixedTo
import dev.cagents.mobile.client.modelLabel
import dev.cagents.mobile.client.opens
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.client.runsCommand
import dev.cagents.mobile.client.standing
import dev.cagents.mobile.client.startAttachmentsHint
import dev.cagents.mobile.client.startChoicesHint
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.client.unnamed
import dev.cagents.mobile.client.worktreeBranch
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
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
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/**
 * A New chat sheet to show: a new channel in [project], which the sheet asks
 * for where nothing says which, or with [channel] a new chat in that
 * channel. [sheet] tells one opening of the sheet from the next, so its
 * retries keep their IDs and a new opening starts afresh.
 */
internal data class NewWorkTarget(
    val sheet: String,
    val project: String?,
    val channel: String? = null,
    /** The computer it starts on, by its ID. */
    val computer: String = "",
    /** The work it is about, as its first message begins by naming it. */
    val about: String? = null,
) {
    /**
     * What its first message is kept as while it isn't sent, beside the
     * conversations' own drafts: one for a new channel, whichever project it
     * ends up in, one for each channel an agent is added to, and one for
     * each piece of work a chat is started about.
     */
    val draft: String get() = listOfNotNull("new-chat", channel, about?.let { "about $it" }).joinToString("/")

    companion object {
        fun of(project: String?, channel: String? = null, computer: String, about: String? = null) =
            NewWorkTarget(UUID.randomUUID().toString(), project, channel, computer, about)

        val Saver: Saver<NewWorkTarget?, Any> = listSaver(
            save = { target -> target?.let { listOf(it.sheet, it.project.orEmpty(), it.channel.orEmpty(), it.computer, it.about.orEmpty()) }.orEmpty() },
            restore = { saved ->
                if (saved.size != 5) null else NewWorkTarget(saved[0], saved[1].ifEmpty { null }, saved[2].ifEmpty { null }, saved[3], saved[4].ifEmpty { null })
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

/** A project on the computer that has it. */
internal data class PlacedProject(val computer: String, val project: String)

/** What a computer that can start a chat has open, for [projectToBeginIn]. */
internal class OpenWork(val computer: String, val projects: List<Project>, val sessions: List<Session>)

/**
 * Where a first chat starts, before the phone has started one: a project
 * with an agent at work or waiting for the person, else one with any chat,
 * else any. Of several alike, [first]'s comes before those of the other
 * [computers]. Null when none has a project.
 */
internal fun projectToBeginIn(computers: List<OpenWork>, first: String): PlacedProject? {
    val inOrder = computers.sortedByDescending { it.computer == first }
    val used = inOrder.flatMap { on ->
        on.sessions.mapNotNull { session ->
            // Older computers name the project without its ID.
            val project = session.projectId?.let { id -> on.projects.firstOrNull { it.id == id } }
                ?: on.projects.singleOrNull { session.projectId == null && it.name == session.project }
            project?.let { PlacedProject(on.computer, it.id) to (!session.exited && session.activity in atWork) }
        }
    }
    return (used.firstOrNull { (_, busy) -> busy } ?: used.firstOrNull())?.first
        ?: inOrder.firstNotNullOfOrNull { on -> on.projects.firstOrNull()?.let { PlacedProject(on.computer, it.id) } }
}

private val atWork = setOf(Activity.Working, Activity.Waiting)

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
    private val loadOptions: suspend (project: String, worktree: String?, fresh: Boolean) -> WorkOptions,
    private val describe: (Exception) -> String,
) {
    private val _state = MutableStateFlow(OptionsState())
    val state: StateFlow<OptionsState> = _state.asStateFlow()

    private var loading: Job? = null

    /** Whether what is loaded may be what the computer remembers, as when the connection was lost before it had read its models again. */
    private var remembered = false

    /**
     * Loads what can start in [project], or its [worktree], unless that is
     * loaded or loading already; [again] asks afresh, as after a failure.
     * Meanwhile what another of the project's checkouts offers stays, but
     * never another project's.
     */
    fun load(project: String, worktree: String?, again: Boolean = false) {
        val place = OptionsPlace(project, worktree)
        if (!again && place == _state.value.place && _state.value.error == null) {
            if (remembered && loading?.isActive != true) loading = scope.launch { renew(place) }
            return
        }
        loading?.cancel()
        _state.update { OptionsState(place, it.options.takeIf { _ -> it.place?.project == project }, loading = true) }
        loading = scope.launch {
            val loaded = try {
                loadOptions(project, worktree, false)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                _state.update { it.copy(loading = false, error = describe(e)) }
                return@launch
            }
            _state.value = OptionsState(place, loaded)
            remembered = true
            renew(place)
        }
    }

    /** The computer may have read its models long ago, and reading them takes a while: what it offers stands meanwhile. */
    private suspend fun renew(place: OptionsPlace) {
        val renewed = try {
            loadOptions(place.project, place.worktree, true)
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            return
        }
        _state.value = OptionsState(place, renewed)
        remembered = false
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
    /** What its first message can begin with. */
    val commands: StartCommands,
    private val describe: (StartFailed) -> String,
    private val onStarted: (Started, label: String) -> Unit,
    /** Keeps what the start holds, and the error showing, where it outlives the app; see [StartsUnderWay]. */
    private val keep: suspend (StartMemory, error: String?) -> Unit,
    /** The chat started as this where the computer offered that, for the next one to start as too. */
    private val onUsed: (AgentChoice, WorkOptions) -> Unit = { _, _ -> },
    /** What the first message begins with while nothing of it is written; see [NewWorkTarget.about]. */
    private val about: String? = null,
) {
    private var message by mutableStateOf(TextFieldValue())

    /** The first message being written. Once it is edited, the errors showing have been seen. */
    var input: TextFieldValue
        get() = message
        set(value) {
            if (value.text != message.text) unseenError = false
            message = value
        }
    val prompt: String get() = input.text

    /**
     * The command or skill a list last had that the message opened with, so
     * that the sheet can say so where another project or agent has none by
     * its name.
     */
    var named by mutableStateOf<Suggestion?>(null)

    /** The words of the person's in it: none while it only names what it is [about]. */
    val written: String get() = if (prompt.isBlank() || prompt.trim() == about) "" else prompt

    /** Whether nothing is written, nor any start of it under way or left open. */
    val untouched: Boolean
        get() = restored && written.isEmpty() && attached.isEmpty && !attached.reading &&
            _progress.value.run { !busy && started == null && !memory.placeFixed && !memory.agentFixed }

    /** The photos and files going with it. */
    val attached = Attachments(drafts, scope, restored = { restored })
    private val draft: Draft get() = Draft(written, attached.images, files = attached.files)

    /** Whether the message kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** The choice whose list is open in the sheet's place: across a rotation, but not the app being ended. */
    var picking by mutableStateOf<Picking?>(null)

    /** Whether an error has come up in the sheet, and still shows, since the message was last edited. */
    private var unseenError by mutableStateOf(false)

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
        val text = kept.text.ifBlank { about?.let { "$it\n\n" }.orEmpty() }
        if (finished?.sent(text, kept.images, kept.files.map(drafts::outgoing)) == true) {
            sent()
        } else {
            // Not an edit: an error from before the app was ended is still to be seen.
            message = TextFieldValue(text, TextRange(text.length))
            attached.restore(kept)
        }
        restored = true
        snapshotFlow { draft }.collect(keeper::edited)
    }

    /** Follows what can go wrong in the sheet: the start, what can start there, and the photos and files. */
    private val watchingErrors = scope.launch {
        var before = emptyList<String?>()
        combine(progress, options.state, snapshotFlow { attached.error }) { start, offers, files -> listOf(start.error, offers.error, files) }
            .collect { now ->
                if (now.withIndex().any { (at, error) -> error != null && error != before.getOrNull(at) }) {
                    unseenError = true
                } else if (now.all { it == null }) {
                    unseenError = false
                }
                before = now
            }
    }

    /** Whether the message of a start as it stands [at] has to be written again: the app was ended before it could be kept, and a retry needs it. */
    fun lacksPrompt(at: StartProgress): Boolean = restored && at.memory.lacksPrompt(prompt, attached.images, attached.outgoing)

    /** Whether the message can change: it is fixed only once the agent may have been asked for with it. */
    fun writable(at: StartProgress): Boolean = !at.busy && (!at.memory.agentUnsure || lacksPrompt(at))

    /**
     * Whether commands and skills are offered as the message is written. Not
     * while an error is new, until the message is edited: on a small phone
     * they would cover it, and Try again.
     */
    fun suggests(at: StartProgress): Boolean = writable(at) && !unseenError

    /**
     * Whether the message waits for its photos and files to be removed, being
     * a command by [catalog]. One that can't change any more doesn't: a retry
     * asks what became of it, and starts nothing the computer refused.
     */
    fun waitsForFiles(at: StartProgress, catalog: Catalog, commands: Boolean): Boolean =
        !attached.isEmpty && writable(at) && runsCommand(prompt, catalog, controls = null, commands)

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
        val all = listOf(written.trimEnd(), text).filter(String::isNotBlank).joinToString("\n\n")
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
        // What the person chose from, which may be read again while it starts.
        val offered = options.state.value.options
        starting = scope.launch {
            try {
                val started = starter.start(request)
                if (request.surface == SessionSurface.Chat && offered != null) onUsed(request.agent, offered)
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
        watchingErrors.cancel()
        options.close()
        commands.close()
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
            choices.provider.orEmpty(),
            // Whether a mode or model was chosen, since the provider's own default is a choice too.
            if (choices.permissionMode != null) "chosen" else "",
            choices.permissionMode?.mode.orEmpty(),
            when (val checkout = choices.checkout) {
                CheckoutChoice.Main -> "main"
                CheckoutChoice.New -> "new"
                is CheckoutChoice.Worktree -> "worktree:${checkout.name}"
            },
            choices.account.orEmpty(),
            if (choices.model != null) "chosen" else "",
            choices.model?.model.orEmpty(),
            choices.model?.reasoning.orEmpty(),
            "2",
        )
    },
    restore = { saved ->
        // Another version of the app saved something else.
        if (saved.size != 9) {
            StartChoices()
        } else {
            StartChoices(
                provider = saved[0].ifEmpty { null },
                permissionMode = if (saved[1].isEmpty()) null else ModePick(saved[2].ifEmpty { null }),
                checkout = when {
                    saved[3] == "new" -> CheckoutChoice.New
                    saved[3].startsWith("worktree:") -> CheckoutChoice.Worktree(saved[3].removePrefix("worktree:"))
                    else -> CheckoutChoice.Main
                },
                account = saved[4].ifEmpty { null },
                model = if (saved[5].isEmpty()) null else ModelPick(saved[6].ifEmpty { null }, saved[7].ifEmpty { null }),
            )
        }
    },
)

/** What is open in the sheet's place: the projects, the models, or, as [Add], what goes with the message and the choices that aren't on the sheet itself. */
internal enum class Picking {
    Add, Project, Model, Account, Permissions;

    /** Where Back goes from here; null for the sheet. */
    val from: Picking? get() = if (this == Account || this == Permissions) Add else null
}

/**
 * A project a new chat can be in, on whichever [computer] has it. One without
 * a [project] stands for a computer that has none to offer, and [detail] says why.
 */
internal data class ProjectChoice(
    val computer: String,
    val project: String?,
    val name: String,
    /** What tells it from the others, or is wrong with it. */
    val detail: String? = null,
)

/**
 * The projects of every computer the phone is paired with, in their order
 * but namesakes together.
 * A computer is named only where that matters: beside a project another
 * computer has by the same name, and where it can't be reached or has no
 * project to start in.
 */
internal fun projectChoices(computers: List<Standing>): List<ProjectChoice> {
    val several = computers.size > 1
    val (open, closed) = computers.partition { it.link.canStartChat }
    // By each name, the computers that have it.
    val named = open.flatMap { on -> on.link.projects.orEmpty().map { projectKey(it.name) to on.id } }.groupBy({ it.first }, { it.second })
    val choices = open.flatMap { on ->
        on.link.projects.orEmpty().map { project ->
            val having = named.getValue(projectKey(project.name))
            val where = when {
                on.away -> "On ${on.name}, which can’t be reached"
                several && having.any { it != on.id } -> "On ${on.name}"
                else -> null
            }
            // Its folder only where the name doesn't tell it from another there.
            val folder = project.id.removeSuffix("/.git").takeIf { project.name.isBlank() || having.count { it == on.id } > 1 }
            ProjectChoice(on.id, project.id, project.name.ifBlank { "Untitled project" }, listOfNotNull(where, folder).joinToString(" · ").ifEmpty { null })
        }
    }
    return besideNamesakes(choices) { it.name } + closed.map { on ->
        val link = on.link
        val why = when {
            on.away -> "Can’t be reached"
            !link.loaded -> "Connecting…"
            link.startWorkWithheld -> "Pair again to start chats there"
            !link.startWork -> "Can’t start chats from the phone"
            else -> "No projects open"
        }
        ProjectChoice(on.id, null, on.name, why)
    }
}

/** What the sheet is called, which says where the chat will be: in [channel], or in the [project] chosen. */
internal fun newChatTitle(channel: String?, project: String?, choosing: Boolean): String = when {
    channel != null -> "New chat in $channel"
    project != null -> "New chat in $project"
    choosing -> "New chat in which project?"
    else -> "New chat"
}

/**
 * Starting a chat: where, as its title says, over the same [MessageBox] a
 * chat has, with the model, whose choice is also that of the agent. It
 * starts as the last one did; what else can be chosen is behind the +. What
 * the computer offers loads as the sheet opens, and again for each project
 * chosen, since what may run can differ between them; the message can be
 * written meanwhile. Everything typed stays across rotation and a failed
 * attempt; a retry carries on with the same IDs, so nothing is made twice.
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
    /** Every project it could be in instead, on this computer and the others. */
    projects: List<ProjectChoice> = emptyList(),
    /** The project it is in until the person chooses one, where nothing asked for one. */
    suggested: String? = null,
    /** Goes on in a project of another computer. */
    onElsewhere: (computer: String, project: String) -> Unit = { _, _ -> },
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
    // A new worktree's, named by the message once it is first sent, and the same for every retry.
    var branch by rememberSaveable(target.sheet) { mutableStateOf("") }
    val branchId = rememberSaveable(target.sheet) { UUID.randomUUID().toString().take(6) }
    val prompt = run.prompt
    var choices by rememberSaveable(target.sheet, stateSaver = ChoicesSaver) { mutableStateOf(StartChoices()) }
    val last = remember(vm, target.sheet) { vm.lastStart() }
    val remote by vm.remote.collectAsStateWithLifecycle()

    // While the channel or agent may have been made, the sheet shows what a retry asks for again.
    val fixedPlace = progress.memory.place
    val here = link.projects.orEmpty()
    // One closed on the computer since can't take a new channel: another is chosen.
    val project = fixedPlace?.project
        ?: (chosenProject ?: suggested)?.takeIf { id -> !newChannel || link.projects == null || here.any { it.id == id } }
    // Until the computer has named its projects, back after the app was ended, there is none to show.
    val projectName = if (link.projects == null) null else project?.let { id -> here.firstOrNull { it.id == id }?.name?.ifBlank { null } ?: "Untitled project" }
    val options = optionsState.options.takeIf { optionsState.place?.project == project }
    val shownBranch = (fixedPlace?.checkout as? Checkout.NewWorktree)?.branch ?: branch
    val resolved = options?.let { choices.resolve(it, last) }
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

    // The provider's commands differ by where the agent will work and as whom.
    val commandsState by run.commands.state.collectAsStateWithLifecycle()
    val runsCommands = remote.supports(Feature.StartCommands)
    val provider = resolved?.provider?.id
    val commandsAsked = if (runsCommands && project != null && provider != null) {
        Call.ReadWorkCommands(project, worktree, provider, resolved.account?.id)
    } else {
        null
    }
    // Asked again with each letter of one that is typed, should it have failed.
    val naming = if (prompt.startsWith('/')) prompt.takeWhile { !it.isWhitespace() } else null
    LaunchedEffect(run, live, commandsAsked, naming) { if (live && commandsAsked != null) run.commands.load(commandsAsked) }
    val catalog = commandsState.of(commandsAsked)

    val started = progress.started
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
        project?.let {
            resolved?.request(
                it, target.channel, fixedPlace?.title.orEmpty(),
                // Only a new worktree has one, and this is asked on every key pressed.
                if (resolved.checkout == CheckoutChoice.New) shownBranch.ifEmpty { worktreeBranch(run.prompt, branchId) } else shownBranch,
                run.prompt, attached.images, attached.outgoing,
            )
        }
    }
    val startsWithFiles = !remote.lacks(Feature.StartAttachments)
    // They live with the sheet rather than its list, so their answer outlasts it.
    // The words that go with it are written next.
    var added by remember { mutableStateOf(false) }
    val photos = rememberPhotoSources(attached, MAX_UPLOAD_IMAGES, attached::say) { added = true }
    val chooseFiles = rememberFilePicker(attached, MAX_UPLOAD_IMAGES, attached::say) { added = true }
    val lacksPrompt = run.lacksPrompt(progress)
    val writable = run.writable(progress)
    val loadedCommand = run.waitsForFiles(progress, catalog, runsCommands)
    val suggests = run.suggests(progress)
    val offered = remember(prompt, catalog, runsCommands, suggests) {
        if (suggests) suggestions(prompt, catalog, controls = null, commands = runsCommands) else emptyList()
    }
    // What the message opened with where it was chosen may not be here. The list is a guess, so that only says so.
    val listed = remember(catalog, runsCommands) { suggestions("/", catalog, controls = null, commands = runsCommands) }
    val opening = remember(prompt, listed) { listed.firstOrNull { it.opens(prompt) } }
    LaunchedEffect(run, opening) { if (opening != null) run.named = opening }
    val unlisted = run.named?.takeIf { writable && opening == null && commandsState.knows(commandsAsked) && it.opens(prompt) }
    val canStart = live && !busy && started == null && optionsState.answers(project, worktree) &&
        !attached.reading && (attached.isEmpty || startsWithFiles) && !loadedCommand && request() != null
    val focus = LocalFocusManager.current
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
            request()?.let { asked ->
                ((asked.place as? StartPlace.NewChannel)?.checkout as? Checkout.NewWorktree)?.let { branch = it.branch }
                run.start(asked, resolved?.provider?.label ?: "the agent")
            }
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
            .padding(bottom = 8.dp)
        // A list that no longer applies, as once a start is under way, gives way to the sheet.
        // Added after the sheet's own, this is asked first, so Back out of a list goes to the sheet.
        BackHandler(enabled = run.picking != null) { run.picking = run.picking?.from }
        val back = { run.picking = run.picking?.from }
        val open = run.picking?.takeIf {
            when (it) {
                // It also says what was chosen while none of it can change.
                Picking.Add -> !busy && started == null
                Picking.Project -> newChannel && !placeFixed && !agentFixed
                else -> !agentFixed
            }
        }
        LaunchedEffect(open) { run.picking = open }
        when {
            open == Picking.Project -> {
                ProjectPicker(
                    projects, target.computer, project,
                    onChoose = { computer, chosen ->
                        run.picking = null
                        when {
                            // The sheet goes on with that computer's projects and agents, so it is the sheet that shows.
                            computer != target.computer -> onElsewhere(computer, chosen)
                            chosen != project -> {
                                // Whether it can have worktrees is each project's own.
                                choices = choices.copy(checkout = CheckoutChoice.Main)
                                chosenProject = chosen
                            }
                        }
                    },
                    onBack = back, content,
                )
                return@ModalBottomSheet
            }
            open == Picking.Add -> {
                Column(content.verticalScroll(rememberScrollState())) {
                    PageTitle("Add to this chat", back)
                    if (startsWithFiles) {
                        AddActions(
                            attached, MAX_UPLOAD_IMAGES, files = true, enabled = writable && run.restored, photos,
                            chooseFiles = chooseFiles, onChosen = { run.picking = null },
                        )
                    }
                    if (resolved != null) {
                        StartSettings(
                            resolved,
                            worktrees = newChannel && options.canCreateWorktrees,
                            placeFixed = placeFixed,
                            agentFixed = agentFixed,
                            onWorktree = { on -> choices = choices.copy(checkout = if (on) CheckoutChoice.New else CheckoutChoice.Main) },
                            pick = pick,
                        )
                    }
                    if (!startsWithFiles) SheetHint(startAttachmentsHint(where))
                }
                return@ModalBottomSheet
            }
            open != null && options != null && resolved != null -> {
                CompositionLocalProvider(LocalClockAhead provides link.clockAhead) {
                    StartPicker(
                        open, options, last, resolved, choices, where.ifBlank { "the computer" },
                        listsModels = !remote.lacks(Feature.StartChoices),
                        onChoose = { choices = it },
                        // Asked for by the sheet itself, before anything can start.
                        onBack = if (resolved.mustChoosePermissions) ({ run.picking = null }) else back,
                        content,
                    )
                }
                return@ModalBottomSheet
            }
        }
        LaunchedEffect(run.restored, project != null) {
            if (!opened && run.restored && project != null) {
                opened = true
                runCatching { field.requestFocus() }
            }
        }
        val window = LocalWindowInfo.current
        LaunchedEffect(added) {
            if (added) {
                field.focusIn(window)
                added = false
            }
        }
        val starting = busy || started != null
        val promptProblem = promptProblem(prompt, attached = !attached.isEmpty)
        var aboveHeight by remember { mutableIntStateOf(0) }
        val above = @Composable {
            Column(Modifier.verticalScroll(rememberScrollState()).onSizeChanged { aboveHeight = it.height }) {
                NewChatTitle(
                    newChatTitle(channelTitle?.ifBlank { null } ?: "this channel".takeIf { !newChannel }, projectName, choosing = link.projects != null && project == null),
                    // Only where the project's name doesn't say it.
                    detail = projects.firstOrNull { newChannel && it.computer == target.computer && it.project == project && project != null }?.detail,
                    onProject = { pick(Picking.Project) }.takeIf { newChannel },
                    enabled = !placeFixed && !agentFixed,
                )
                if (newChannel && placeFixed && !busy) {
                    Hint(if (channelFixed) "The channel is made; the chat starts in it." else "Kept as it was, in case the computer made it.")
                }
                resolved?.replaced?.takeIf { it.isNotEmpty() }?.let { StandIns(it) }
                val reload = { project?.let { run.options.load(it, worktree, again = true) } }
                // The checkout may be why, such as a worktree removed since.
                val fromMain = { choices = choices.copy(checkout = CheckoutChoice.Main) }.takeIf { newChannel && !placeFixed && worktree != null }
                val recovery = newWorkRecovery(
                    startError = progress.error,
                    optionsError = optionsState.error.takeIf { project != null },
                    canStart = canStart,
                    canReload = !optionsState.loading && project != null,
                    canStartOver = mayHaveMade && !busy && started == null,
                    canUseMainCheckout = fromMain != null,
                )
                recovery?.let {
                    NewWorkRecoveryCard(
                        recovery = it,
                        onRetry = if (it.refreshesOptions) ({ reload(); Unit }) else start,
                        onStartOver = if (it.canStartOver) ({ confirmStartOver = true }) else null,
                        onUseMainCheckout = if (it.canUseMainCheckout) fromMain else null,
                    )
                }
                when {
                    project == null -> Unit
                    options == null && optionsState.error != null -> Unit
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
                        if (resolved.mustChoosePermissions) {
                            TextButton(onClick = { pick(Picking.Permissions) }, modifier = Modifier.padding(horizontal = 4.dp)) { Text("Choose permissions") }
                        }
                        // Chosen behind the +, or last time: seen before it starts that way.
                        resolved.changes(options).takeIf { it.isNotEmpty() }?.let { Hint(it.joinToString(" · ")) }
                    }
                }
                if (options != null && optionsState.loading) {
                    LinearProgressIndicator(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp))
                }
                // Under way, the request answers or fails by itself; "once connected" would contradict "Starting".
                if (!live && options != null && !starting) Hint("You can start once $where is connected.")
                if (!attached.isEmpty && !startsWithFiles) Hint(startAttachmentsHint(where))
                attached.error?.let { Note(it, error = true, onDismiss = attached::dismissError) }
                DictationNote(dictating)
                (
                    promptProblem
                        ?: "The app was closed before it could keep the first message. Write the same one to find out whether the agent started, or start over."
                            .takeIf { lacksPrompt && !busy }
                    )?.let { Note(it, error = promptProblem != null) }
            }
        }
        val list = @Composable {
            if (offered.isNotEmpty()) {
                SuggestionList(offered, Modifier.padding(horizontal = 8.dp).padding(top = 4.dp, bottom = 4.dp).nestedScroll(KeepsScrolling)) { run.input = it }
            }
        }
        OverMessageBox({ aboveHeight }, content, above, list) {
            if (loadedCommand) {
                Hint(COMMAND_TAKES_NO_FILES)
            } else if (unlisted != null) {
                Hint("${resolved?.provider?.label ?: "The agent"} doesn't list ${unlisted.label} here. You can still send it.")
            }
            MessageBox(
                value = run.input,
                onValueChange = { run.input = it },
                placeholder = "Message",
                dictating = dictating,
                focus = field,
                readOnly = !run.restored,
                enabled = writable,
                problem = promptProblem,
                modifier = Modifier.padding(horizontal = 8.dp).padding(top = 4.dp),
                attachments = {
                    if (attached.images.isNotEmpty() || attached.preparing > 0) {
                        PhotoStrip(attached.images, attached.preparing, removable = writable, onRemove = attached::remove)
                    }
                    if (attached.files.isNotEmpty() || attached.preparingFiles > 0) {
                        FileStrip(attached.files, attached.preparingFiles, removable = writable, onRemove = attached::remove)
                    }
                    progress.filesSent?.let { SendingFiles(it, onCancel = run::stopFiles) }
                },
                add = {
                    IconButton(onClick = { pick(Picking.Add) }, enabled = !starting, modifier = Modifier.size(48.dp)) {
                        Icon(Icons.Outlined.Add, if (startsWithFiles) "Add photos, files, permissions and more" else "Permissions and more")
                    }
                },
                model = {
                    if (resolved?.provider != null) {
                        ModelButton(resolved.provider?.id, resolved.modelLabel, enabled = !agentFixed, agent = resolved.provider?.label?.takeIf { resolved.modelRow.unnamed }) { pick(Picking.Model) }
                    }
                },
                send = {
                    if (starting) {
                        Box(
                            Modifier.size(48.dp).semantics {
                                contentDescription = "Starting"
                                liveRegion = LiveRegionMode.Polite
                            },
                            Alignment.Center,
                        ) { CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp) }
                    } else {
                        SendButton(SendMode.Send, enabled = canStart, others = emptyList(), onStop = null) { start() }
                    }
                },
            )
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

/** What the sheet is called, which names the project and, with [onProject], opens the list of what else it can be. */
@Composable
private fun NewChatTitle(title: String, detail: String?, onProject: (() -> Unit)?, enabled: Boolean) {
    Column(
        Modifier
            .fillMaxWidth()
            .then(
                if (onProject == null) {
                    Modifier
                } else {
                    Modifier.clickable(enabled = enabled, onClickLabel = "Choose a project", role = Role.DropdownList, onClick = onProject)
                },
            )
            .heightIn(min = 48.dp)
            .padding(horizontal = 16.dp, vertical = 4.dp)
            .semantics(mergeDescendants = true) { heading() },
        verticalArrangement = Arrangement.Center,
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                title,
                style = MaterialTheme.typography.titleLarge,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false),
            )
            if (onProject != null && enabled) {
                Icon(Icons.Outlined.KeyboardArrowDown, null, Modifier.padding(start = 4.dp).size(24.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        detail?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant) }
    }
}

/** What a chat starts with that isn't on the sheet: its permissions, its account, and whether it gets a worktree. */
@Composable
private fun StartSettings(
    shown: ResolvedStart,
    /** Whether the project can have one made. */
    worktrees: Boolean,
    placeFixed: Boolean,
    agentFixed: Boolean,
    onWorktree: (Boolean) -> Unit,
    pick: (Picking) -> Unit,
) {
    val provider = shown.provider
    if (provider != null && shown.offer.permissionModes.isNotEmpty()) {
        StartSetting(
            "Permissions",
            shown.permissionMode?.label ?: if (shown.mustChoosePermissions) "Choose permissions" else "${provider.label}'s default",
            !agentFixed,
        ) { pick(Picking.Permissions) }
    }
    if (provider != null && (provider.accounts.isNotEmpty() || shown.account != null)) {
        StartSetting("Account", shown.account?.label ?: shown.automaticAccountLabel, !agentFixed) { pick(Picking.Account) }
    }
    if (worktrees) {
        SheetSwitch(
            "In a new worktree", "On a branch named after the message",
            on = shown.checkout == CheckoutChoice.New, enabled = !placeFixed, onChange = onWorktree,
        )
    }
}

/** One of [StartSettings]: what [label] is now, opening the list of what else it can be. */
@Composable
private fun StartSetting(label: String, value: String, enabled: Boolean, onOpen: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    val fade = if (enabled) 1f else 0.38f
    Row(
        Modifier
            .fillMaxWidth()
            .clickable(enabled = enabled, role = Role.DropdownList, onClick = onOpen)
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
        Icon(Icons.Outlined.KeyboardArrowDown, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant.copy(alpha = fade))
    }
}

/** The projects a new chat can be in, on every computer; [onChoose] says which computer's it is. */
@Composable
private fun ProjectPicker(
    projects: List<ProjectChoice>,
    computer: String,
    chosen: String?,
    onChoose: (computer: String, project: String) -> Unit,
    onBack: () -> Unit,
    modifier: Modifier,
) {
    PickerPage(
        "Project",
        projects.map { each ->
            PickerOption(
                "${each.computer}/${each.project.orEmpty()}", each.name, each.detail,
                selected = chosen != null && each.project == chosen && each.computer == computer,
                enabled = each.project != null,
            ) { each.project?.let { onChoose(each.computer, it) } }
        },
        PickerSearch("Search projects", "No project matches that."), onBack, modifier,
    )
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
 * The New chat sheet on the computer [target] says. Choosing a project of
 * another has the sheet go on there with what was written, by [onChange].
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
    var suggested by rememberSaveable(target.sheet) { mutableStateOf<String?>(null) }
    if (target.project == null) {
        val latestChange by rememberUpdatedState(onChange)
        LaunchedEffect(vm, target.sheet) {
            if (suggested != null) return@LaunchedEffect
            val run = vm.newWork(target)
            snapshotFlow { run.restored }.first { it }
            val place = app.projectToBeginIn(target.computer)
            if (place != null && place.computer != target.computer && run.untouched) {
                app.startOn(target, place.computer, place.project)?.let(latestChange)
            } else {
                // What is written stays on its computer, whose projects may still be on their way.
                suggested = app.standings.map { app.projectToBeginIn(target.computer, alone = true) }.first { it != null }?.project
            }
        }
    }
    NewWorkSheet(
        vm, target,
        suggested = suggested,
        projects = remember(standings) { projectChoices(standings) },
        onElsewhere = { computer, project -> app.startOn(target, computer, project)?.let(onChange) },
        onStarted = { onStarted(target.computer, ChannelPlace.channelKey(it.channel)) },
        onDismiss = onDismiss,
    )
}

/** The list of what [picking] can be, by [options] and what [shown] says is chosen of them. */
@Composable
private fun StartPicker(
    picking: Picking,
    options: WorkOptions,
    last: LastStart,
    shown: ResolvedStart,
    choices: StartChoices,
    where: String,
    /** Whether the computer says which models each agent has. */
    listsModels: Boolean,
    onChoose: (StartChoices) -> Unit,
    onBack: () -> Unit,
    modifier: Modifier,
) {
    val provider = shown.provider
    when (picking) {
        // The sheet has these before the computer has said what can start there.
        Picking.Add, Picking.Project -> Unit
        Picking.Model -> Column(modifier) {
            PageTitle("Model", onBack)
            ModelList(
                startModels(choices.modelGroups(options, last), listsModels, where, onChoose),
                if (listsModels) startEfforts(shown, choices, onChoose) else emptyList(),
                enabled = true, onDone = onBack, modifier = Modifier.weight(1f, fill = false),
            ) { if (!listsModels) SheetHint(startChoicesHint(where)) }
        }
        Picking.Account -> {
            val now = rememberNow() + LocalClockAhead.current
            val unnamed = choices.copy(account = null).resolve(options, last)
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
        Picking.Permissions -> {
            val modes = shown.offer.permissionModes
            // With no mode remembered on the computer, the agent starts in
            // the one its own settings choose, as the desktop's would; say
            // so rather than select nothing.
            val own = PickerOption(
                "", "${provider?.label ?: "The agent"}'s default", "As its own settings on $where choose", shown.permissionMode == null,
            ) { onChoose(choices.copy(permissionMode = ModePick(null))) }
                // Never where that could allow more than the person chose for new chats.
                .takeIf { !shown.offer.mustChoosePermissionMode && (shown.permissionMode == null || modes.none { it.id == shown.offer.defaultPermissionMode }) }
            PickerPage(
                "Permissions",
                listOfNotNull(own) + modes.map { mode ->
                    PickerOption(mode.id, mode.label, mode.description.ifEmpty { null }, shown.permissionMode == mode) {
                        onChoose(choices.copy(permissionMode = ModePick(mode.id)))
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

/**
 * Unified error recovery for [NewWorkSheet], so a failed start whose options
 * reload also fails never stacks two error cards or shows two identical
 * "Try again" buttons.
 */
internal data class NewWorkRecovery(
    val primary: String,
    val secondary: String? = null,
    val refreshesOptions: Boolean,
    val canStartOver: Boolean = false,
    val canUseMainCheckout: Boolean = false,
    val actionEnabled: Boolean = true,
) {
    val actionLabel: String get() = if (refreshesOptions) "Refresh options" else "Try again"
}

/**
 * Decides the one error card and recovery action [NewWorkSheet] shows; null
 * when neither starting nor loading options failed.
 */
internal fun newWorkRecovery(
    startError: String?,
    optionsError: String?,
    canStart: Boolean,
    canReload: Boolean,
    canStartOver: Boolean,
    canUseMainCheckout: Boolean,
): NewWorkRecovery? = when {
    startError != null && optionsError != null -> NewWorkRecovery(
        primary = startError,
        secondary = if (optionsError == startError) "Couldn't refresh options." else "Couldn't refresh options: $optionsError",
        refreshesOptions = true,
        canStartOver = canStartOver,
        canUseMainCheckout = canUseMainCheckout,
        actionEnabled = canReload,
    )
    startError != null -> NewWorkRecovery(
        primary = startError,
        refreshesOptions = false,
        canStartOver = canStartOver,
        actionEnabled = canStart,
    )
    optionsError != null -> NewWorkRecovery(
        primary = optionsError,
        refreshesOptions = true,
        canUseMainCheckout = canUseMainCheckout,
        actionEnabled = canReload,
    )
    else -> null
}

/** Single error card for [NewWorkSheet] with one clear recovery action. */
@Composable
private fun NewWorkRecoveryCard(
    recovery: NewWorkRecovery,
    onRetry: () -> Unit,
    onStartOver: (() -> Unit)?,
    onUseMainCheckout: (() -> Unit)?,
) {
    Surface(
        color = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 12.dp),
    ) {
        Column(Modifier.padding(start = 12.dp, end = 4.dp, top = 12.dp, bottom = 4.dp)) {
            Column(
                Modifier
                    .fillMaxWidth()
                    .heightIn(max = 120.dp)
                    .verticalScroll(rememberScrollState())
                    .padding(end = 8.dp)
                    .semantics { liveRegion = LiveRegionMode.Polite },
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                Text(recovery.primary, style = MaterialTheme.typography.bodyMedium)
                recovery.secondary?.let {
                    Text(it, style = MaterialTheme.typography.bodySmall)
                }
            }
            FlowRow(
                Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.End,
                itemVerticalAlignment = Alignment.CenterVertically,
            ) {
                onStartOver?.let { TextButton(onClick = it) { Text("Start over", color = LocalContentColor.current) } }
                onUseMainCheckout?.let { TextButton(onClick = it) { Text("Use the main checkout", color = LocalContentColor.current) } }
                TextButton(onClick = onRetry, enabled = recovery.actionEnabled) {
                    Text(
                        recovery.actionLabel,
                        color = LocalContentColor.current.copy(alpha = if (recovery.actionEnabled) 1f else 0.38f),
                    )
                }
            }
        }
    }
}

/** An empty channel's way to start something in it. */
@Composable
internal fun StartInChannel(onStart: () -> Unit) {
    Button(onClick = onStart) {
        Icon(DesktopMark.Chat, null, Modifier.size(18.dp))
        Spacer(Modifier.width(8.dp))
        Text("New chat")
    }
}
