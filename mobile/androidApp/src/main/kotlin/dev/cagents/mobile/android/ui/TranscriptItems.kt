package dev.cagents.mobile.android.ui

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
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
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Block
import androidx.compose.material.icons.outlined.Build
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.EditNote
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material.icons.outlined.HourglassEmpty
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material.icons.outlined.Inbox
import androidx.compose.material.icons.outlined.Language
import androidx.compose.material.icons.outlined.Psychology
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.StopCircle
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.layout.Measurable
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.diffHint
import dev.cagents.mobile.client.fullOutputHint
import dev.cagents.mobile.client.imageHint
import dev.cagents.mobile.client.isBlankThinking
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.ToolStatus

/**
 * One transcript item. Prose reads in full; tool activity is one line until
 * opened. Without [onDetail], nothing opens; given [updateOn], the computer
 * whose cagents is too old to serve details, the item says so where they
 * would open.
 */
@Composable
internal fun TranscriptItem(
    item: Item,
    onDetail: ((TranscriptDetail) -> Unit)? = null,
    streaming: Boolean = false,
    updateOn: String? = null,
) {
    val hint = updateOn?.takeIf { onDetail == null }?.let { updateHint(item.body, it) }
    if (item.isBlankThinking) return
    when (val body = item.body) {
        is ItemBody.Text -> when {
            item.role == Role.User -> UserMessage(body.text)
            body.thinking -> Thinking(item.id, body.text)
            item.role == Role.System -> SystemLine(body.text)
            else -> AssistantText(body, finished = !streaming)
        }
        is ItemBody.Command -> ActivityRow(
            id = item.id,
            icon = when (body.action) {
                CommandAction.Read -> Icons.Outlined.Description
                CommandAction.Search -> Icons.Outlined.Search
                CommandAction.List -> Icons.Outlined.FolderOpen
                else -> Icons.Outlined.Terminal
            },
            title = body.label.ifBlank { body.command },
            monospaceTitle = body.label.isBlank(),
            status = body.status,
            trailing = listOfNotNull(
                body.exitCode?.takeIf { it != 0 }?.let { "exit $it" },
                body.durationMs?.let(::formatDuration),
            ).joinToString(" · "),
        ) {
            if (body.label.isNotBlank()) Code(body.command)
            if (body.output.isNotBlank()) Code(body.output, clipped = body.clipped && onDetail == null)
            if (body.clipped && onDetail != null) {
                TextButton(onClick = { onDetail(TranscriptDetail(item.id, DetailKind.Output, "Command output")) }) {
                    Text("Read full output")
                }
            }
            hint?.let { UpdateHint(it) }
        }
        is ItemBody.Changes -> {
            val added = body.files.sumOf { it.addedLines }
            val removed = body.files.sumOf { it.removedLines }
            ActivityRow(
                id = item.id,
                icon = Icons.Outlined.EditNote,
                title = if (body.files.size == 1) body.files.single().path.substringAfterLast('/') else "Edited ${body.files.size} files",
                status = body.status,
                trailing = "+$added −$removed",
            ) {
                body.files.forEach { file ->
                    Row(
                        Modifier.fillMaxWidth()
                            .then(
                                if (onDetail == null) Modifier else Modifier.clickable {
                                    onDetail(TranscriptDetail(item.id, DetailKind.Diff, file.path, file.path))
                                },
                            )
                            .padding(vertical = 8.dp),
                    ) {
                        Text(
                            buildString {
                                file.from?.let { append(it).append(" → ") }
                                append(file.path)
                            },
                            style = MaterialTheme.typography.bodySmall,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            "+${file.addedLines} −${file.removedLines}",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                hint?.let { UpdateHint(it) }
            }
        }
        is ItemBody.WebSearch -> ActivityRow(
            id = item.id,
            icon = Icons.Outlined.Language,
            title = "Searched “${body.query}”",
            status = null,
            trailing = if (body.results.isEmpty()) "" else "${body.results.size} results",
        ) {
            body.results.forEach { result ->
                Column(Modifier.padding(vertical = 3.dp)) {
                    Text(result.title, style = MaterialTheme.typography.bodySmall, fontWeight = FontWeight.Medium)
                    Text(result.url, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
        is ItemBody.Tool -> ActivityRow(
            id = item.id,
            icon = Icons.Outlined.Build,
            title = toolName(body.name),
            status = body.status,
            trailing = "",
        ) {
            if (body.input.isNotBlank() && body.input != "{}") Code(body.input)
            if (body.output.isNotBlank()) Code(body.output, clipped = body.clipped && onDetail == null)
            if (body.outputClipped && onDetail != null) {
                TextButton(onClick = { onDetail(TranscriptDetail(item.id, DetailKind.Output, "Tool output")) }) {
                    Text("Read full output")
                }
            }
            hint?.let { UpdateHint(it) }
        }
        is ItemBody.Image -> ActivityRow(
            id = item.id,
            icon = Icons.Outlined.Image,
            title = body.description.ifBlank { "Image" },
            status = null,
            trailing = if (body.available && onDetail != null) "View" else "on the computer",
            expandable = hint != null,
            onClick = if (body.available && onDetail != null) {
                { onDetail(TranscriptDetail(item.id, DetailKind.Image, body.description.ifBlank { "Image" })) }
            } else null,
        ) { hint?.let { UpdateHint(it) } }
        is ItemBody.Delivery -> Delivery(item.id, body)
        is ItemBody.Unknown -> SystemLine("Something this app can't show yet (${body.kind.ifBlank { "unknown" }})")
    }
}

/**
 * What [body] says in place of the details it would open, were [computer]'s
 * cagents new enough to serve them; null where it has none to open.
 */
internal fun updateHint(body: ItemBody, computer: String): String? = when (body) {
    is ItemBody.Command -> if (body.clipped) fullOutputHint(computer) else null
    // An older computer marks clipped tool output with `clipped` alone.
    is ItemBody.Tool -> if (body.outputClipped || body.clipped) fullOutputHint(computer) else null
    is ItemBody.Image -> imageHint(computer)
    is ItemBody.Changes -> if (body.files.isNotEmpty()) diffHint(computer) else null
    else -> null
}

/** A quiet line where a detail would open if the computer's cagents served it. */
@Composable
private fun UpdateHint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(vertical = 6.dp),
    )
}

@Composable
private fun UserMessage(text: String) {
    Box(Modifier.fillMaxWidth().padding(start = 48.dp, end = 12.dp, top = 10.dp, bottom = 4.dp), contentAlignment = Alignment.CenterEnd) {
        Surface(
            color = MaterialTheme.colorScheme.primaryContainer,
            contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
            shape = RoundedCornerShape(20.dp, 20.dp, 6.dp, 20.dp),
        ) {
            SelectionContainer {
                Text(text, style = MaterialTheme.typography.bodyLarge, modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp))
            }
        }
    }
}

@Composable
private fun AssistantText(body: ItemBody.Text, finished: Boolean) {
    val quiet = body.commentary
    MarkdownText(
        body.text,
        finished = finished,
        appendOrigin = body.appendOrigin,
        style = if (quiet) MaterialTheme.typography.bodyMedium else MaterialTheme.typography.bodyLarge,
        color = if (quiet) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.onSurface,
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 6.dp),
    )
}

/** [text] set as Markdown, as an answer is; [finished] once no more of it is coming. */
@Composable
internal fun MarkdownText(
    text: String,
    modifier: Modifier = Modifier,
    finished: Boolean = true,
    style: TextStyle = MaterialTheme.typography.bodyLarge,
    color: Color = MaterialTheme.colorScheme.onSurface,
    appendOrigin: Any? = null,
) {
    val markdown = remember { IncrementalMarkdown() }
    val blocks = remember(text, finished, appendOrigin) { markdown.blocks(text, finished, appendOrigin) }
    // A list item's marker takes a column of its own, wide enough for the
    // answer's longest number, and a nested list's marker sits where its
    // parent's text starts.
    val longestMarker = remember(blocks) {
        blocks.maxOfOrNull { (it as? MarkdownBlock.ListItem)?.marker.let { m -> if (m is ListMarker.Number) "${m.number}".length + 1 else 0 } } ?: 0
    }
    val markerWidth = with(LocalDensity.current) { (style.fontSize * maxOf(1.5f, 0.62f * longestMarker)).toDp() }
    val step = markerWidth + MARKER_GAP
    SelectionContainer {
        MarkdownColumn(blocks, style, color, markerWidth, step, modifier)
    }
}

@Composable
private fun MarkdownColumn(blocks: List<MarkdownBlock>, style: TextStyle, color: Color, markerWidth: Dp, step: Dp, modifier: Modifier = Modifier) {
    Column(modifier) {
        blocks.forEachIndexed { index, block ->
            if (index > 0) {
                // A list's items sit closer together than the blocks around them.
                val tight = block.inList && blocks[index - 1].inList && (block as? MarkdownBlock.ListItem)?.marker != ListMarker.None
                Spacer(Modifier.height(if (tight) 4.dp else 8.dp))
            }
            // Its own scope, so a block already shown is skipped as the answer streams on.
            MarkdownBlockView(block, style, color, markerWidth, step)
        }
    }
}

@Composable
private fun MarkdownBlockView(block: MarkdownBlock, style: TextStyle, color: Color, markerWidth: Dp, step: Dp) {
    when (block) {
        is MarkdownBlock.Code -> Code(block.text, modifier = Modifier.padding(start = step * block.depth))
        is MarkdownBlock.Heading -> Text(
            inlineMarkdown(block.text),
            style = if (block.level <= 2) MaterialTheme.typography.titleMedium else MaterialTheme.typography.titleSmall,
            color = color,
        )
        is MarkdownBlock.Paragraph -> Text(inlineMarkdown(block.text), style = style, color = color)
        is MarkdownBlock.ListItem -> Row(Modifier.padding(start = step * block.depth)) {
            Text(
                when (val marker = block.marker) {
                    ListMarker.Bullet -> BULLETS[block.depth % BULLETS.size]
                    is ListMarker.Number -> "${marker.number}${marker.delimiter}"
                    ListMarker.None -> ""
                },
                style = style,
                color = color,
                textAlign = TextAlign.End,
                maxLines = 1,
                modifier = Modifier.widthIn(min = markerWidth),
            )
            Spacer(Modifier.width(MARKER_GAP))
            Text(inlineMarkdown(block.text), style = style, color = color, modifier = Modifier.weight(1f))
        }
        is MarkdownBlock.Quote -> {
            // The bar drawn rather than laid out, so the quote measures no
            // intrinsics, which a table within it can't give.
            val bar = MaterialTheme.colorScheme.outlineVariant
            MarkdownColumn(
                block.blocks,
                style,
                MaterialTheme.colorScheme.onSurfaceVariant,
                markerWidth,
                step,
                Modifier
                    .padding(start = step * block.depth)
                    .drawBehind {
                        val width = QUOTE_BAR.toPx()
                        // At the start edge, which is the right one in a right-to-left layout.
                        val x = if (layoutDirection == LayoutDirection.Rtl) size.width - width else 0f
                        drawRoundRect(bar, Offset(x, 0f), Size(width, size.height), CornerRadius(2.dp.toPx()))
                    }
                    .padding(start = QUOTE_BAR + 12.dp),
            )
        }
        MarkdownBlock.Rule -> HorizontalDivider(Modifier.padding(vertical = 4.dp))
        is MarkdownBlock.Table -> MarkdownTable(block, Modifier.padding(start = step * block.depth))
    }
}

/**
 * A pipe table: each column as wide as its widest cell, up to a limit past
 * which its cells wrap. Wider than the screen, columns give up their room
 * down to their longest words before the whole scrolls sideways.
 */
@Composable
private fun MarkdownTable(table: MarkdownBlock.Table, modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    val style = MaterialTheme.typography.bodyMedium
    val horizontal = rememberScrollState()
    val rule = colors.outlineVariant
    val cell = @Composable { text: String, column: Int, header: Boolean ->
        Text(
            inlineMarkdown(text),
            style = style,
            fontWeight = if (header) FontWeight.SemiBold else null,
            textAlign = when (table.alignments[column]) {
                CellAlignment.Start -> TextAlign.Start
                CellAlignment.Center -> TextAlign.Center
                CellAlignment.End -> TextAlign.End
            },
            modifier = Modifier
                .then(if (header) Modifier.background(colors.surfaceContainerHigh) else Modifier)
                .drawBehind { drawLine(rule, Offset(0f, size.height), Offset(size.width, size.height), 1.dp.toPx()) }
                .padding(horizontal = 10.dp, vertical = 6.dp),
        )
    }
    BoxWithConstraints(modifier.fillMaxWidth()) {
        val available = constraints.maxWidth
        Layout(
            content = {
                table.header.forEachIndexed { column, text -> cell(text, column, true) }
                table.rows.forEach { row -> row.forEachIndexed { column, text -> cell(text, column, false) } }
            },
            modifier = Modifier
                .fillMaxWidth()
                .sidewaysScrollAffordance(horizontal, colors.background, colors.onSurfaceVariant.copy(alpha = 0.45f))
                .horizontalScroll(horizontal)
                .padding(bottom = 8.dp),
        ) { measurables, _ ->
            val columns = table.header.size
            val limit = TABLE_COLUMN_LIMIT.roundToPx()
            fun widest(column: Int, width: (Measurable) -> Int) =
                (column until measurables.size step columns).maxOf { width(measurables[it]) }.coerceAtMost(limit)
            val wanted = IntArray(columns) { column -> widest(column) { it.maxIntrinsicWidth(Constraints.Infinity) } }
            val least = IntArray(columns) { column -> widest(column) { it.minIntrinsicWidth(Constraints.Infinity) } }
            val widths = fitColumns(wanted, least, available)
            val heights = measurables.indices.chunked(columns).map { row ->
                row.maxOf { measurables[it].minIntrinsicHeight(widths[it % columns]) }
            }
            val placeables = measurables.mapIndexed { i, measurable ->
                measurable.measure(Constraints.fixed(widths[i % columns], heights[i / columns]))
            }
            layout(widths.sum(), heights.sum()) {
                var y = 0
                placeables.chunked(columns).forEachIndexed { row, cells ->
                    var x = 0
                    cells.forEachIndexed { column, placeable ->
                        placeable.place(x, y)
                        x += widths[column]
                    }
                    y += heights[row]
                }
            }
        }
    }
}

private val TABLE_COLUMN_LIMIT = 240.dp

private val QUOTE_BAR = 3.dp

/**
 * Column widths for [available] room: each as [wanted] when they all fit.
 * Else the widest give up room first, all held to one width but none below
 * its [least] (its longest word), so short columns such as file names stay
 * on one line; when even the longest words don't fit, those, scrolling
 * sideways.
 */
internal fun fitColumns(wanted: IntArray, least: IntArray, available: Int): IntArray {
    val floor = IntArray(wanted.size) { minOf(least[it], wanted[it]) }
    if (wanted.sum() <= available) return wanted
    if (floor.sum() >= available) return floor
    fun heldTo(cap: Int) = IntArray(wanted.size) { maxOf(floor[it], minOf(wanted[it], cap)) }
    // The widest cap that fits: heldTo(0) is the floors, which do.
    var low = 0
    var high = wanted.max()
    while (low < high) {
        val cap = (low + high + 1) / 2
        if (heldTo(cap).sum() <= available) low = cap else high = cap - 1
    }
    val widths = heldTo(low)
    // A pixel each, first columns first, to the held ones: fewer are left than are held.
    var left = available - widths.sum()
    for (i in widths.indices) {
        if (left == 0) break
        if (widths[i] < wanted[i] && widths[i] == low) {
            widths[i]++
            left--
        }
    }
    return widths
}

private val MARKER_GAP = 6.dp

/** A list's bullets, by how deeply it is nested. */
private val BULLETS = listOf("•", "◦", "▪")

private val MarkdownBlock.inList: Boolean
    get() = when (this) {
        is MarkdownBlock.ListItem -> true
        is MarkdownBlock.Code -> depth > 0
        is MarkdownBlock.Quote -> depth > 0
        is MarkdownBlock.Table -> depth > 0
        else -> false
    }

@Composable
private fun Thinking(id: String, text: String) {
    var open by rememberSaveable(id) { mutableStateOf(false) }
    Column(
        Modifier
            .fillMaxWidth()
            .clickable { open = !open }
            .padding(horizontal = 16.dp, vertical = 6.dp)
            .animateContentSize(),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Outlined.Psychology, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.width(8.dp))
            Text(
                if (open) text else text.lineSequence().firstOrNull { it.isNotBlank() }?.trim().orEmpty().ifEmpty { "Thinking" },
                style = MaterialTheme.typography.bodySmall,
                fontStyle = FontStyle.Italic,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = if (open) Int.MAX_VALUE else 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun SystemLine(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 6.dp),
    )
}

/** A compact, tappable line for tool activity; its detail opens beneath it. */
@Composable
private fun ActivityRow(
    id: String,
    icon: ImageVector,
    title: String,
    status: ToolStatus?,
    trailing: String,
    monospaceTitle: Boolean = false,
    expandable: Boolean = true,
    onClick: (() -> Unit)? = null,
    detail: @Composable () -> Unit,
) {
    var open by rememberSaveable(id) { mutableStateOf(false) }
    Column(
        Modifier
            .fillMaxWidth()
            .then(when {
                onClick != null -> Modifier.clickable(onClick = onClick)
                expandable -> Modifier.clickable { open = !open }
                else -> Modifier
            })
            .padding(horizontal = 16.dp, vertical = 5.dp)
            .animateContentSize(),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(icon, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.width(10.dp))
            Text(
                title,
                style = MaterialTheme.typography.bodyMedium,
                fontFamily = if (monospaceTitle) FontFamily.Monospace else null,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            if (trailing.isNotEmpty()) {
                Spacer(Modifier.width(8.dp))
                Text(trailing, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            status?.let {
                Spacer(Modifier.width(8.dp))
                StatusIcon(it)
            }
        }
        if (open) {
            Column(Modifier.padding(start = 26.dp, top = 6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                detail()
            }
        }
    }
}

@Composable
private fun StatusIcon(status: ToolStatus) {
    val colors = LocalStatusColors.current
    when (status) {
        ToolStatus.Running -> CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 1.5.dp)
        ToolStatus.Succeeded, ToolStatus.Ended -> Icon(Icons.Outlined.Check, "Succeeded", Modifier.size(16.dp), tint = colors.success)
        ToolStatus.Failed -> Icon(Icons.Outlined.Close, "Failed", Modifier.size(16.dp), tint = MaterialTheme.colorScheme.error)
        ToolStatus.Denied -> Icon(Icons.Outlined.Block, "Denied", Modifier.size(16.dp), tint = MaterialTheme.colorScheme.error)
        ToolStatus.Stopped -> Icon(Icons.Outlined.StopCircle, "Stopped", Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        ToolStatus.Waiting -> Icon(Icons.Outlined.HourglassEmpty, "Waiting", Modifier.size(16.dp), tint = colors.attention)
        ToolStatus.Unknown -> Unit
    }
}

@Composable
private fun Delivery(id: String, body: ItemBody.Delivery) {
    var open by rememberSaveable(id) { mutableStateOf(false) }
    OutlinedCard(
        onClick = { open = !open },
        modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
    ) {
        Column(Modifier.padding(12.dp).animateContentSize()) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Outlined.Inbox, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.secondary)
                Spacer(Modifier.width(8.dp))
                Text(
                    body.heading,
                    style = MaterialTheme.typography.labelLarge,
                    maxLines = if (open) Int.MAX_VALUE else 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            if (body.body.isNotBlank()) {
                Spacer(Modifier.size(6.dp))
                Text(
                    body.body + if (open && body.clipped) "\n…" else "",
                    style = MaterialTheme.typography.bodyMedium,
                    maxLines = if (open) Int.MAX_VALUE else 3,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

/**
 * Text kept as written, in monospace. A long line scrolls sideways rather
 * than wrapping; while more of it lies past an edge, that edge fades out
 * and a thin bar beneath shows how much there is and where the view is.
 */
@Composable
fun Code(text: String, clipped: Boolean = false, preserveTrailingWhitespace: Boolean = false, modifier: Modifier = Modifier) {
    val background = MaterialTheme.colorScheme.surfaceContainerHigh
    val thumb = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.45f)
    val horizontal = rememberScrollState()
    Surface(
        color = background,
        shape = RoundedCornerShape(8.dp),
        modifier = modifier.fillMaxWidth(),
    ) {
        Column {
            if (clipped) {
                Text(
                    "Earlier output is on the computer",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(start = 10.dp, end = 10.dp, top = 8.dp),
                )
            }
            Box(
                Modifier
                    .heightIn(max = 360.dp)
                    .sidewaysScrollAffordance(horizontal, background, thumb)
                    .verticalScroll(rememberScrollState())
                    .horizontalScroll(horizontal),
            ) {
                Text(
                    if (preserveTrailingWhitespace) text else text.trimEnd(),
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    softWrap = false,
                    modifier = Modifier.padding(10.dp).widthIn(min = 0.dp),
                )
            }
        }
    }
}

private val EDGE_FADE = 28.dp
private val THUMB_HEIGHT = 3.dp

/**
 * Shows that [state] can scroll sideways: fades the edges with more beyond
 * them into [background], and draws a [thumb] along the bottom. Drawn from
 * the scroll position alone, so scrolling never recomposes.
 */
private fun Modifier.sidewaysScrollAffordance(state: ScrollState, background: Color, thumb: Color) = drawWithContent {
    drawContent()
    val max = state.maxValue
    if (max <= 0 || max == Int.MAX_VALUE) return@drawWithContent
    val fade = EDGE_FADE.toPx().coerceAtMost(size.width / 4)
    if (state.value < max) {
        drawRect(
            Brush.horizontalGradient(listOf(background.copy(alpha = 0f), background), startX = size.width - fade, endX = size.width),
            topLeft = Offset(size.width - fade, 0f),
            size = Size(fade, size.height),
        )
    }
    if (state.value > 0) {
        drawRect(
            Brush.horizontalGradient(listOf(background, background.copy(alpha = 0f)), startX = 0f, endX = fade),
            size = Size(fade, size.height),
        )
    }
    val inset = 6.dp.toPx()
    val track = size.width - 2 * inset
    val viewport = state.viewportSize.toFloat().takeIf { it > 0f } ?: size.width
    val length = (track * viewport / (viewport + max)).coerceAtLeast(24.dp.toPx())
    val height = THUMB_HEIGHT.toPx()
    drawRoundRect(
        thumb,
        topLeft = Offset(inset + (track - length) * state.value / max, size.height - height - 2.dp.toPx()),
        size = Size(length, height),
        cornerRadius = CornerRadius(height / 2),
    )
}

private fun toolName(name: String): String =
    if (name.startsWith("mcp__")) name.removePrefix("mcp__").replace("__", " · ") else name

private fun formatDuration(ms: Long): String = when {
    ms < 1000 -> "${ms}ms"
    ms < 60_000 -> "%.1fs".format(ms / 1000.0)
    else -> "${ms / 60_000}m ${(ms % 60_000) / 1000}s"
}

private val inlinePattern = Regex("""`([^`]+)`|\*\*([^*]+)\*\*|(?<![\w*])\*([^*\s][^*]*)\*(?![\w*])""")

@Composable
private fun inlineMarkdown(text: String): AnnotatedString {
    val codeBackground = MaterialTheme.colorScheme.surfaceContainerHigh
    val contentColor = LocalContentColor.current
    return remember(text, codeBackground, contentColor) {
        buildAnnotatedString {
            var last = 0
            for (match in inlinePattern.findAll(text)) {
                append(text, last, match.range.first)
                val (code, bold, emphasis) = match.destructured
                when {
                    code.isNotEmpty() -> withStyle(SpanStyle(fontFamily = FontFamily.Monospace, background = codeBackground)) { append(code) }
                    bold.isNotEmpty() -> withStyle(SpanStyle(fontWeight = FontWeight.SemiBold)) { append(bold) }
                    else -> withStyle(SpanStyle(fontStyle = FontStyle.Italic)) { append(emphasis) }
                }
                last = match.range.last + 1
            }
            append(text, last, text.length)
        }
    }
}
