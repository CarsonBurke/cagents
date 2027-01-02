package dev.cagents.mobile.android.ui

import androidx.compose.animation.animateContentSize
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Block
import androidx.compose.material.icons.outlined.Build
import androidx.compose.material.icons.automirrored.outlined.Chat
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.ChevronRight
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.EditNote
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material.icons.automirrored.outlined.HelpOutline
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material.icons.outlined.Language
import androidx.compose.material.icons.outlined.NotificationsNone
import androidx.compose.material.icons.outlined.Psychology
import androidx.compose.material.icons.outlined.Schedule
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.StopCircle
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material.icons.outlined.WarningAmber
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.Role as SemanticsRole
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.platform.LocalLayoutDirection
import dev.cagents.mobile.client.EditedFile
import dev.cagents.mobile.client.StepGlyph
import dev.cagents.mobile.client.TimelineRow
import dev.cagents.mobile.client.ago
import dev.cagents.mobile.client.elapsed
import dev.cagents.mobile.client.failure
import dev.cagents.mobile.client.stepLine
import dev.cagents.mobile.client.stepStatus
import dev.cagents.mobile.client.tallyOf
import dev.cagents.mobile.protocol.ChangeKind
import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.StepTally
import dev.cagents.mobile.protocol.ToolStatus
import dev.cagents.mobile.protocol.TurnOutcome
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.time.temporal.ChronoUnit
import kotlinx.coroutines.delay

/**
 * What a timeline row can open and how it reads: [onDetail] opens saved
 * output, a patch or an image, where the computer serves them; [updateOn]
 * names a computer too old to; [streaming] is the item still arriving;
 * [onNewest] goes to the newest messages where they are left out;
 * [onWorked] shows or hides the work behind an earlier answer.
 */
internal class TimelineContext(
    val onDetail: ((TranscriptDetail) -> Unit)?,
    val updateOn: String?,
    val streaming: String?,
    val onNewest: () -> Unit,
    val onWorked: (TimelineRow.Worked) -> Unit = {},
    /** Shows pictures where they are; null where the computer doesn't tell this phone of them. */
    val pictures: ChatPictures? = null,
    /** What the person can do about that, said beneath an answer that names some. */
    val noPictures: String? = null,
    /** The names of the agents this conversation lists, by their IDs. */
    val agents: Map<String, String> = emptyMap(),
)

/** One row of the timeline: prose in full, work as lines that open on a tap. */
@Composable
internal fun TimelineRowView(row: TimelineRow, context: TimelineContext) {
    when (row) {
        is TimelineRow.Prompt, is TimelineRow.Prose -> {
            val item = if (row is TimelineRow.Prompt) row.item else (row as TimelineRow.Prose).item
            TranscriptItem(item, context)
        }
        is TimelineRow.Step -> StepRow(row.item, context)
        is TimelineRow.Steps -> StepsStrip(row, context)
        is TimelineRow.Edits -> EditCards(row, context)
        is TimelineRow.Worked -> WorkedRow(row) { context.onWorked(row) }
        is TimelineRow.Settled -> SettledRequestRow(row.request)
        is TimelineRow.Newer -> NewerRow(context.onNewest)
        is TimelineRow.Working -> WorkingRow(row.label)
        is TimelineRow.Failure -> FailureRow(row.message)
        is TimelineRow.Ended -> EndedRow(row)
        is TimelineRow.LastActive -> LastActiveRow(row)
    }
}

/** Where a row's leading icon starts, the same edge prose starts at. */
private val TIMELINE_EDGE = 16.dp
private val ICON = 16.dp
private val ICON_GAP = 10.dp

/** The ink rows, their times and counts use: quieter than prose, as the desktop's timeline colour is. */
@Composable
private fun timelineInk() = MaterialTheme.colorScheme.onSurfaceVariant

/**
 * One line of work: what it is, what it did, how long it took and how it
 * stands, opening beneath it on a tap. [leading] replaces its icon; a
 * failure's replaces it with the error mark, as the desktop's does.
 */
@Composable
private fun WorkLine(
    icon: ImageVector,
    text: AnnotatedString,
    glyph: StepGlyph,
    time: String?,
    open: Boolean,
    expandable: Boolean,
    onToggle: () -> Unit,
    startEllipsis: Boolean = false,
    modifier: Modifier = Modifier,
    /** Shows all of [text], over as many lines as it takes. */
    whole: Boolean = false,
    /** Told whether the line cuts [text] short, while it isn't [whole]. */
    onCut: ((Boolean) -> Unit)? = null,
) {
    val colors = MaterialTheme.colorScheme
    val failed = glyph == StepGlyph.Failed || glyph == StepGlyph.PartlyFailed
    Row(
        modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .then(
                if (expandable) {
                    Modifier
                        .clickable(role = SemanticsRole.Button, onClick = onToggle)
                        .semantics { stateDescription = if (open) "Expanded" else "Collapsed" }
                } else Modifier,
            )
            .padding(start = TIMELINE_EDGE, end = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            if (failed) Icons.Outlined.ErrorOutline else icon,
            if (failed) "Failed" else null,
            Modifier.size(ICON),
            tint = if (failed) colors.error else timelineInk(),
        )
        Spacer(Modifier.width(ICON_GAP))
        Text(
            text,
            style = MaterialTheme.typography.bodyMedium,
            color = timelineInk(),
            maxLines = if (whole) Int.MAX_VALUE else 1,
            overflow = if (startEllipsis) TextOverflow.StartEllipsis else TextOverflow.Ellipsis,
            onTextLayout = { if (!whole) onCut?.invoke(it.hasVisualOverflow) },
            modifier = Modifier.weight(1f).then(if (whole) Modifier.padding(vertical = 8.dp) else Modifier),
        )
        if (time != null) {
            Spacer(Modifier.width(8.dp))
            Text(time, style = MaterialTheme.typography.labelSmall, color = timelineInk())
        }
        GlyphMark(glyph)
        if (expandable) {
            val turn by animateFloatAsState(if (open) 90f else 0f, label = "chevron")
            Spacer(Modifier.width(4.dp))
            Icon(
                Icons.Outlined.ChevronRight,
                null,
                Modifier.size(18.dp).rotate(if (LocalLayoutDirection.current == LayoutDirection.Rtl) -turn else turn),
                tint = timelineInk(),
            )
        }
    }
}

/** How a step or group stands, at the end of its line; a failure says it with its leading mark instead. */
@Composable
private fun GlyphMark(glyph: StepGlyph) {
    val status = LocalStatusColors.current
    val ink = timelineInk()
    val mark: @Composable () -> Unit = when (glyph) {
        StepGlyph.Running -> { { CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 1.5.dp) } }
        StepGlyph.Succeeded -> { { Icon(Icons.Outlined.Check, "Finished", Modifier.size(16.dp), tint = status.success) } }
        StepGlyph.Denied -> { { Icon(Icons.Outlined.Block, "Denied", Modifier.size(16.dp), tint = ink) } }
        StepGlyph.Stopped, StepGlyph.Ended -> { { Icon(Icons.Outlined.StopCircle, "Stopped", Modifier.size(16.dp), tint = ink) } }
        StepGlyph.Waiting -> { { Icon(DesktopMark.Background, "Waiting on background work", Modifier.size(16.dp), tint = status.working) } }
        StepGlyph.Failed, StepGlyph.PartlyFailed, StepGlyph.None -> return
    }
    Spacer(Modifier.width(8.dp))
    mark()
}

private fun ToolStatus?.glyph(): StepGlyph = when (this) {
    ToolStatus.Running -> StepGlyph.Running
    ToolStatus.Succeeded -> StepGlyph.Succeeded
    ToolStatus.Failed -> StepGlyph.Failed
    ToolStatus.Denied -> StepGlyph.Denied
    ToolStatus.Stopped -> StepGlyph.Stopped
    ToolStatus.Ended -> StepGlyph.Ended
    ToolStatus.Waiting -> StepGlyph.Waiting
    ToolStatus.Unknown, null -> StepGlyph.None
}

/** The icon of what [item] is, as the desktop's rows have it. */
private fun iconOf(item: Item): ImageVector = when (val body = item.body) {
    is ItemBody.Text -> Icons.Outlined.Psychology
    is ItemBody.WebSearch -> Icons.Outlined.Language
    is ItemBody.Image -> Icons.Outlined.Image
    else -> when (tallyOf(item)) {
        StepTally.Read, StepTally.Skill -> Icons.Outlined.Description
        StepTally.Search -> Icons.Outlined.Search
        StepTally.List -> Icons.Outlined.FolderOpen
        StepTally.Run -> Icons.Outlined.Terminal
        StepTally.Edit, StepTally.Preparing -> Icons.Outlined.EditNote
        StepTally.Web -> Icons.Outlined.Language
        else -> if (body is ItemBody.Command) Icons.Outlined.Terminal else Icons.Outlined.Build
    }
}

/**
 * A step's verb in the timeline's ink and what it acted on after it, or a
 * thought's first line, which an [open] one says beneath.
 */
@Composable
private fun stepText(item: Item, open: Boolean): Pair<AnnotatedString, Boolean> {
    (item.body as? ItemBody.Text)?.let { body ->
        return remember(body.text, open) { AnnotatedString(if (open) "Thought process" else thoughtLine(body.text)) } to false
    }
    val line = stepLine(item)
    val code = MaterialTheme.colorScheme.onSurface
    return remember(line, code) {
        buildAnnotatedString {
            if (line.verb.isNotEmpty()) {
                append(line.verb)
                if (line.label.isNotEmpty()) append(' ')
            }
            if (line.path) withStyle(SpanStyle(color = code)) { append(line.label) } else append(line.label)
        }
    } to line.path
}

/**
 * The time a step took: a command's own, else from when it started to when
 * it was last heard of; while it runs, to [now].
 */
private fun stepTime(item: Item, running: Boolean, now: Long): String? {
    (item.body as? ItemBody.Command)?.durationMs?.let { return elapsed(it) }
    val start = item.startedAt ?: return null
    val end = if (running) maxOf(now, item.at ?: start) else item.at ?: return null
    return elapsed(end - start)
}

/** One step, its detail opening beneath it. */
@Composable
internal fun StepRow(item: Item, context: TimelineContext) {
    var open by rememberSaveable(item.id) { mutableStateOf(false) }
    val body = item.body
    val glyph = if (body is ItemBody.Text) StepGlyph.None else stepStatus(body).glyph()
    val now = rememberTicking(glyph == StepGlyph.Running)
    val (text, path) = stepText(item, open)
    val hint = context.updateOn?.takeIf { context.onDetail == null }?.let { updateHint(body, it) }
    Column(Modifier.fillMaxWidth().animateContentSize()) {
        WorkLine(
            icon = iconOf(item),
            text = text,
            glyph = glyph,
            time = stepTime(item, glyph == StepGlyph.Running, now),
            open = open,
            expandable = true,
            onToggle = { open = !open },
            startEllipsis = path,
        )
        if (open) {
            Column(
                Modifier.padding(start = TIMELINE_EDGE + ICON + ICON_GAP, end = 12.dp, bottom = 8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                StepDetail(item, context, hint)
            }
        }
    }
}

/**
 * A group's steps under the one line that tells them: what they did, how
 * many failed, how long they took. Open, its steps follow along a rail.
 */
@Composable
private fun StepsStrip(row: TimelineRow.Steps, context: TimelineContext) {
    var open by rememberSaveable(row.key) { mutableStateOf(false) }
    val now = rememberTicking(row.running)
    val time = row.startedAt?.let { start ->
        val end = if (row.running) maxOf(now, row.endedAt ?: start) else row.endedAt ?: return@let null
        elapsed(end - start)
    }
    val kinds = remember(row.steps) { row.steps.filter { it.body !is ItemBody.Text }.map(::iconOf).distinct() }
    val rail = MaterialTheme.colorScheme.outlineVariant
    Column(Modifier.fillMaxWidth().animateContentSize()) {
        WorkLine(
            icon = kinds.singleOrNull() ?: Icons.Outlined.Build,
            text = AnnotatedString(row.summary),
            glyph = row.glyph,
            time = time,
            open = open,
            expandable = true,
            onToggle = { open = !open },
        )
        if (open) {
            Column(
                Modifier
                    .fillMaxWidth()
                    .padding(start = 8.dp)
                    .drawBehind {
                        // A hairline down the middle of the group's icon column.
                        val x = (TIMELINE_EDGE - 8.dp + ICON / 2).toPx()
                        val rtlX = if (layoutDirection == LayoutDirection.Rtl) size.width - x else x
                        drawLine(rail, Offset(rtlX, 0f), Offset(rtlX, size.height), 1.dp.toPx())
                    }
                    .padding(start = 12.dp),
            ) {
                row.steps.forEach { step -> StepRow(step, context) }
            }
        }
    }
}

/** The work behind an earlier answer, in the desktop's words: "Worked for 14m 2s · Edited 2 files, ran 9 commands". */
@Composable
private fun WorkedRow(row: TimelineRow.Worked, onToggle: () -> Unit) {
    WorkLine(
        icon = Icons.Outlined.Build,
        text = AnnotatedString(workedLine(row)),
        // That it finished goes without saying: its answer is beneath it.
        glyph = row.glyph.takeUnless { it == StepGlyph.Succeeded } ?: StepGlyph.None,
        time = null,
        open = row.open,
        expandable = true,
        onToggle = onToggle,
    )
}

internal fun workedLine(row: TimelineRow.Worked): String =
    listOfNotNull(row.tookMs?.let(::elapsed)?.let { "Worked for $it" } ?: "Worked", row.summary.ifEmpty { null }).joinToString(" · ")

/**
 * What another agent or a background task sent: one line that says who sent
 * it and how it starts, as the desktop's does. A tap opens the whole of it.
 */
@Composable
internal fun DeliveryRow(item: Item, body: ItemBody.Delivery, agents: Map<String, String>) {
    var open by rememberSaveable(item.id) { mutableStateOf(false) }
    // A heading alone opens too, but only where the line cuts it.
    var cut by remember(item.id) { mutableStateOf(false) }
    val hasBody = body.body.isNotBlank()
    val heading = remember(body, agents) { body.heading(agents) }
    val start = remember(body, heading) {
        if (hasBody) openingWords(body.body, after = body.summary.takeIf(heading::endsWith).orEmpty()) else ""
    }
    Column(Modifier.fillMaxWidth().animateContentSize()) {
        WorkLine(
            icon = when (body.delivery) {
                DeliveryKind.Message, DeliveryKind.Report -> Icons.AutoMirrored.Outlined.Chat
                DeliveryKind.Notice, DeliveryKind.Unknown -> Icons.Outlined.NotificationsNone
            },
            text = AnnotatedString(if (open || start.isEmpty()) heading else "$heading: $start"),
            glyph = if (item.failure != null || body.reportsFailure) StepGlyph.Failed else StepGlyph.None,
            time = null,
            open = open,
            expandable = hasBody || cut || open,
            onToggle = { open = !open },
            whole = open,
            onCut = { cut = it },
        )
        if (open && hasBody) {
            MarkdownText(
                if (body.clipped) "${body.body}\n\n…" else body.body,
                Modifier.padding(start = TIMELINE_EDGE + ICON + ICON_GAP, end = 16.dp, bottom = 12.dp),
                style = MaterialTheme.typography.bodyMedium,
            )
        }
    }
}

/** The current time, every second while [running]; otherwise read once. */
@Composable
private fun rememberTicking(running: Boolean): Long {
    var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(running) {
        now = System.currentTimeMillis()
        while (running) {
            delay(1000)
            now = System.currentTimeMillis()
        }
    }
    return now
}

/**
 * The files a group's edits changed, a card each: what changed, by how many
 * lines, and its first changed lines. A tap opens the whole patch. Past
 * four, three show; more come [EDIT_CARDS_PAGE] at a time, as the desktop's
 * do, and fold back to three.
 */
@Composable
private fun EditCards(row: TimelineRow.Edits, context: TimelineContext) {
    val files = row.files
    var limit by rememberSaveable(row.key) { mutableIntStateOf(EDIT_CARDS_FOLDED) }
    val shown = if (files.size <= EDIT_CARDS_FOLDED + 1) files else files.take(limit)
    Column(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp).animateContentSize(),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        shown.forEach { EditCard(it, context) }
        val rest = files.size - shown.size
        when {
            // A page that would leave a file or two behind takes them too.
            rest > 0 -> TextButton(onClick = { limit += if (rest <= EDIT_CARDS_PAGE + 2) rest else EDIT_CARDS_PAGE }) {
                Text(
                    when {
                        rest == 1 -> "1 more file"
                        rest <= EDIT_CARDS_PAGE + 2 -> "$rest more files"
                        else -> "Show $EDIT_CARDS_PAGE more files ($rest remaining)"
                    },
                )
            }
            shown.size > EDIT_CARDS_FOLDED + 1 -> TextButton(onClick = { limit = EDIT_CARDS_FOLDED }) { Text("Show fewer files") }
        }
    }
}

private const val EDIT_CARDS_FOLDED = 3
private const val EDIT_CARDS_PAGE = 24

@Composable
private fun EditCard(file: EditedFile, context: TimelineContext) {
    val change = file.change
    val colors = MaterialTheme.colorScheme
    val onDetail = context.onDetail
    val hint = context.updateOn?.takeIf { onDetail == null }
    Surface(
        color = colors.surfaceContainerLow,
        shape = RoundedCornerShape(8.dp),
        border = BorderStroke(1.dp, colors.outlineVariant),
        modifier = Modifier.fillMaxWidth(),
        onClick = { onDetail?.invoke(TranscriptDetail(file.item, DetailKind.Diff, change.path, change.path)) },
        enabled = onDetail != null,
    ) {
        Column {
            Row(
                Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(horizontal = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(
                    changeIcon(change.change),
                    null,
                    Modifier.size(ICON),
                    tint = timelineInk(),
                )
                Spacer(Modifier.width(8.dp))
                Row(Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        change.path,
                        style = MaterialTheme.typography.bodyMedium,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 13.sp,
                        maxLines = 1,
                        overflow = TextOverflow.StartEllipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    (if (file.discarded) "Added and deleted" else editNote(change.change, change.from))?.let { note ->
                        Spacer(Modifier.width(8.dp))
                        Text(note, style = MaterialTheme.typography.labelSmall, color = timelineInk(), maxLines = 1)
                    }
                }
                Spacer(Modifier.width(8.dp))
                LineCounts(change)
            }
            if (change.preview.isNotEmpty()) PatchPreview(change.preview)
            val more = change.addedLines + change.removedLines - change.preview.count { it.isNotEmpty() }
            val footer = when {
                hint != null -> diffHintText(hint)
                // Beneath a preview, what it leaves out; with none, the counts say it.
                change.preview.isNotEmpty() && more > 0 -> if (more == 1L) "1 more line" else "$more more lines"
                else -> null
            }
            footer?.let {
                Text(
                    it,
                    style = MaterialTheme.typography.labelSmall,
                    color = timelineInk(),
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                )
            }
        }
    }
}

private fun diffHintText(computer: String) = dev.cagents.mobile.client.diffHint(computer)

/** What a card says of how its file changed beside its path: new, deleted, or where it came from. */
internal fun editNote(kind: ChangeKind, from: String?): String? = when (kind) {
    ChangeKind.Added -> "New file"
    ChangeKind.Deleted -> "Deleted"
    ChangeKind.Renamed -> from?.let { "Renamed from ${it.substringAfterLast('/')}" }
    else -> null
}

/**
 * A file's first changed lines, each on its own washed line with its marker
 * in a column of its own, kept as written and scrolling sideways together;
 * a hairline between hunks.
 */
@Composable
internal fun PatchPreview(lines: List<String>) {
    val colors = MaterialTheme.colorScheme
    val status = LocalStatusColors.current
    val added = status.success
    val removed = colors.error
    val scroll = rememberScrollState()
    Column(
        Modifier
            .fillMaxWidth()
            .background(colors.surfaceContainerHigh)
            .horizontalScroll(scroll)
            .width(IntrinsicSize.Max),
    ) {
        lines.forEach { line ->
            if (line.isEmpty()) {
                Box(Modifier.fillMaxWidth().height(1.dp).background(colors.outlineVariant))
                return@forEach
            }
            PatchLine(line, added, removed)
        }
    }
}

/** One patch line: its `+` or `−` in the added or removed colour, on that colour's wash. */
@Composable
internal fun PatchLine(line: String, added: Color, removed: Color) {
    val marker = line.firstOrNull()
    val tone = when (marker) {
        '+' -> added
        '-' -> removed
        else -> null
    }
    Row(
        Modifier
            .fillMaxWidth()
            .then(if (tone != null) Modifier.background(tone.copy(alpha = 0.12f)) else Modifier)
            .padding(end = 10.dp),
    ) {
        Text(
            when (marker) {
                '+' -> "+"
                '-' -> "−"
                else -> " "
            },
            fontFamily = FontFamily.Monospace,
            fontSize = 12.sp,
            color = tone ?: timelineInk(),
            modifier = Modifier.widthIn(min = 22.dp).padding(start = 8.dp),
        )
        Text(
            if (marker == '+' || marker == '-' || marker == ' ') line.drop(1) else line,
            fontFamily = FontFamily.Monospace,
            fontSize = 12.sp,
            lineHeight = 18.sp,
            softWrap = false,
            maxLines = 1,
        )
    }
}

/** Where newer messages are left out: the way to them. */
@Composable
private fun NewerRow(onNewest: () -> Unit) {
    Box(Modifier.fillMaxWidth().padding(12.dp), Alignment.Center) {
        TextButton(onClick = onNewest) { Text("Go to the newest messages") }
    }
}

/** The running turn's closing row: one indicator and what it is doing. */
@Composable
private fun WorkingRow(label: String) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = 36.dp).padding(horizontal = TIMELINE_EDGE),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 1.5.dp)
        Spacer(Modifier.width(ICON_GAP + 2.dp))
        Text(label, style = MaterialTheme.typography.bodyMedium, color = timelineInk(), maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

/** A failure in the timeline, where the turn met it: its warning and what went wrong, whole on a tap. */
@Composable
private fun FailureRow(message: String) {
    var open by rememberSaveable(message) { mutableStateOf(false) }
    val colors = MaterialTheme.colorScheme
    Row(
        Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .clickable(role = SemanticsRole.Button) { open = !open }
            .padding(horizontal = TIMELINE_EDGE, vertical = 12.dp)
            .animateContentSize(),
    ) {
        Icon(Icons.Outlined.WarningAmber, null, Modifier.padding(top = 2.dp).size(ICON), tint = colors.error)
        Spacer(Modifier.width(ICON_GAP))
        Text(
            message,
            style = MaterialTheme.typography.bodyMedium,
            color = colors.error,
            maxLines = if (open) Int.MAX_VALUE else 4,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

/**
 * A moment past twelve hours, as the desktop's closing row says it inside a
 * sentence: "today at 09:41", "yesterday at 23:42", "on Monday at 14:05",
 * "on Dec 7 at 23:42", and "on Dec 7, 2025" from another year.
 */
private fun dayAndClock(at: Long, now: Long): String {
    val zone = ZoneId.systemDefault()
    val then = Instant.ofEpochMilli(at).atZone(zone)
    val today = Instant.ofEpochMilli(now).atZone(zone).toLocalDate()
    val clock = then.format(DateTimeFormatter.ofLocalizedTime(FormatStyle.SHORT))
    val days = ChronoUnit.DAYS.between(then.toLocalDate(), today)
    return when {
        days <= 0L -> "today at $clock"
        days == 1L -> "yesterday at $clock"
        days < 7L -> "on ${then.format(DateTimeFormatter.ofPattern("EEEE"))} at $clock"
        then.year == today.year -> "on ${then.format(DateTimeFormatter.ofPattern("MMM d"))} at $clock"
        else -> "on ${then.format(DateTimeFormatter.ofPattern("MMM d, yyyy"))}"
    }
}

/** How the last turn ended and when: "Finished 5 min ago". */
@Composable
private fun EndedRow(row: TimelineRow.Ended) {
    val colors = MaterialTheme.colorScheme
    val now = rememberMinute()
    val `when` = ago(row.at, now) { at -> dayAndClock(at, now) }
    val (icon, tint, label) = when (row.outcome) {
        TurnOutcome.Finished -> Triple(Icons.Outlined.Check, LocalStatusColors.current.success, "Finished $`when`")
        TurnOutcome.FinishedWithError -> Triple(Icons.Outlined.ErrorOutline, colors.error, "Finished with error $`when`")
        TurnOutcome.Stopped -> Triple(Icons.Outlined.StopCircle, timelineInk(), row.stop?.let { "$it · $`when`" } ?: "Stopped $`when`")
        TurnOutcome.Failed -> Triple(Icons.Outlined.ErrorOutline, colors.error, "Failed $`when`")
        TurnOutcome.Unknown -> Triple(Icons.AutoMirrored.Outlined.HelpOutline, timelineInk(), "Ended $`when` · outcome unknown")
    }
    EndLine(icon, tint, label)
}

/** When a reopened chat at rest was last active: "Last active 2 days ago". */
@Composable
private fun LastActiveRow(row: TimelineRow.LastActive) {
    val now = rememberMinute()
    val `when` = ago(row.at, now) { at -> dayAndClock(at, now) }
    EndLine(Icons.Outlined.Schedule, timelineInk(), "Last active $`when`")
}

/** Where a turn before the last one was stopped. */
@Composable
internal fun StopRow(words: String) = EndLine(Icons.Outlined.StopCircle, timelineInk(), words)

/** One quiet line about how a turn ended. */
@Composable
private fun EndLine(icon: ImageVector, tint: Color, label: String) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = TIMELINE_EDGE, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(icon, null, Modifier.size(ICON), tint = tint)
        Spacer(Modifier.width(ICON_GAP))
        Text(label, style = MaterialTheme.typography.labelMedium, color = timelineInk())
    }
}

/** The current time, every minute: enough for "5 min ago". */
@Composable
private fun rememberMinute(): Long {
    var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(60_000)
            now = System.currentTimeMillis()
        }
    }
    return now
}
