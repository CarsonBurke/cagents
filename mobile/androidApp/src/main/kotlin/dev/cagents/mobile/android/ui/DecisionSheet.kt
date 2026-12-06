package dev.cagents.mobile.android.ui

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.HelpOutline
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowLeft
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.CheckBox
import androidx.compose.material.icons.outlined.CheckBoxOutlineBlank
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Folder
import androidx.compose.material.icons.outlined.OpenInFull
import androidx.compose.material.icons.outlined.PanTool
import androidx.compose.material.icons.outlined.RadioButtonChecked
import androidx.compose.material.icons.outlined.RadioButtonUnchecked
import androidx.compose.material.icons.outlined.VerifiedUser
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import dev.cagents.mobile.client.Answers
import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.client.DecisionKind
import dev.cagents.mobile.client.Material
import dev.cagents.mobile.client.choose
import dev.cagents.mobile.client.initialAnswers
import dev.cagents.mobile.client.type
import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestField
import kotlinx.coroutines.delay
import kotlin.time.Duration.Companion.milliseconds

/** How long a decision waits before taking a tap, so one meant for what was there before can't answer it. */
private val ARM_DELAY = 500.milliseconds

/** The widest a decision reads at, on a tablet or a phone on its side. */
private val SHEET_MEASURE = 720.dp

/** How a decision answers: the chosen action, the answers, a note, and whether the computer took it. */
typealias DecisionAnswer = (request: String, action: String, answers: List<FieldAnswer>, note: String, done: (Boolean) -> Unit) -> Unit

/**
 * What the person has done towards the decisions of one conversation: which
 * request they are looking at, what they have chosen and typed for each, a
 * note they are writing, and whether they put the sheet aside to reply
 * instead. Any screen that shows a conversation's requests holds one, so the
 * Attention list can open the same sheet for a request it lists.
 */
@Stable
class DecisionSheetState internal constructor(selected: String?) {
    /** The request in front of the person, by ID; the first when it is gone. */
    var selected by mutableStateOf(selected)

    /** Whether the person chose to reply without deciding, which folds the sheet away until they open it again. */
    var replying by mutableStateOf(false)

    /** Whether the sheet fills the screen, to read a long command or patch. */
    var expanded by mutableStateOf(false)

    private val answers = mutableStateMapOf<String, Answers>()
    private val notes = mutableStateMapOf<String, String>()
    private val noting = mutableStateMapOf<String, String>()

    /** The action being sent for a request, while it is on its way. */
    private val sending = mutableStateMapOf<String, String>()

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
    internal fun setSending(request: String, action: String?) {
        if (action == null) sending -= request else sending[request] = action
    }

    /** The request to show of [requests]: the one selected, else the first. */
    fun current(requests: List<PendingRequest>): PendingRequest? =
        requests.firstOrNull { it.id == selected } ?: requests.firstOrNull()

    /** Shows [request] next, as the Attention list does when the person picks one. */
    fun open(request: String) {
        selected = request
        replying = false
    }

    /** Forgets what was answered of requests no longer pending. */
    internal fun keepOnly(requests: List<PendingRequest>) {
        val ids = requests.mapTo(HashSet()) { it.id }
        listOf(answers, notes, noting, sending).forEach { map -> map.keys.retainAll(ids) }
    }
}

/** A [DecisionSheetState] kept for as long as its caller, starting at [request] when given. */
@Composable
fun rememberDecisionSheetState(key: Any, request: String? = null): DecisionSheetState =
    remember(key) { DecisionSheetState(request) }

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
    modifier: Modifier = Modifier,
    trailing: @Composable () -> Unit = {},
) {
    LaunchedEffect(requests) { state.keepOnly(requests) }
    val request = state.current(requests) ?: return
    val decision = remember(request, directory) { Decision(request, directory) }
    val screen = LocalConfiguration.current.screenHeightDp.dp
    val keyboard = with(LocalDensity.current) { WindowInsets.ime.getBottom(this).toDp() }
    // A small phone gives the request most of the screen; a large one keeps
    // the conversation in view above it. While typing an answer or a note,
    // the request scrolls in what the keyboard leaves, so the field, the
    // button that sends it and the conversation's title all stay in view.
    val bodyLimit = when {
        keyboard > 0.dp -> ((screen - keyboard) * 0.3f).coerceAtLeast(96.dp)
        screen < 700.dp -> screen * 0.5f
        else -> screen * 0.42f
    }

    if (state.expanded) {
        Dialog(
            onDismissRequest = { state.expanded = false },
            properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
        ) {
            Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.surfaceContainerLow) {
                Column(Modifier.statusBarsPadding().navigationBarsPadding().imePadding()) {
                    DecisionPanel(
                        requests, request, decision, state, features, enabled, onAnswer,
                        onReply = onReply?.let { reply -> { state.expanded = false; reply() } },
                        onStop = onStop,
                        bodyLimit = null,
                        onClose = { state.expanded = false },
                    )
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
        Box(Modifier.fillMaxWidth(), Alignment.TopCenter) {
            Column(Modifier.widthIn(max = SHEET_MEASURE)) {
                DecisionPanel(
                    requests, request, decision, state, features, enabled, onAnswer,
                    onReply = onReply,
                    onStop = onStop,
                    bodyLimit = bodyLimit,
                    onClose = null,
                )
                trailing()
            }
        }
    }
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
            .semantics { contentDescription = "$waiting: ${decision.headline} Open to decide." },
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

/** What the sheet is headed with: a small line above, if any, and the question. */
private fun headingOf(decision: Decision): Pair<String?, String> {
    val child = if (decision.fromChildAgent) "From a child agent" else null
    return when {
        decision.kind == DecisionKind.Question && decision.fields.size == 1 -> questionOf(decision.fields[0])
        decision.kind == DecisionKind.Question && decision.fields.size > 1 -> child to "${decision.fields.size} questions"
        else -> child to decision.headline
    }
}

private fun questionLine(decision: Decision): String = when (decision.kind) {
    DecisionKind.Question -> decision.fields.firstOrNull()?.let { questionOf(it).second } ?: decision.headline
    else -> decision.material?.text?.lineSequence()?.firstOrNull()?.takeIf { decision.material?.isCommand == true }
        ?: decision.headline
}

private fun kindIcon(kind: DecisionKind) = when (kind) {
    DecisionKind.Question -> Icons.AutoMirrored.Outlined.HelpOutline
    DecisionKind.Consent -> Icons.Outlined.VerifiedUser
    else -> Icons.Outlined.PanTool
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
    bodyLimit: Dp?,
    onClose: (() -> Unit)?,
) {
    val position = requests.indexOf(request)
    val sending = state.sendingFor(request.id)
    // A sheet that appears, or turns to another request, under a finger
    // already on its way down mustn't take that tap as an answer.
    var armed by remember(request.id, enabled) { mutableStateOf(false) }
    LaunchedEffect(request.id, enabled) {
        if (!enabled) return@LaunchedEffect
        delay(ARM_DELAY)
        armed = true
    }
    val live = enabled && armed && sending == null
    val answers = state.answersFor(request)
    val send: (Choice, List<FieldAnswer>, String) -> Unit = { action, sent, note ->
        state.setSending(request.id, action.id)
        onAnswer(request.id, action.id, sent, note) { taken ->
            state.setSending(request.id, null)
            if (taken) {
                // The next waiting request, in the order they came.
                state.selected = requests.getOrNull(position + 1)?.id ?: requests.getOrNull(position - 1)?.id
                state.expanded = false
            }
        }
    }

    Column(Modifier.padding(top = 12.dp).animateContentSize()) {
        Header(decision, position, requests.size, enabled, onClose, onExpand = { state.expanded = true }.takeIf { onClose == null }) { step ->
            requests.getOrNull(position + step)?.let { state.selected = it.id }
        }
        val scroll = rememberScrollState()
        Column(
            Modifier
                .then(if (bodyLimit != null) Modifier.heightIn(max = bodyLimit) else Modifier.weight(1f, fill = false))
                .verticalScroll(scroll)
                .padding(horizontal = 20.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Body(decision, answers, features, live, state, request, send)
        }
        HorizontalDivider(Modifier.padding(top = 8.dp), color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
        Actions(decision, answers, features, live, sending, state, request, send, onReply, onStop)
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
    Row(Modifier.fillMaxWidth().padding(start = 20.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(kindIcon(decision.kind), null, tint = status.attention, modifier = Modifier.size(22.dp))
        Spacer(Modifier.width(10.dp))
        Column(Modifier.weight(1f)) {
            val (eyebrow, headline) = headingOf(decision)
            eyebrow?.let { Text(it, style = MaterialTheme.typography.labelLarge, color = status.attention) }
            Text(headline, style = MaterialTheme.typography.titleLarge, modifier = Modifier.semantics { heading() })
        }
        if (count > 1) {
            // Each waiting request in turn, so several can be handled in a row.
            IconButton(onClick = { onStep(-1) }, enabled = position > 0) {
                Icon(Icons.AutoMirrored.Outlined.KeyboardArrowLeft, "Previous decision")
            }
            Text(
                "${position + 1} of $count",
                style = MaterialTheme.typography.labelLarge,
                modifier = Modifier.semantics {
                    liveRegion = LiveRegionMode.Polite
                    contentDescription = "Decision ${position + 1} of $count"
                },
            )
            IconButton(onClick = { onStep(1) }, enabled = position < count - 1) {
                Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, "Next decision")
            }
        }
        onExpand?.let {
            IconButton(onClick = it) { Icon(Icons.Outlined.OpenInFull, "Show the whole request") }
        }
        onClose?.let {
            IconButton(onClick = it) { Icon(Icons.Outlined.Close, "Back to the conversation") }
        }
    }
    if (!enabled) {
        Text(
            "Answers wait for the connection.",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(horizontal = 20.dp, vertical = 2.dp),
        )
    }
}

@Composable
private fun Body(
    decision: Decision,
    answers: Answers,
    features: DecisionFeatures,
    live: Boolean,
    state: DecisionSheetState,
    request: PendingRequest,
    send: (Choice, List<FieldAnswer>, String) -> Unit,
) {
    Spacer(Modifier.size(0.dp))
    when (decision.kind) {
        DecisionKind.Question -> {
            if (decision.fields.isEmpty() && decision.prose.isNotBlank()) Prose(decision.prose)
        }
        DecisionKind.Plan -> Surface(
            color = MaterialTheme.colorScheme.surfaceContainerHighest,
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Box(Modifier.padding(horizontal = 4.dp, vertical = 8.dp)) { Prose(decision.prose) }
        }
        else -> {
            if (decision.prose.isNotBlank()) Prose(decision.prose)
            decision.material?.let { MaterialBlock(it) }
            decision.workingDirectory?.let { WorkingDirectory(it) }
        }
    }
    if (!decision.answerable) {
        Text(
            "This can't be answered from the phone. Answer it on the computer, or stop the turn.",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    decision.fields.forEachIndexed { index, field ->
        FieldView(
            field = field,
            answers = answers,
            typed = decision.takesTyped(field, features.typedAnswers),
            enabled = live,
            // One question is the sheet's own heading.
            showQuestion = decision.kind != DecisionKind.Plan && !(decision.kind == DecisionKind.Question && decision.fields.size == 1),
            plan = decision.kind == DecisionKind.Plan,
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
    Spacer(Modifier.size(0.dp))
}

@Composable
private fun Prose(text: String) {
    MarkdownText(text, style = MaterialTheme.typography.bodyLarge, modifier = Modifier.fillMaxWidth())
}

/**
 * A command or patch in full, monospaced and wrapped so none of it is out
 * of sight. A patch marks each line it adds or removes with its sign as well
 * as its colour.
 */
@Composable
private fun MaterialBlock(material: Material) {
    val colors = MaterialTheme.colorScheme
    Surface(color = colors.surfaceContainerHighest, shape = RoundedCornerShape(12.dp), modifier = Modifier.fillMaxWidth()) {
        SelectionContainer {
            if (material.isDiff) {
                Column(Modifier.padding(vertical = 8.dp)) {
                    material.text.lines().forEach { line -> DiffLine(line) }
                }
            } else {
                Text(
                    material.text,
                    style = MaterialTheme.typography.bodyMedium,
                    fontFamily = FontFamily.Monospace,
                    modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
                )
            }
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
private fun WorkingDirectory(directory: String) {
    Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.semantics(mergeDescendants = true) {}) {
        Icon(Icons.Outlined.Folder, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(6.dp))
        Text(
            "In $directory",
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
        if (field.multiple && field.choices.isNotEmpty()) {
            Text("Choose any that apply.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        if (field.choices.isNotEmpty()) {
            Column(Modifier.selectableGroup(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                field.choices.forEach { choice ->
                    ChoiceRow(
                        choice = choice,
                        selected = value?.chosen?.contains(choice.id) == true,
                        multiple = field.multiple,
                        enabled = enabled,
                    ) {
                        val next = choose(answers, field, choice.id)
                        onChange(next)
                        if (next[field.id]?.chosen?.contains(choice.id) == true) onChose(next)
                    }
                }
            }
        }
        if (typed) {
            val text = value?.typed.orEmpty()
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
                keyboardOptions = KeyboardOptions(imeAction = if (plan) ImeAction.Default else ImeAction.Send),
                keyboardActions = KeyboardActions(onSend = { onDone() }),
                singleLine = !plan,
                minLines = if (plan) 2 else 1,
                maxLines = if (plan) 6 else 1,
                enabled = enabled,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth().semantics { contentDescription = "Your own answer to: $question" },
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
private fun ChoiceRow(choice: Choice, selected: Boolean, multiple: Boolean, enabled: Boolean, onClick: () -> Unit) {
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
                .selectable(
                    selected = selected,
                    enabled = enabled,
                    role = if (multiple) Role.Checkbox else Role.RadioButton,
                    onClick = onClick,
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
) {
    val noting = state.notingFor(request.id)?.let { id -> decision.refusals.firstOrNull { it.id == id } }
    Column(Modifier.fillMaxWidth().padding(horizontal = 20.dp, vertical = 12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        if (noting != null) {
            NoteComposer(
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
                Row(verticalAlignment = Alignment.CenterVertically) {
                    decision.refusals.forEach { refusal ->
                        TextButton(onClick = { send(refusal, emptyList(), "") }, enabled = live, modifier = Modifier.heightIn(min = 48.dp)) {
                            Progress(sending == refusal.id)
                            Text(refusal.label.ifBlank { refusal.id })
                        }
                    }
                    Spacer(Modifier.weight(1f))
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
                primary?.let { action ->
                    PrimaryButton(action.label.ifBlank { action.id }, enabled = live && !revised, sending = sending == action.id) {
                        send(action, answered, "")
                    }
                }
                val secondary = decision.alternatives + decision.refusals
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                    maxItemsInEachRow = 2,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    secondary.forEach { action ->
                        val takesNote = features.notes && action.note
                        SecondaryButton(
                            label = action.label.ifBlank { action.id } + if (takesNote) "…" else "",
                            describe = action.description,
                            enabled = live && !(revised && action in decision.alternatives),
                            sending = sending == action.id,
                            modifier = Modifier.weight(1f),
                        ) {
                            if (takesNote) state.setNoting(request.id, action.id) else send(action, answered, "")
                        }
                    }
                }
                // What a scoped grant would allow, so "Always allow" is never a blind choice.
                decision.alternatives.filter { it.description.isNotBlank() }.forEach { action ->
                    Text(
                        "${action.label.ifBlank { action.id }}: ${action.description}",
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
    TextButton(onClick = onReply, modifier = Modifier.heightIn(min = 48.dp)) { Text("Reply without deciding") }
}

@Composable
private fun Progress(visible: Boolean) {
    if (visible) {
        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = LocalContentColor.current)
        Spacer(Modifier.width(8.dp))
    }
}

@Composable
private fun PrimaryButton(label: String, enabled: Boolean, sending: Boolean, onClick: () -> Unit) {
    Button(onClick = onClick, enabled = enabled, modifier = Modifier.fillMaxWidth().heightIn(min = 52.dp)) {
        Progress(sending)
        Text(label, maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

@Composable
private fun SecondaryButton(label: String, describe: String, enabled: Boolean, sending: Boolean, modifier: Modifier, onClick: () -> Unit) {
    OutlinedButton(
        onClick = onClick,
        enabled = enabled,
        modifier = modifier.heightIn(min = 48.dp).semantics {
            if (describe.isNotBlank()) stateDescription = describe
        },
    ) {
        Progress(sending)
        Text(label, maxLines = 2, overflow = TextOverflow.Ellipsis)
    }
}

/** Refusing with a note to the agent: what to do instead, sent with the refusal. */
@Composable
private fun NoteComposer(
    refusal: Choice,
    note: String,
    live: Boolean,
    sending: Boolean,
    onNote: (String) -> Unit,
    onCancel: () -> Unit,
    onSend: () -> Unit,
) {
    OutlinedTextField(
        value = note,
        onValueChange = onNote,
        label = { Text("Note to the agent (optional)") },
        placeholder = { Text("What to do instead") },
        minLines = 2,
        maxLines = 5,
        enabled = live,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth(),
    )
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
        TextButton(onClick = onCancel, enabled = !sending, modifier = Modifier.heightIn(min = 48.dp)) { Text("Back") }
        Spacer(Modifier.weight(1f))
        Button(onClick = onSend, enabled = live, modifier = Modifier.heightIn(min = 48.dp)) {
            Progress(sending)
            Text(if (note.isBlank()) refusal.label.ifBlank { refusal.id } else "${refusal.label.ifBlank { refusal.id }} with note")
        }
    }
}
