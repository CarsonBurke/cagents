package dev.cagents.mobile.android.ui

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.clickable
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.shape.CornerSize
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowLeft
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.CheckBox
import androidx.compose.material.icons.outlined.CheckBoxOutlineBlank
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Folder
import androidx.compose.material.icons.outlined.OpenInFull
import androidx.compose.material.icons.outlined.RadioButtonChecked
import androidx.compose.material.icons.outlined.RadioButtonUnchecked
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.VerticalDivider
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.saveable.Saver
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.semantics.isTraversalGroup
import androidx.compose.material3.LocalTextStyle
import androidx.compose.foundation.text.TextAutoSize
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.takeOrElse
import dev.cagents.mobile.client.Answers
import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.DecisionKind
import dev.cagents.mobile.client.FieldValue
import dev.cagents.mobile.client.Material
import dev.cagents.mobile.client.buttonRows
import dev.cagents.mobile.client.choose
import dev.cagents.mobile.client.initialAnswers
import dev.cagents.mobile.client.ruleAction
import dev.cagents.mobile.client.termsLabel
import dev.cagents.mobile.client.type
import dev.cagents.mobile.client.typedFor
import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestField
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.first
import kotlin.math.ceil
import kotlin.time.Duration.Companion.milliseconds

/** How long a decision waits before taking a tap, so one meant for what was there before can't answer it. */
internal val ARM_DELAY = 500.milliseconds

/** The widest a decision reads at, on a tablet or a phone on its side. */
private val SHEET_MEASURE = 720.dp

/** How sending an answer ended. */
enum class AnswerEnd {
    Taken,
    NotTaken,

    /** The connection went before the computer said, so it may have been taken. */
    InDoubt,
}

/** How a decision answers: the chosen action, the answers, a note, and how sending it ended. */
typealias DecisionAnswer = (request: String, action: String, answers: List<FieldAnswer>, note: String, done: (AnswerEnd) -> Unit) -> Unit

/** The [text] typed towards a request that is gone, [inDoubt] when an answer to it was sent and may have been taken. */
internal data class LeftAnswer(val text: String, val inDoubt: Boolean = false)

/**
 * What the person has done towards the decisions of one conversation: which
 * request they are looking at, what they have chosen and typed for each, a
 * note they are writing, and whether they put the sheet aside to reply
 * instead. Any screen that shows a conversation's requests holds one, so the
 * Attention list can open the same sheet for a request it lists.
 */
@Stable
class DecisionSheetState internal constructor(selected: String?) {
    /** Takes what was typed towards a request that is gone without it, answered elsewhere or withdrawn. */
    internal var onLeft: (LeftAnswer) -> Unit = {}

    /** The request in front of the person, by ID; the first when it is gone. */
    var selected by mutableStateOf(selected)

    /** Whether the person chose to reply without deciding, which folds the sheet away until they open it again. */
    var replying by mutableStateOf(false)

    /**
     * The request the sheet fills the screen for, to read a long command or
     * patch. Only that one: another that takes its place, answered or
     * withdrawn elsewhere, opens in the sheet as usual.
     */
    var expandedFor by mutableStateOf<String?>(null)

    private val answers = mutableStateMapOf<String, Answers>()
    private val notes = mutableStateMapOf<String, String>()
    private val noting = mutableStateMapOf<String, String>()

    /** The action being sent for a request, while it is on its way. */
    private val sending = mutableStateMapOf<String, String>()

    /** The requests as they last waited, which says of one that is gone what its fields were. */
    private val asked = LinkedHashMap<String, PendingRequest>()
    private var waiting = emptySet<String>()

    /** The requests this phone answered, whose words went with the answer. */
    private val answered = HashSet<String>()

    /** The requests an answer was sent to that may have been taken. */
    private val inDoubt = HashSet<String>()

    /** Each request whose end was in view, as it was then. */
    private val read = mutableStateMapOf<String, PendingRequest>()

    /**
     * Whether the end of [request] has been in view, with none of it held
     * back. One that has changed since starts over.
     */
    internal fun readToEnd(request: PendingRequest): Boolean = read[request.id] == request
    internal fun noteEnd(request: PendingRequest) { read[request.id] = request }

    internal fun answersFor(request: PendingRequest): Answers = answers[request.id] ?: initialAnswers(request)
    internal fun setAnswers(request: String, value: Answers) { answers[request] = value }

    internal fun noteFor(request: String): String = notes[request].orEmpty()
    internal fun setNote(request: String, value: String) { notes[request] = value }

    /** The refusal whose note is being written, if any. */
    internal fun notingFor(request: String): String? = noting[request]
    internal fun setNoting(request: String, action: String?) {
        if (action == null) noting -= request else noting[request] = action
    }

    internal fun sendingFor(request: String): String? = sending[request]
    internal fun sends(request: String, action: String) { sending[request] = action }

    /** Sending the answer to [request] came to its [end]. */
    internal fun sent(request: String, end: AnswerEnd) {
        sending -= request
        when (end) {
            AnswerEnd.Taken -> answered += request
            AnswerEnd.InDoubt -> inDoubt += request
            AnswerEnd.NotTaken -> Unit
        }
        if (request !in waiting) letGo(request)
    }

    /** The request to show of [requests]: the one selected, else the first. */
    fun current(requests: List<PendingRequest>): PendingRequest? =
        requests.firstOrNull { it.id == selected } ?: requests.firstOrNull()

    /**
     * Which of [requests] to keep in front: the one selected while it's
     * pending, else [leading], the one the lists name for the session and
     * so what the person tapped its row for, else the first.
     */
    fun opening(requests: List<PendingRequest>, leading: String?): String? =
        (requests.firstOrNull { it.id == selected } ?: requests.firstOrNull { it.id == leading } ?: requests.firstOrNull())?.id

    /**
     * Pins [opening]'s pick in front, once there is one to go by: the lists
     * have named a request, or the person picked one. Until then the first
     * shows unpinned, so the name arriving later, as after a notification
     * started the app, still takes it there.
     */
    fun keepInFront(requests: List<PendingRequest>, leading: String?) {
        if (leading != null || requests.any { it.id == selected }) selected = opening(requests, leading)
    }

    internal companion object {
        /** Keeps the request in front across rotation and the process being let go. */
        val Saver = Saver<DecisionSheetState, String>(
            save = { it.selected.orEmpty() },
            restore = { DecisionSheetState(it.ifEmpty { null }) },
        )
    }

    /** Shows [request] next, as the Attention list does when the person picks one. */
    fun open(request: String) {
        selected = request
        replying = false
    }

    /**
     * Forgets what was answered of requests no longer among [requests], the
     * ones waiting now, and hands over what was typed for them. One whose
     * answer is on its way stays until the computer has said whether it took it.
     */
    internal fun keepOnly(requests: List<PendingRequest>) {
        waiting = requests.mapTo(HashSet()) { it.id }
        requests.forEach { asked[it.id] = it }
        val held = asked.keys + answers.keys + notes.keys + noting.keys + read.keys + answered + inDoubt
        held.filter { it !in waiting && it !in sending }.forEach(::letGo)
    }

    private fun letGo(request: String) {
        val typed = asked.remove(request)?.takeIf { request !in answered }
            ?.let { typedFor(it, answers[request].orEmpty(), notes[request].orEmpty().takeIf { request in noting }.orEmpty()) }
        listOf(answers, notes, noting, read).forEach { map -> map.keys.remove(request) }
        answered -= request
        val doubted = inDoubt.remove(request)
        typed?.let { onLeft(LeftAnswer(it, doubted)) }
    }
}

/** A [DecisionSheetState] kept for as long as its caller, starting at [request] when given. */
@Composable
internal fun rememberDecisionSheetState(key: Any, request: String? = null): DecisionSheetState =
    rememberSaveable(key, saver = DecisionSheetState.Saver) { DecisionSheetState(request) }

/** What the computer serves that a decision uses. */
data class DecisionFeatures(val typedAnswers: Boolean, val notes: Boolean) {
    internal companion object {
        fun of(caps: Capabilities) = DecisionFeatures(caps.can(Feature.TypedAnswers), caps.can(Feature.ActionNotes))
    }
}

/**
 * The decisions a conversation waits on, docked at the bottom of its screen
 * in place of the composer: what the agent wants to do and why, the command
 * or patch in full, and the answers, the safe one first. With several
 * waiting, it says how many and steps between them; answering one shows the
 * next.
 *
 * [onReply] folds the sheet away to write to the agent instead; [onStop]
 * stops the turn, offered only for a request that can't be answered here.
 * [above] is how much of the screen's top stays above the sheet, as
 * measured: the status bar, the title and what shows beneath it. It's read
 * only where the sheet is sized, so a banner sliding in doesn't recompose
 * the rest. Left unspecified, it's taken to be the status bar and a title bar.
 */
@Composable
fun DecisionSheet(
    requests: List<PendingRequest>,
    state: DecisionSheetState,
    directory: String?,
    features: DecisionFeatures,
    enabled: Boolean,
    onAnswer: DecisionAnswer,
    onReply: (() -> Unit)?,
    onStop: (() -> Unit)?,
    /** Shows again over the whole request, which covers the screen's own. */
    snackbar: SnackbarHostState,
    modifier: Modifier = Modifier,
    above: () -> Dp = { Dp.Unspecified },
    /** What the sheet starts with, above the request, such as which agent asks. */
    leading: @Composable () -> Unit = {},
    trailing: @Composable () -> Unit = {},
) {
    val request = state.current(requests) ?: return
    val decision = remember(request, directory) { Decision(request, directory) }

    if (state.expandedFor == request.id) {
        FullScreenDialog(onDismiss = { state.expandedFor = null }) {
            Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.surfaceContainerLow) {
                BoxWithConstraints(Modifier.fillMaxSize().safeDrawingPadding().padding(top = 12.dp), Alignment.TopCenter) {
                    val room = expandedRoom(maxHeight)
                    Column(Modifier.widthIn(max = SHEET_MEASURE)) {
                        DecisionPanel(
                            requests, request, decision, state, features, enabled, onAnswer,
                            onReply = onReply?.let { reply -> { state.expandedFor = null; reply() } },
                            onStop = onStop,
                            room = room,
                            expanded = true,
                        )
                    }
                    SnackbarHost(snackbar)
                }
            }
        }
    }

    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        shape = RoundedCornerShape(topStart = 28.dp, topEnd = 28.dp),
        shadowElevation = 6.dp,
        modifier = modifier.fillMaxWidth(),
    ) {
        // The caller sets the sheet above the keyboard and the navigation
        // bar, so its height is what's left of the screen above them. Its
        // surface reaches the window's sides; what it holds keeps clear of them.
        BoxWithConstraints(Modifier.fillMaxWidth().clearOfSides(), Alignment.TopCenter) {
            val screen = LocalConfiguration.current.screenHeightDp.dp
            val statusBar = with(LocalDensity.current) { WindowInsets.statusBars.getTop(this).toDp() }
            val room = roomFor(
                height = if (maxHeight == Dp.Infinity) screen else maxHeight,
                width = maxWidth,
                above = above().takeOrElse { statusBar + TITLE_BAR },
                statusBar = statusBar,
                screen = screen,
            )
            Column(Modifier.widthIn(max = if (room.fit == Fit.Beside) maxWidth else SHEET_MEASURE)) {
                leading()
                DecisionPanel(
                    requests, request, decision, state, features, enabled, onAnswer,
                    onReply = onReply,
                    onStop = onStop,
                    room = room,
                )
                trailing()
            }
        }
    }
}

/**
 * The room a sheet [height] tall at most and [width] wide has, below what
 * the screen keeps [above] it: the status bar, the conversation's title
 * and whatever shows beneath the title.
 *
 * With room to spare it leaves a glimpse of the conversation too. Short, as
 * a phone on its side or with the keyboard up, it takes all the height below
 * the title, and the answers stay in view, beside the request when there's
 * the width for both or else beneath it. Shorter still, it rises over the
 * title as far as it needs to, but never under the status bar.
 */
internal fun roomFor(height: Dp, width: Dp, above: Dp, statusBar: Dp, screen: Dp): Room {
    val below = height - above
    if (below - GLIMPSE >= TIGHT_ROOM) {
        return Room(below - GLIMPSE, preferred = screen * if (screen < 700.dp) 0.5f else 0.42f, Fit.Stacked)
    }
    val limit = maxOf(below, minOf(MIN_ROOM, height - statusBar), 0.dp)
    return Room(
        limit,
        preferred = limit,
        fit = if (width >= BESIDE_WIDTH) Fit.Beside else Fit.Tight,
        answersWidth = minOf(ANSWERS_WIDTH, width * ANSWERS_WIDTH_SHARE),
    )
}

/** How much of the conversation a tall screen keeps in view above the sheet. */
private val GLIMPSE = 56.dp

/** The conversation's title bar, for a caller that doesn't measure what's above the sheet. */
private val TITLE_BAR = 64.dp

/**
 * The least width at which a short sheet sets its answers beside the
 * request: a phone on its side, even with the list beside the conversation.
 */
internal val BESIDE_WIDTH = 440.dp

/** The most of a short sheet the answers take beneath the request, leaving the rest to the request. */
private const val ANSWERS_SHARE = 0.5f

/** How wide the answers are beside the request, at most, and as a share of the sheet's width. */
private val ANSWERS_WIDTH = 300.dp
private const val ANSWERS_WIDTH_SHARE = 0.42f

/**
 * The least the sheet takes however little the screen leaves: the
 * request's headline above a note and its send button.
 */
internal val MIN_ROOM = 168.dp

/** Below this, the sheet takes the whole height below the title, as [Fit.Tight] or [Fit.Beside]. */
private val TIGHT_ROOM = 400.dp

/**
 * How much of the request stays in view however much the answers want,
 * even at a large font size, and the most of the sheet that may take.
 */
internal val REQUEST_IN_VIEW = 96.dp
internal const val REQUEST_SHARE = 0.3f

/** How much of a tall sheet a request too long for it keeps, with its answers scrolling in the rest where they want more. */
private const val CROWDED_SHARE = 0.45f

/**
 * The whole request uses the full width for its contents. On a short screen
 * its heading scrolls with them so even several decisions leave room to answer.
 */
internal fun expandedRoom(height: Dp): Room =
    Room(height, height, fit = if (height < TIGHT_ROOM) Fit.Tight else Fit.Stacked)

/** The least of the request that stays in view, its headline, while a note is written. */
internal val REQUEST_FLOOR = 56.dp

/** What a note and its buttons take on a short sheet. */
internal val NOTE_ROOM = 112.dp

/** Less of the request than this isn't worth showing; the answers have it. */
private val SLIVER = 32.dp

/** How many lines of a command or patch the sheet shows before offering the whole request. */
private const val INLINE_LINES = 120

/** How many lines of a command or patch the whole request lays out at a time as it scrolls. */
private const val LINES_AT_A_TIME = 50

/**
 * The sheet's height: [limit], the most it may take, and [preferred], the
 * most its request should, so the conversation stays in view on a large screen.
 */
internal data class Room(val limit: Dp, val preferred: Dp, val fit: Fit, val answersWidth: Dp = ANSWERS_WIDTH) {
    /**
     * How much of the height the request keeps when it's above its answers:
     * a share of a short sheet, so it's never decided unseen, and some of
     * any sheet however large the font; more of it when the request doesn't
     * fit in that ([crowded]), so a plan is never a line above its buttons.
     * A note being written takes all the rest.
     */
    fun keep(noting: Boolean, crowded: Boolean = false): Dp = when {
        fit == Fit.Tight && !noting -> limit * ANSWERS_SHARE
        fit == Fit.Stacked && crowded && !noting -> maxOf(limit * CROWDED_SHARE, REQUEST_IN_VIEW)
        // Too short for the headline and a note, as with a phone's large
        // keyboard up on its side: the note being written takes it all.
        noting && limit < REQUEST_FLOOR + NOTE_ROOM -> 0.dp
        else -> minOf(REQUEST_IN_VIEW, maxOf(REQUEST_FLOOR, limit * REQUEST_SHARE), limit)
    }
}

/** How the request and its answers share the sheet. */
internal enum class Fit {
    /** The header stays put, the request scrolls beneath it, and the answers follow. */
    Stacked,

    /** Short: the header scrolls away with the request, and the answers stay in view beneath. */
    Tight,

    /** Short and wide: the answers sit beside the request. */
    Beside,
}

/**
 * The sheet folded away while the person replies instead of deciding: one
 * line saying what still waits, which opens the sheet again.
 */
@Composable
fun DecisionReminder(requests: List<PendingRequest>, state: DecisionSheetState, modifier: Modifier = Modifier) {
    val request = state.current(requests) ?: return
    val decision = remember(request) { Decision(request) }
    val status = LocalStatusColors.current
    val waiting = if (requests.size > 1) "${requests.size} decisions waiting" else "Waiting for your decision"
    Surface(
        onClick = { state.replying = false },
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        shape = RoundedCornerShape(16.dp),
        modifier = modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp)
            .semantics { contentDescription = "$waiting: ${asSentence(decision.headline)} Open to decide." },
    ) {
        Row(Modifier.heightIn(min = 48.dp).padding(horizontal = 14.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(kindIcon(decision.kind), null, tint = status.attention, modifier = Modifier.size(18.dp))
            Spacer(Modifier.width(10.dp))
            Column(Modifier.weight(1f)) {
                Text(waiting, style = MaterialTheme.typography.labelMedium, color = status.attention)
                Text(
                    questionLine(decision),
                    style = MaterialTheme.typography.bodyMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Text("Decide", style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.primary)
        }
    }
}

/** [text] with the full stop it lacks, so what is read out after it stays apart. */
internal fun asSentence(text: String): String = if (text.lastOrNull()?.let { it in ".?!\u2026" } == false) "$text." else text

/** What the sheet is headed with: a small line above, if any, and the question. */
private fun headingOf(decision: Decision): Pair<String?, String> {
    val child = if (decision.fromChildAgent) "From a child agent" else null
    return when {
        decision.kind == DecisionKind.Question && decision.fields.size == 1 -> questionOf(decision.fields[0]).let { (header, question) ->
            listOfNotNull(child, header).joinToString(" · ").ifEmpty { null } to question
        }
        decision.kind == DecisionKind.Question && decision.fields.size > 1 -> child to "${decision.fields.size} questions"
        else -> child to decision.headline
    }
}

private fun questionLine(decision: Decision): String = when (decision.kind) {
    DecisionKind.Question -> decision.fields.firstOrNull()?.let { questionOf(it).second } ?: decision.headline
    else -> decision.material?.text?.lineSequence()?.firstOrNull()?.takeIf { decision.material?.isCommand == true }
        ?: decision.headline
}

/** What a note refuses, as its answer names it, where the request itself has no room: `Deny: cargo publish`. */
internal fun refusalLine(decision: Decision, refusal: Choice): String =
    "${refusal.label.ifBlank { refusal.id }}: ${questionLine(decision)}"

/** A decision's kind, by the desktop's mark for what waits on the person. */
@Composable
private fun kindIcon(kind: DecisionKind) = when (kind) {
    DecisionKind.Question -> DesktopMark.Question
    DecisionKind.Plan -> DesktopMark.Plan
    DecisionKind.Approval, DecisionKind.Consent -> DesktopMark.Permission
}

@Composable
private fun DecisionPanel(
    requests: List<PendingRequest>,
    request: PendingRequest,
    decision: Decision,
    state: DecisionSheetState,
    features: DecisionFeatures,
    enabled: Boolean,
    onAnswer: DecisionAnswer,
    onReply: (() -> Unit)?,
    onStop: (() -> Unit)?,
    room: Room,
    expanded: Boolean = false,
) {
    val position = requests.indexOf(request)
    val sending = state.sendingFor(request.id)
    // A sheet that appears, or turns to another request, under a finger
    // already on its way down mustn't take that tap as an answer.
    var armed by remember(request, enabled) { mutableStateOf(false) }
    LaunchedEffect(request, enabled) {
        if (!enabled) return@LaunchedEffect
        delay(ARM_DELAY)
        armed = true
    }
    val live = enabled && armed && sending == null
    val answers = state.answersFor(request)
    val send: (Choice, List<FieldAnswer>, String) -> Unit = { action, sent, note ->
        state.sends(request.id, action.id)
        onAnswer(request.id, action.id, sent, note) { end ->
            state.sent(request.id, end)
            if (end == AnswerEnd.Taken) {
                // The next waiting request, in the order they came.
                state.selected = requests.getOrNull(position + 1)?.id ?: requests.getOrNull(position - 1)?.id
                state.expandedFor = null
            }
        }
    }
    val step: (Int) -> Unit = { by ->
        requests.getOrNull(position + by)?.let { next ->
            state.selected = next.id
            if (expanded) state.expandedFor = next.id
        }
    }
    val literal = remember(decision) { decision.literal?.text?.lines().orEmpty() }
    val patch = remember(decision) { decision.patch?.text?.lines().orEmpty() }
    // The lines the sheet leaves to the whole request.
    val held = maxOf(literal.size + patch.size - INLINE_LINES, 0)
    // Another request, or this one changed, is read from its start, and
    // nothing measured of the last one counts for it.
    val scroll = remember(request) { ScrollState(0) }
    val headScroll = remember(request) { ScrollState(0) }
    val fit = room.fit
    // Whether the sheet holds back any of the request, which the whole request shows.
    val clipped = !expanded && (scroll.maxValue > 0 || held > 0 || (fit == Fit.Stacked && headScroll.maxValue in 1 until Int.MAX_VALUE))
    // Behind the whole request, this one's end isn't what the person sees.
    if (!expanded && held == 0 && state.expandedFor != request.id) {
        LaunchedEffect(request, scroll, fit) {
            // A headline too long for its place scrolls apart from what it heads.
            snapshotFlow {
                atEnd(scroll.value, scroll.maxValue) && (fit != Fit.Stacked || atEnd(headScroll.value, headScroll.maxValue))
            }.first { it }
            state.noteEnd(request)
        }
    }
    // The field being written in stays in view as the keyboard and the
    // answer's own button take their room from the request. Room given back
    // moves nothing: the person may have scrolled up to read.
    val writing = remember { BringIntoViewRequester() }
    LaunchedEffect(scroll, writing) {
        var room = 0
        snapshotFlow { scroll.viewportSize }.collectLatest { now ->
            val less = now < room
            room = now
            if (less) writing.bringIntoView()
        }
    }
    // Settled once for a request: the room it is then given may hold all of
    // it, which mustn't hand that room back.
    var crowded by remember(request, room) { mutableStateOf(false) }
    LaunchedEffect(request, room, scroll) {
        snapshotFlow { scroll.maxValue in 1 until Int.MAX_VALUE }.first { it }
        crowded = true
    }
    val onExpand = { state.expandedFor = request.id }
    val inline: @Composable (Modifier) -> Unit = { modifier ->
        Column(modifier.padding(horizontal = 20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Spacer(Modifier.size(0.dp))
            Lead(decision)
            decision.literal?.let { MaterialBlock(it, literal.take(INLINE_LINES)) }
            NotesAndFiles(decision)
            val left = INLINE_LINES - literal.size
            decision.patch?.takeIf { left > 0 }?.let { MaterialBlock(it, patch.take(left)) }
            if (held > 0) {
                TextButton(onClick = onExpand, modifier = Modifier.heightIn(min = 48.dp)) {
                    Text("Show all ${literal.size + patch.size} lines")
                }
            }
            Facts(decision)
            Fields(decision, answers, features, live, state, request, send, writing)
            Spacer(Modifier.size(0.dp))
        }
    }

    val header: @Composable (onClose: (() -> Unit)?) -> Unit = { onClose ->
        Header(decision, position, requests.size, enabled, onClose = onClose, onExpand = onExpand.takeIf { clipped }, onStep = step)
    }
    val pinnedHeader: @Composable ((() -> Unit)?) -> Unit = { onClose ->
        Column {
            Column(Modifier.weight(1f, fill = false).verticalScroll(headScroll)) { header(onClose) }
            MoreBelow(headScroll, held = 0, files = 0, style = MaterialTheme.typography.titleLarge)
        }
    }
    val noting = state.notingFor(request.id) != null
    val answersScroll = remember(request) { ScrollState(0) }
    val actions: @Composable (Modifier) -> Unit = { modifier ->
        // Scrolling only in what's left when even the answers don't fit.
        Column(modifier) {
            Column(Modifier.weight(1f, fill = false).verticalScroll(answersScroll)) {
                Actions(decision, answers, features, live, sending, state, request, send, onReply, onStop, read = !decision.readFirst || state.readToEnd(request), compact = fit == Fit.Beside, short = fit != Fit.Stacked)
            }
            if (!noting) MoreAnswers(answersScroll)
        }
    }

    if (expanded) {
        val list = remember(request) { LazyListState() }
        val pinned = fit == Fit.Stacked
        val close = { state.expandedFor = null }
        LaunchedEffect(request, list, headScroll, pinned) {
            snapshotFlow {
                list.layoutInfo.visibleItemsInfo.isNotEmpty() && !list.canScrollForward &&
                    (!pinned || atEnd(headScroll.value, headScroll.maxValue))
            }.first { it }
            state.noteEnd(request)
        }
        // The answers alone may be taller than a landscape screen. Give the
        // request and its scroll hint space of their own, as in the sheet.
        RequestAndAnswers(
            beside = false,
            keep = room.keep(noting, crowded = true),
            modifier = Modifier,
            header = { if (pinned) pinnedHeader(close) },
            body = {
                Column {
                    WholeRequest(
                        decision, literal, patch, list,
                        modifier = Modifier.weight(1f, fill = false),
                        header = { if (!pinned) header(close) },
                    ) {
                        Fields(decision, answers, features, live, state, request, send, writing)
                    }
                    val more by remember(list) { derivedStateOf { list.canScrollForward } }
                    if (decision.readFirst) BelowLine(if (more) "Scroll to read the rest." else "")
                }
            },
            answers = {
                Column {
                    HorizontalDivider(Modifier.padding(top = 8.dp), color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                    actions(Modifier)
                }
            },
        )
        return
    }

    // A note takes the sheet's whole width, so there's room to write it.
    val beside = fit == Fit.Beside && !noting
    // A note that takes the whole sheet says in a line what it refuses.
    val refusing = state.notingFor(request.id)
        ?.takeIf { room.keep(noting = true) == 0.dp }
        ?.let { id -> decision.refusals.firstOrNull { it.id == id } }
    // One layout for every fit: the keyboard coming up for a field in the
    // request changes the fit, and a field composed anew would lose the focus.
    RequestAndAnswers(
        beside = beside,
        keep = room.keep(noting, crowded),
        modifier = Modifier
            .heightIn(max = room.limit)
            .padding(top = if (refusing != null) 6.dp else 12.dp)
            .then(if (fit == Fit.Stacked) Modifier.animateContentSize() else Modifier),
        // On a tall sheet the header stays put while the request scrolls
        // beneath it; on a short one it scrolls away with the request.
        header = {
            if (fit == Fit.Stacked && refusing == null) pinnedHeader(null)
        },
        body = {
            if (refusing != null) {
                // The note has all the room there is.
            } else {
                Column(if (beside) Modifier.semantics { isTraversalGroup = true } else Modifier) {
                    Column(
                        Modifier.weight(1f, fill = false)
                            .then(if (fit == Fit.Stacked) Modifier.heightIn(max = room.preferred) else Modifier)
                            .verticalScroll(scroll),
                    ) {
                        if (fit != Fit.Stacked) header(null)
                        inline(Modifier)
                    }
                    if (beside && decision.readFirst) MoreBelow(scroll, held, decision.files.size)
                }
            }
        },
        answers = {
            if (beside) {
                Row {
                    VerticalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                    actions(Modifier.width(room.answersWidth).semantics { isTraversalGroup = true })
                }
            } else Column {
                if (decision.readFirst && !noting) MoreBelow(scroll, held, decision.files.size)
                if (refusing != null) {
                    Text(
                        refusalLine(decision, refusing),
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.fillMaxWidth().padding(horizontal = 20.dp),
                    )
                } else {
                    HorizontalDivider(Modifier.padding(top = 8.dp), color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                }
                actions(Modifier)
            }
        },
    )
}

/**
 * The request above its answers. The answers take what they need, but the
 * request's [header], pinned above it up to a share of the height, and
 * at least [keep] of its [body] stay in view: the answers are measured within what's left after those,
 * and scroll if even that isn't enough; the body has the rest.
 *
 * With the answers [beside] it, the body has the width they leave.
 */
@Composable
private fun RequestAndAnswers(
    beside: Boolean,
    keep: Dp,
    modifier: Modifier,
    header: @Composable () -> Unit,
    body: @Composable () -> Unit,
    answers: @Composable () -> Unit,
) {
    Layout(contents = listOf(header, body, answers), modifier = modifier) { (headerPart, bodyPart, answersPart), constraints ->
        val loose = constraints.copy(minHeight = 0)
        if (beside) {
            val end = answersPart.map { it.measure(loose.copy(minWidth = 0)) }
            val width = (constraints.maxWidth - end.sumOf { it.width }).coerceAtLeast(0)
            val start = bodyPart.map { it.measure(loose.copy(minWidth = width, maxWidth = width)) }
            return@Layout layout(constraints.maxWidth, (start + end).maxOfOrNull { it.height } ?: 0) {
                start.forEach { it.placeRelative(0, 0) }
                end.forEach { it.placeRelative(width, 0) }
            }
        }
        if (!constraints.hasBoundedHeight) {
            val placed = (headerPart + bodyPart + answersPart).map { it.measure(loose) }
            return@Layout layout(
                (placed.maxOfOrNull { it.width } ?: 0).coerceIn(constraints.minWidth, constraints.maxWidth),
                placed.sumOf { it.height }.coerceAtLeast(constraints.minHeight),
            ) {
                var y = 0
                placed.forEach { it.placeRelative(0, y); y += it.height }
            }
        }
        val most = constraints.maxHeight
        val top = headerPart.map { it.measure(loose.copy(maxHeight = headerRoom(most))) }
        val topHeight = top.sumOf { it.height }
        val answerHeight = answersRoom(most, topHeight, keep.roundToPx())
        val bottom = answersPart.map { it.measure(loose.copy(maxHeight = answerHeight)) }
        val bottomHeight = bottom.sumOf { it.height }
        val left = (most - topHeight - bottomHeight).let { if (it < SLIVER.roundToPx()) 0 else it }
        val middle = bodyPart.map { it.measure(loose.copy(maxHeight = left)) }
        val placed = top + middle + bottom
        val width = (placed.maxOfOrNull { it.width } ?: 0).coerceIn(constraints.minWidth, constraints.maxWidth)
        layout(width, placed.sumOf { it.height }.coerceIn(constraints.minHeight, most)) {
            var y = 0
            placed.forEach { it.placeRelative(0, y); y += it.height }
        }
    }
}

/**
 * The most height a pinned header takes of [most]: a long question at a
 * large font scrolls within it rather than crowd out its choices.
 */
internal fun headerRoom(most: Int): Int = (most * HEADER_SHARE).toInt()

/** The most of the sheet a pinned header takes. */
private const val HEADER_SHARE = 0.4f

/**
 * The most height the answers take of [most], below a pinned [header],
 * leaving the request's body [keep]; but never less than a share of the
 * sheet, so the answers stay reachable however large the header.
 */
internal fun answersRoom(most: Int, header: Int, keep: Int): Int =
    maxOf(most - header - keep, (most * ANSWERS_FLOOR).toInt(), 0).coerceAtMost(most)

/** The least share of the sheet the answers have, however much the request keeps. */
private const val ANSWERS_FLOOR = 0.3f

/** Whether a scroll that has been laid out shows the end of what it holds. */
internal fun atEnd(value: Int, most: Int): Boolean = most != Int.MAX_VALUE && value >= most

/**
 * How much of a request is still to be read: [below] lines beneath what
 * shows, and [held] that only the whole request has.
 */
internal fun moreBelow(below: Int, held: Int, files: Int): String {
    val lines = below + held
    val count = if (lines < 20) "$lines" else "About ${(lines + 5) / 10 * 10}"
    return when {
        lines == 0 -> ""
        held > 0 -> "$count more ${if (lines == 1) "line" else "lines"}. Show all of them to read the rest."
        files > 1 -> "Scroll to see all $files files."
        lines == 1 -> "One more line. Scroll to read it."
        else -> "$count more lines. Scroll to read the rest."
    }
}

/**
 * The line beneath a request, or a headline too long for its place, that says
 * how much of it is still out of view, so that part of it is never taken for
 * all of it; its lines are as tall as [style]'s. It keeps its place at the
 * end, so reaching that moves nothing.
 */
@Composable
private fun MoreBelow(scroll: ScrollState, held: Int, files: Int, style: TextStyle = MaterialTheme.typography.bodyMedium) {
    val line = with(LocalDensity.current) {
        val height = style.lineHeight
        if (height.isSp) height.toPx() else 20.dp.toPx()
    }
    val overflows by remember(scroll) { derivedStateOf { scroll.maxValue in 1 until Int.MAX_VALUE } }
    val says by remember(scroll, held, files, line) {
        derivedStateOf {
            val below = if (scroll.maxValue == Int.MAX_VALUE) 0 else scroll.maxValue - scroll.value
            moreBelow(ceil(below / line).toInt(), held, files)
        }
    }
    if (overflows || held > 0) BelowLine(says)
}

/**
 * The line beneath answers that don't all fit, so that the first of them is
 * never taken for the only one. It keeps its place, as [MoreBelow] does.
 */
@Composable
private fun MoreAnswers(scroll: ScrollState) {
    val overflows by remember(scroll) { derivedStateOf { scroll.maxValue in 1 until Int.MAX_VALUE } }
    val more by remember(scroll) { derivedStateOf { !atEnd(scroll.value, scroll.maxValue) } }
    if (overflows) Box(Modifier.padding(bottom = 8.dp)) { BelowLine(if (more) "More answers below." else "") }
}

@Composable
private fun BelowLine(says: String) {
    Text(
        says,
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.fillMaxWidth().padding(start = 20.dp, end = 20.dp, top = 6.dp),
    )
}

/**
 * The whole request, filling the screen: a command or patch of any length
 * scrolls, laid out a stretch at a time as it comes into view.
 */
@Composable
private fun WholeRequest(
    decision: Decision,
    literal: List<String>,
    patch: List<String>,
    list: LazyListState,
    modifier: Modifier,
    header: @Composable () -> Unit,
    fields: @Composable () -> Unit,
) {
    val literalChunks = remember(literal) { literal.chunked(LINES_AT_A_TIME) }
    val patchChunks = remember(patch) { patch.chunked(LINES_AT_A_TIME) }
    SelectionContainer(modifier) {
        LazyColumn(state = list) {
            item {
                header()
                Column(Modifier.padding(start = 20.dp, end = 20.dp, top = 12.dp, bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Lead(decision)
                }
            }
            decision.literal?.let { material ->
                itemsIndexed(literalChunks) { index, chunk ->
                    MaterialChunk(material, chunk, first = index == 0, last = index == literalChunks.lastIndex, Modifier.padding(horizontal = 20.dp))
                }
            }
            if (decision.notes.isNotEmpty() || decision.files.isNotEmpty()) {
                item {
                    Column(Modifier.padding(horizontal = 20.dp, vertical = 12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) { NotesAndFiles(decision) }
                }
            }
            decision.patch?.let { material ->
                itemsIndexed(patchChunks) { index, chunk ->
                    MaterialChunk(material, chunk, first = index == 0, last = index == patchChunks.lastIndex, Modifier.padding(horizontal = 20.dp))
                }
            }
            item {
                Column(Modifier.padding(start = 20.dp, end = 20.dp, top = 12.dp, bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Facts(decision)
                    fields()
                }
            }
        }
    }
}

@Composable
private fun Header(
    decision: Decision,
    position: Int,
    count: Int,
    enabled: Boolean,
    onClose: (() -> Unit)?,
    onExpand: (() -> Unit)?,
    onStep: (Int) -> Unit,
) {
    val status = LocalStatusColors.current
    if (count > 1) {
        // Each waiting request in turn, so several can be handled in a row,
        // on a line of its own so the question keeps the width.
        Row(Modifier.fillMaxWidth().padding(start = 20.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(
                "Decision ${position + 1} of $count",
                style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.weight(1f).semantics { liveRegion = LiveRegionMode.Polite },
            )
            IconButton(onClick = { onStep(-1) }, enabled = position > 0) {
                Icon(Icons.AutoMirrored.Outlined.KeyboardArrowLeft, "Previous decision")
            }
            IconButton(onClick = { onStep(1) }, enabled = position < count - 1) {
                Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, "Next decision")
            }
        }
    }
    Row(Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(start = 20.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(kindIcon(decision.kind), null, tint = status.attention, modifier = Modifier.size(22.dp))
        Spacer(Modifier.width(10.dp))
        Column(Modifier.weight(1f).padding(end = 16.dp)) {
            val (eyebrow, headline) = headingOf(decision)
            eyebrow?.let { Text(it, style = MaterialTheme.typography.labelLarge, color = status.attention) }
            Text(headline, style = MaterialTheme.typography.titleLarge, modifier = Modifier.semantics { heading() })
        }
        onExpand?.let {
            IconButton(onClick = it) { Icon(Icons.Outlined.OpenInFull, "Show the whole request") }
        }
        onClose?.let {
            IconButton(onClick = it) { Icon(Icons.Outlined.Close, "Show less") }
        }
    }
    if (!enabled) {
        Text(
            "Not connected. You can answer once the computer is back.",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(horizontal = 20.dp, vertical = 2.dp),
        )
    }
}

/** What the request says: the agent's reason, a plan, or what a question adds. */
@Composable
private fun Lead(decision: Decision) {
    when (decision.kind) {
        DecisionKind.Question -> when {
            decision.fields.isEmpty() && decision.prose.isNotBlank() -> WholeText(decision.prose)
            else -> decision.questionNote?.let {
                Text(it, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        DecisionKind.Plan -> Surface(
            color = MaterialTheme.colorScheme.surfaceContainerHighest,
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Box(Modifier.padding(horizontal = 4.dp, vertical = 8.dp)) { WholeText(decision.prose) }
        }
        else -> when {
            decision.prose.isBlank() -> Unit
            decision.proseIsMarkdown -> WholeText(decision.prose)
            // Plain, so nothing the agent wrote is drawn as anything else.
            else -> SelectionContainer { Text(withAddresses(decision.prose), style = MaterialTheme.typography.bodyLarge) }
        }
    }
    if (!decision.answerable) {
        Text(
            "This can't be answered from the phone. Answer it on the computer, or stop the turn.",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** What a command or a patch doesn't show by itself: what else would happen, and which files it is for. */
@Composable
private fun NotesAndFiles(decision: Decision) {
    decision.notes.forEach { Text(it, style = MaterialTheme.typography.bodyLarge) }
    if (decision.files.isNotEmpty()) {
        Fact(if (decision.files.size == 1) "File" else "${decision.files.size} files", decision.files.joinToString("\n"))
    }
}

/** The request's named facts, such as the folder a command runs in. */
@Composable
private fun Facts(decision: Decision) {
    decision.details.forEach { Fact(it.label, it.value) }
    decision.workingDirectory?.let { WorkingDirectory(it, decision.directoryIsSessions) }
}

/** A fact beneath its name, which is set apart from it. */
@Composable
private fun Fact(label: String, value: String) {
    Column(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}, verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        SelectionContainer { Text(value, style = MaterialTheme.typography.bodyMedium) }
    }
}

/** The questions to answer, a form's fields, or a plan's feedback. */
@Composable
private fun Fields(
    decision: Decision,
    answers: Answers,
    features: DecisionFeatures,
    live: Boolean,
    state: DecisionSheetState,
    request: PendingRequest,
    send: (Choice, List<FieldAnswer>, String) -> Unit,
    /** Brings the field being written in into view. */
    writing: BringIntoViewRequester,
) {
    decision.fields.forEachIndexed { index, field ->
        FieldView(
            field = field,
            answers = answers,
            typed = decision.takesTyped(field, features.typedAnswers),
            enabled = live,
            // One question is the sheet's own heading.
            showQuestion = decision.kind != DecisionKind.Plan && !(decision.kind == DecisionKind.Question && decision.fields.size == 1),
            plan = decision.kind == DecisionKind.Plan,
            sendsOnTap = decision.answersOnTap,
            last = index == decision.fields.lastIndex,
            writing = writing,
            onChange = { state.setAnswers(request.id, it) },
            onChose = { chosen ->
                val primary = decision.primary
                if (decision.answersOnTap && primary != null) send(primary, decision.answers(chosen), "")
            },
            onDone = {
                val primary = decision.primary
                if (decision.kind == DecisionKind.Question && primary != null && decision.complete(answers)) {
                    send(primary, decision.answers(answers), "")
                }
            },
        )
        if (index < decision.fields.lastIndex) HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
    }
    val addresses = remember(decision) { questionAddresses(decision) }
    if (addresses.isNotEmpty()) OpenAddresses(addresses)
}

/**
 * The web pages a question names in its words or its choices, to read before
 * answering. One without fields is set as text whose addresses open.
 */
internal fun questionAddresses(decision: Decision): List<String> {
    if (decision.kind != DecisionKind.Question || decision.fields.isEmpty()) return emptyList()
    val said = listOfNotNull(decision.questionNote) + decision.fields.flatMap { field ->
        listOf(field.label, field.description) + field.choices.flatMap { listOf(it.label, it.description) }
    }
    return said.flatMap { text -> webAddresses(text).map { text.substring(it) } }.distinct()
}

/** Opens each of [addresses], named in full, in the browser; the decision stays as it is. */
@Composable
private fun OpenAddresses(addresses: List<String>) {
    val uris = LocalUriHandler.current
    var unopened by remember { mutableStateOf(false) }
    Column {
        addresses.forEach { address ->
            TextButton(onClick = { unopened = !uris.opened(address) }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Open $address") }
        }
        if (unopened) Text(NO_BROWSER, style = MaterialTheme.typography.bodyMedium, color = LocalStatusColors.current.attention)
    }
}

/** Markdown the person answers for, all of it: its text as written where Markdown would pass over any. */
@Composable
private fun WholeText(text: String) {
    val blocks = remember(text) { wholeMarkdown(text) }
    if (blocks == null) {
        SelectionContainer { Text(withAddresses(text), style = MaterialTheme.typography.bodyLarge, modifier = Modifier.fillMaxWidth()) }
    } else {
        MarkdownBlocks(blocks, Modifier.fillMaxWidth(), MaterialTheme.typography.bodyLarge, whole = true)
    }
}

/**
 * A command or patch in full, monospaced and wrapped so none of it is out
 * of sight. A patch marks each line it adds or removes with its sign as well
 * as its colour.
 */
@Composable
private fun MaterialBlock(material: Material, lines: List<String>) {
    SelectionContainer { MaterialChunk(material, lines, first = true, last = true) }
}

/** [lines] of a command or patch, the [first] and [last] of them rounding off its block. */
@Composable
private fun MaterialChunk(material: Material, lines: List<String>, first: Boolean, last: Boolean, modifier: Modifier = Modifier) {
    val round = CornerSize(12.dp)
    val none = CornerSize(0.dp)
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHighest,
        shape = RoundedCornerShape(if (first) round else none, if (first) round else none, if (last) round else none, if (last) round else none),
        modifier = modifier.fillMaxWidth(),
    ) {
        val edges = Modifier.padding(top = if (first) 10.dp else 0.dp, bottom = if (last) 10.dp else 0.dp)
        if (material.isDiff) {
            Column(edges) { lines.forEach { line -> DiffLine(line) } }
        } else {
            Text(
                lines.joinToString("\n"),
                style = MaterialTheme.typography.bodyMedium,
                fontFamily = FontFamily.Monospace,
                modifier = edges.padding(horizontal = 14.dp),
            )
        }
    }
}

@Composable
private fun DiffLine(line: String) {
    val dark = MaterialTheme.colorScheme.surface.luminance() < 0.5f
    val (background, foreground) = when {
        line.startsWith("+++") || line.startsWith("---") -> Color.Transparent to MaterialTheme.colorScheme.onSurfaceVariant
        line.startsWith("+") -> (if (dark) Color(0x332E7D32) else Color(0x1F2E7D32)) to (if (dark) Color(0xFFA5D6A7) else Color(0xFF1B5E20))
        line.startsWith("-") -> (if (dark) Color(0x33C62828) else Color(0x1FC62828)) to (if (dark) Color(0xFFEF9A9A) else Color(0xFFB71C1C))
        line.startsWith("@@") -> Color.Transparent to MaterialTheme.colorScheme.primary
        else -> Color.Transparent to MaterialTheme.colorScheme.onSurface
    }
    Text(
        line.ifEmpty { " " },
        style = MaterialTheme.typography.bodySmall,
        fontFamily = FontFamily.Monospace,
        color = foreground,
        modifier = Modifier.fillMaxWidth().background(background).padding(horizontal = 14.dp, vertical = 1.dp),
    )
}

@Composable
private fun WorkingDirectory(directory: String, sessions: Boolean) {
    Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.semantics(mergeDescendants = true) {}) {
        Icon(Icons.Outlined.Folder, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(6.dp))
        Text(
            // Where the request doesn't say, the session's folder is all that is known.
            if (sessions) "The chat's folder: $directory" else "In $directory",
            style = MaterialTheme.typography.bodySmall,
            fontFamily = FontFamily.Monospace,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/**
 * The short and the long of a question: providers put the header and the
 * question itself in either of label and description, so the shorter one is
 * the header.
 */
private fun questionOf(field: RequestField): Pair<String?, String> {
    val parts = listOf(field.label.trim(), field.description.trim()).filter { it.isNotEmpty() }
    return when (parts.size) {
        0 -> null to "Your answer"
        1 -> null to parts[0]
        else -> if (parts[0].length <= parts[1].length) parts[0] to parts[1] else parts[1] to parts[0]
    }
}

@Composable
private fun FieldView(
    field: RequestField,
    answers: Answers,
    typed: Boolean,
    enabled: Boolean,
    showQuestion: Boolean,
    plan: Boolean,
    sendsOnTap: Boolean,
    last: Boolean,
    writing: BringIntoViewRequester,
    onChange: (Answers) -> Unit,
    onChose: (Answers) -> Unit,
    onDone: () -> Unit,
) {
    val status = LocalStatusColors.current
    val (header, question) = questionOf(field)
    val value = answers[field.id]
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        if (showQuestion) {
            header?.let { Text(it, style = MaterialTheme.typography.labelLarge, color = status.attention) }
            Text(question, style = MaterialTheme.typography.titleMedium, modifier = Modifier.semantics { heading() })
        }
        when {
            field.multiple && field.choices.isNotEmpty() -> "Choose any that apply."
            sendsOnTap -> "Tap an answer to send it."
            else -> null
        }?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant) }
        if (field.choices.isNotEmpty()) {
            Column(Modifier.selectableGroup(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                field.choices.forEach { choice ->
                    ChoiceRow(
                        choice = choice,
                        selected = value?.chosen?.contains(choice.id) == true,
                        multiple = field.multiple,
                        sends = sendsOnTap,
                        enabled = enabled,
                    ) {
                        // An answer sent on tap is sent again by a second
                        // tap, as after a send that didn't go through.
                        val next = if (sendsOnTap) answers + (field.id to FieldValue(chosen = listOf(choice.id))) else choose(answers, field, choice.id)
                        onChange(next)
                        if (next[field.id]?.chosen?.contains(choice.id) == true) onChose(next)
                    }
                }
            }
        }
        if (typed) {
            val text = value?.typed.orEmpty()
            var focused by remember { mutableStateOf(false) }
            OutlinedTextField(
                value = text,
                onValueChange = { onChange(type(answers, field, it)) },
                placeholder = {
                    Text(
                        when {
                            plan -> "What should change"
                            field.choices.isNotEmpty() -> "Or type your own answer"
                            else -> "Your answer"
                        },
                    )
                },
                visualTransformation = if (field.secret) PasswordVisualTransformation() else VisualTransformation.None,
                // A secret is kept out of the keyboard's suggestions and what it learns.
                keyboardOptions = KeyboardOptions(
                    keyboardType = if (field.secret) KeyboardType.Password else KeyboardType.Text,
                    imeAction = when {
                        plan -> ImeAction.Default
                        last -> ImeAction.Send
                        else -> ImeAction.Next
                    },
                ),
                keyboardActions = KeyboardActions(onSend = { onDone() }),
                singleLine = !plan,
                minLines = if (plan) 2 else 1,
                maxLines = if (plan) 6 else 1,
                enabled = enabled,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth()
                    .then(if (focused) Modifier.bringIntoViewRequester(writing) else Modifier)
                    .onFocusChanged { focused = it.isFocused }
                    .escapeLeavesField(LocalFocusManager.current),
            )
        }
    }
}

/**
 * One answer to choose: its label, and beneath it the description the agent
 * gave, in full however long. Chosen reads by its mark and its border as
 * well as its colour.
 */
@Composable
private fun ChoiceRow(choice: Choice, selected: Boolean, multiple: Boolean, sends: Boolean, enabled: Boolean, onClick: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Surface(
        shape = RoundedCornerShape(12.dp),
        color = if (selected) colors.secondaryContainer else colors.surfaceContainerHigh,
        contentColor = if (selected) colors.onSecondaryContainer else colors.onSurface,
        border = BorderStroke(if (selected) 2.dp else 1.dp, if (selected) colors.secondary else colors.outlineVariant),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(
            Modifier
                .then(
                    if (sends) {
                        // Choosing sends it, so it is a button that says so.
                        Modifier
                            .clickable(enabled = enabled, role = Role.Button, onClickLabel = "Answer ${choice.label.ifBlank { choice.id }}", onClick = onClick)
                            .semantics { this.selected = selected }
                    } else {
                        Modifier.selectable(
                            selected = selected,
                            enabled = enabled,
                            role = if (multiple) Role.Checkbox else Role.RadioButton,
                            onClick = onClick,
                        )
                    },
                )
                .heightIn(min = 56.dp)
                .padding(horizontal = 14.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(
                when {
                    multiple && selected -> Icons.Outlined.CheckBox
                    multiple -> Icons.Outlined.CheckBoxOutlineBlank
                    selected -> Icons.Outlined.RadioButtonChecked
                    else -> Icons.Outlined.RadioButtonUnchecked
                },
                contentDescription = null,
                tint = if (selected) colors.secondary else colors.onSurfaceVariant,
                modifier = Modifier.size(22.dp),
            )
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(choice.label.ifBlank { choice.id }, style = MaterialTheme.typography.titleMedium)
                if (choice.description.isNotBlank()) {
                    Text(
                        choice.description,
                        style = MaterialTheme.typography.bodyMedium,
                        color = LocalContentColor.current.copy(alpha = 0.78f),
                    )
                }
            }
        }
    }
}

/**
 * The answers, at the foot of the sheet where the thumb is: the one safe
 * affirmative action filled and full width; broader grants and refusals
 * outlined beneath it; replying instead as text.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Actions(
    decision: Decision,
    answers: Answers,
    features: DecisionFeatures,
    live: Boolean,
    sending: String?,
    state: DecisionSheetState,
    request: PendingRequest,
    send: (Choice, List<FieldAnswer>, String) -> Unit,
    onReply: (() -> Unit)?,
    onStop: (() -> Unit)?,
    /** Whether the request was read as far as recommending an answer takes. */
    read: Boolean,
    compact: Boolean,
    short: Boolean,
) {
    val noting = state.notingFor(request.id)?.let { id -> decision.refusals.firstOrNull { it.id == id } }
    Column(
        Modifier.fillMaxWidth().padding(horizontal = 20.dp, vertical = if (noting != null) 8.dp else 12.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        if (noting != null) {
            NoteComposer(
                compact = compact,
                short = short,
                refusal = noting,
                note = state.noteFor(request.id),
                live = live,
                sending = sending == noting.id,
                onNote = { state.setNote(request.id, it) },
                onCancel = { state.setNoting(request.id, null) },
                onSend = { send(noting, emptyList(), state.noteFor(request.id).trim()) },
            )
            return@Column
        }
        if (!decision.answerable) {
            onStop?.let { stop -> OutlinedButton(onClick = stop, modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)) { Text("Stop the turn") } }
            onReply?.let { reply -> ReplyButton(reply) }
            return@Column
        }
        val primary = decision.primary
        val answered = decision.answers(answers)
        if (decision.unshown.isNotEmpty()) {
            Text(decision.unshown, style = MaterialTheme.typography.bodyMedium, color = LocalStatusColors.current.attention)
        }
        when (decision.kind) {
            DecisionKind.Question -> {
                // One question answered on tap needs no button, but what was
                // typed does, and several questions are sent together.
                val typedSomething = decision.fields.any { field -> answers[field.id]?.typed?.isNotBlank() == true }
                if (primary != null && (!decision.answersOnTap || typedSomething)) {
                    PrimaryButton(
                        label = decision.submitLabel(answers),
                        enabled = live && decision.complete(answers),
                        sending = sending == primary.id,
                    ) { send(primary, answered, "") }
                }
                // At either end, or each on its own line in a narrow column.
                FlowRow(
                    horizontalArrangement = if (decision.refusals.isEmpty()) Arrangement.End else Arrangement.SpaceBetween,
                    itemVerticalAlignment = Alignment.CenterVertically,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    decision.refusals.forEach { refusal ->
                        TextButton(onClick = { send(refusal, emptyList(), "") }, enabled = live, modifier = Modifier.heightIn(min = 48.dp)) {
                            Progress(sending == refusal.id)
                            ButtonLabel(refusal.label.ifBlank { refusal.id })
                        }
                    }
                    onReply?.let { ReplyButton(it) }
                }
            }
            else -> {
                // Once the person says what a plan should change, keeping it
                // planning is what sends that; approving would drop it.
                val revised = decision.kind == DecisionKind.Plan && answered.isNotEmpty()
                if (revised) {
                    Text(
                        "Approving would drop what you wrote. Keep planning sends it.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                // What sends the person's words is the one to tap.
                val keep = decision.refusals.firstOrNull().takeIf { revised }
                (keep ?: primary)?.let { action ->
                    PrimaryButton(
                        action.label.ifBlank { action.id },
                        enabled = live,
                        sending = sending == action.id,
                        // In the same place either way, so reading to the end moves nothing.
                        recommended = keep != null || (read && decision.recommendsPrimary),
                    ) {
                        send(action, answered, "")
                    }
                }
                val secondary = (if (keep != null) listOfNotNull(primary) else emptyList()) + (decision.others - setOfNotNull(keep))
                buttonRows(secondary).forEach { row ->
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        row.forEach { action ->
                            val takesNote = features.notes && action.note
                            SecondaryButton(
                                action = action,
                                enabled = live && !(revised && (action == primary || action in decision.alternatives)),
                                sending = sending == action.id,
                                modifier = Modifier.weight(1f).fillMaxRowHeight(),
                            ) {
                                if (takesNote) state.setNoting(request.id, action.id) else send(action, answered, "")
                            }
                        }
                    }
                }
                decision.described.forEach { action ->
                    Text(
                        "${action.termsLabel}: ${action.description}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                onReply?.let { Box(Modifier.fillMaxWidth(), Alignment.Center) { ReplyButton(it) } }
            }
        }
    }
}

@Composable
private fun ReplyButton(onReply: () -> Unit) {
    TextButton(onClick = onReply, modifier = Modifier.heightIn(min = 48.dp)) { ButtonLabel("Reply without deciding") }
}

/**
 * A button's label on one line, which shrinks a little to fit a narrow
 * column before it gives up the end of its words.
 */
@Composable
internal fun ButtonLabel(label: String) {
    val size = LocalTextStyle.current.fontSize
    Text(
        label,
        maxLines = 1,
        softWrap = false,
        overflow = TextOverflow.Ellipsis,
        autoSize = if (size.isSp) TextAutoSize.StepBased(minFontSize = size * LABEL_SHRINK, maxFontSize = size) else null,
    )
}

/** The most width a note's send button takes beside the note. */
private val SEND_WIDTH = 200.dp

/** How small a button's label may shrink to keep to one line. */
private const val LABEL_SHRINK = 0.8f

@Composable
private fun Progress(visible: Boolean) {
    if (visible) {
        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = LocalContentColor.current)
        Spacer(Modifier.width(8.dp))
    }
}

@Composable
private fun PrimaryButton(label: String, enabled: Boolean, sending: Boolean, recommended: Boolean = true, onClick: () -> Unit) {
    val modifier = Modifier.fillMaxWidth().heightIn(min = 52.dp)
    val content: @Composable RowScope.() -> Unit = {
        Progress(sending)
        ButtonLabel(label)
    }
    if (recommended) {
        Button(onClick = onClick, enabled = enabled, modifier = modifier, content = content)
    } else {
        OutlinedButton(onClick = onClick, enabled = enabled, modifier = modifier, content = content)
    }
}

@Composable
private fun SecondaryButton(
    action: Choice,
    enabled: Boolean,
    sending: Boolean,
    modifier: Modifier,
    onClick: () -> Unit,
) {
    val rule = action.ruleAction != null
    OutlinedButton(
        onClick = onClick,
        enabled = enabled,
        modifier = modifier.heightIn(min = 48.dp),
        // A pill would clip the first and last lines of a tall button.
        shape = if (rule) MaterialTheme.shapes.large else ButtonDefaults.outlinedShape,
    ) {
        Progress(sending)
        val label = action.label.ifBlank { action.id }
        if (rule) {
            Text(label, textAlign = TextAlign.Center)
        } else {
            Text(label, maxLines = 2, overflow = TextOverflow.Ellipsis, textAlign = TextAlign.Center)
        }
    }
}

/**
 * Refusing with a note to the agent: what to do instead, sent with the
 * refusal. The note may run to several lines, so the keyboard's enter key
 * starts a new one and the button sends it. [compact], on a short, wide
 * sheet such as a phone on its side, sets the note between its back and
 * send buttons, so both stay in view with the keyboard up. On any [short]
 * sheet the note starts a line tall and grows as it's written.
 */
@Composable
private fun NoteComposer(
    compact: Boolean,
    short: Boolean,
    refusal: Choice,
    note: String,
    live: Boolean,
    sending: Boolean,
    onNote: (String) -> Unit,
    onCancel: () -> Unit,
    onSend: () -> Unit,
) {
    val label = refusal.label.ifBlank { refusal.id }
    val focusManager = LocalFocusManager.current
    val field: @Composable (Modifier) -> Unit = { modifier ->
        OutlinedTextField(
            value = note,
            onValueChange = onNote,
            label = { Text("Note to the agent (optional)", maxLines = 1, overflow = TextOverflow.Ellipsis) },
            placeholder = { Text("What to do instead") },
            minLines = if (short) 1 else 2,
            maxLines = if (compact) 3 else 5,
            enabled = live,
            shape = RoundedCornerShape(12.dp),
            keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
            modifier = modifier.escapeLeavesField(focusManager),
        )
    }
    val sendButton: @Composable () -> Unit = {
        Button(onClick = onSend, enabled = live, modifier = Modifier.heightIn(min = 48.dp)) {
            Progress(sending)
            ButtonLabel(if (note.isBlank()) label else "$label with note")
        }
    }
    // The field stays in one place in the composition however it's laid
    // out, so a sheet that turns short as the keyboard opens keeps it focused.
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.Bottom) {
        if (compact) {
            IconButton(onClick = onCancel, enabled = !sending, modifier = Modifier.padding(bottom = 4.dp)) {
                Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back to the answers")
            }
        }
        field(Modifier.weight(1f))
        // Beside the note, the button's label shrinks to fit a capped width,
        // so the note keeps room at any font size.
        if (compact) Box(Modifier.widthIn(max = SEND_WIDTH).padding(bottom = 4.dp)) { sendButton() }
    }
    if (!compact) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = onCancel, enabled = !sending, modifier = Modifier.heightIn(min = 48.dp)) { Text("Back") }
            Spacer(Modifier.weight(1f))
            sendButton()
        }
    }
}
