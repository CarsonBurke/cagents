package dev.cagents.mobile.android.ui

import kotlinx.coroutines.launch
import android.content.ClipData
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.material3.IconButton
import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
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
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material.icons.outlined.Inbox
import androidx.compose.material.icons.outlined.Psychology
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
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
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withLink
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.diffHint
import dev.cagents.mobile.client.fullOutputHint
import dev.cagents.mobile.client.imageHint
import dev.cagents.mobile.client.isBlankThinking
import dev.cagents.mobile.client.stopNotice
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.ToolStatus

/**
 * One transcript item read in full: a message, an answer, a thought, a
 * delivery or an image. A step of work is one line until opened (see
 * [StepRow]). What opens, and what says that the computer's cagents is too
 * old to open it, is [context]'s to say.
 */
@Composable
internal fun TranscriptItem(item: Item, context: TimelineContext) {
    val onDetail = context.onDetail
    val hint = context.updateOn?.takeIf { onDetail == null }?.let { updateHint(item.body, it) }
    if (item.isBlankThinking) return
    when (val body = item.body) {
        is ItemBody.Text -> when {
            item.role == Role.User -> UserMessage(item.id, body.text)
            body.thinking -> Thinking(item.id, body.text)
            item.role == Role.System -> SystemLine(body.text)
            else -> AssistantText(item, body, context)
        }
        is ItemBody.Command, is ItemBody.Changes, is ItemBody.WebSearch, is ItemBody.Tool ->
            StepRow(item, context)
        is ItemBody.Image -> {
            val pictures = context.picturesOf(item)
            if (pictures != null && pictures.pictures.isNotEmpty()) {
                SentPicture(pictures, body.description, sent = item.role == Role.User)
            } else {
                ImageRow(item.id, body, onDetail, hint)
            }
        }
        is ItemBody.Delivery -> item.stopNotice?.let { StopRow(it) } ?: Delivery(item.id, body)
        is ItemBody.Unknown -> SystemLine("Something this app can't show yet (${body.kind.ifBlank { "unknown" }})")
    }
}

/** The pictures [item] shows; null on a computer too old to say. */
@Composable
private fun TimelineContext.picturesOf(item: Item): ItemPictures? =
    remember(item.id, item.pictures, pictures) { pictures?.let { ItemPictures(item.id, item.pictures, it) } }

/** A picture the person [sent], at the end edge as their messages are; smaller than an answer's, which they haven't seen yet. */
@Composable
private fun SentPicture(pictures: ItemPictures, description: String, sent: Boolean) {
    Box(
        Modifier.fillMaxWidth().padding(start = if (sent) 48.dp else 16.dp, end = if (sent) 12.dp else 16.dp, top = 6.dp, bottom = 6.dp),
        contentAlignment = if (sent) Alignment.CenterEnd else Alignment.CenterStart,
    ) {
        OwnPicture(pictures, description, room = SENT_PICTURE, tallest = SENT_PICTURE)
    }
}

/** The most a picture the person sent takes either way, in dp. */
private const val SENT_PICTURE = 240f

/** A name that ends as a file's does, though not a picture's. */
private val otherFile = Regex("""\.(?!(?:png|jpe?g|gif|webp|bmp|heic|avif|svg|tiff?)$)[a-z0-9]{1,8}$""", RegexOption.IGNORE_CASE)

/** Whether an attachment is a file of another kind than a picture, which the computer names by its file name. */
internal fun ItemBody.Image.isOtherFile(): Boolean = !available && otherFile.containsMatchIn(description)

/** An image the agent looked at, or an image or a file the person sent: a tap opens it where the computer serves it. */
@Composable
private fun ImageRow(id: String, body: ItemBody.Image, onDetail: ((TranscriptDetail) -> Unit)?, hint: String?) {
    val open = onDetail?.takeIf { body.available }
    Column(
        Modifier
            .fillMaxWidth()
            .then(if (open != null) Modifier.clickable { open(TranscriptDetail(id, DetailKind.Image, body.description.ifBlank { "Image" })) } else Modifier)
            .heightIn(min = 48.dp)
            .padding(horizontal = 16.dp, vertical = 10.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(
                if (body.isOtherFile()) Icons.Outlined.Description else Icons.Outlined.Image,
                null,
                Modifier.size(16.dp),
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.width(10.dp))
            Text(
                body.description.ifBlank { "Image" },
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Spacer(Modifier.width(8.dp))
            Text(
                if (open != null) "View" else "On the computer",
                style = MaterialTheme.typography.labelMedium,
                color = if (open != null) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        hint?.let { UpdateHint(it) }
    }
}

/**
 * What an opened step shows: the command and its output, the files an edit
 * changed, a search's results, a tool's input and output, or a thought in
 * full; and where more is saved on the computer, the way to read it.
 */
@Composable
internal fun StepDetail(item: Item, context: TimelineContext, hint: String?) {
    val onDetail = context.onDetail
    when (val body = item.body) {
        is ItemBody.Command -> {
            if (body.label.isNotBlank() && body.label != body.command) {
                Text(body.label, style = MaterialTheme.typography.bodyMedium)
            }
            Code(body.command, caption = "Command")
            when {
                body.output.isNotBlank() -> Code(body.output, clipped = body.clipped && onDetail == null, caption = outputCaption(body.exitCode))
                body.status != ToolStatus.Running -> Text("No output.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if (body.clipped && onDetail != null) {
                TextButton(onClick = { onDetail(TranscriptDetail(item.id, DetailKind.Output, "Command output")) }) {
                    Text("Read full output")
                }
            }
        }
        is ItemBody.Changes -> body.files.forEach { file ->
            Row(
                Modifier.fillMaxWidth()
                    .then(
                        if (onDetail == null) Modifier else Modifier.clickable {
                            onDetail(TranscriptDetail(item.id, DetailKind.Diff, file.path, file.path))
                        },
                    )
                    .heightIn(min = 40.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    buildString {
                        file.from?.let { append(it).append(" → ") }
                        append(file.path)
                    },
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    maxLines = 1,
                    overflow = TextOverflow.StartEllipsis,
                    modifier = Modifier.weight(1f),
                )
                Spacer(Modifier.width(8.dp))
                Text(
                    "+${file.addedLines} \u2212${file.removedLines}",
                    style = MaterialTheme.typography.labelSmall,
                    fontFamily = FontFamily.Monospace,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        is ItemBody.WebSearch -> body.results.forEach { result ->
            Column(Modifier.padding(vertical = 3.dp)) {
                Text(result.title, style = MaterialTheme.typography.bodySmall, fontWeight = FontWeight.Medium)
                Text(result.url, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        is ItemBody.Tool -> {
            if (body.input.isNotBlank() && body.input != "{}") Code(body.input, caption = "Input")
            if (body.output.isNotBlank()) Code(body.output, clipped = body.clipped && onDetail == null, caption = "Output")
            if (body.outputClipped && onDetail != null) {
                TextButton(onClick = { onDetail(TranscriptDetail(item.id, DetailKind.Output, "Tool output")) }) {
                    Text("Read full output")
                }
            }
        }
        is ItemBody.Text -> MarkdownText(
            body.text,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        is ItemBody.Image -> {
            val pictures = context.picturesOf(item)
            if (pictures != null && pictures.pictures.isNotEmpty()) {
                BoxWithConstraints(Modifier.fillMaxWidth()) {
                    OwnPicture(pictures, body.description, room = maxWidth.value, tallest = STEP_PICTURE)
                }
            } else if (hint == null) {
                ImageRow(item.id, body, onDetail, null)
            }
        }
        else -> Unit
    }
    hint?.let { UpdateHint(it) }
}

/** The tallest a picture an agent's tool returned is drawn in its opened step, in dp. */
private const val STEP_PICTURE = 360f

private fun outputCaption(exitCode: Int?): String = if (exitCode != null && exitCode != 0) "Output · exit $exitCode" else "Output"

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

/**
 * The person's message, at the end edge in the accent's wash, as on the
 * desktop. A long one folds after a dozen lines until it is asked for.
 */
@Composable
private fun UserMessage(id: String, text: String) {
    var whole by rememberSaveable(id) { mutableStateOf(false) }
    // Folded where it runs past twelve lines as laid out, as the desktop folds a long message.
    var overflows by remember(text) { mutableStateOf(false) }
    Box(Modifier.fillMaxWidth().padding(start = 48.dp, end = 12.dp, top = 12.dp, bottom = 6.dp), contentAlignment = Alignment.CenterEnd) {
        Surface(
            color = MaterialTheme.colorScheme.primaryContainer,
            contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
            shape = RoundedCornerShape(14.dp),
        ) {
            Column(Modifier.padding(horizontal = 14.dp, vertical = 10.dp).animateContentSize()) {
                SelectionContainer {
                    Text(
                        text,
                        style = MaterialTheme.typography.bodyLarge,
                        maxLines = if (whole) Int.MAX_VALUE else USER_FOLD_LINES,
                        overflow = TextOverflow.Ellipsis,
                        onTextLayout = { if (!whole) overflows = it.hasVisualOverflow },
                    )
                }
                if (whole || overflows) {
                    TextButton(
                        onClick = { whole = !whole },
                        contentPadding = PaddingValues(horizontal = 0.dp),
                    ) {
                        Text(if (whole) "Show less" else "Show more", style = MaterialTheme.typography.labelLarge)
                    }
                }
            }
        }
    }
}

private const val USER_FOLD_LINES = 12

/** The person's message as it goes, until the computer's own copy of it takes its place; its files can be stopped by [onCancel]. */
@Composable
internal fun SendingMessage(message: OutgoingMessage, onCancel: () -> Unit) {
    val draft = message.draft
    val filesSent = message.filesSent
    Column(Modifier.fillMaxWidth(), horizontalAlignment = Alignment.End) {
        UserMessage(
            message.key,
            listOfNotNull(draft.text.trim().ifEmpty { null }, attachments(draft.images.size, draft.files)).joinToString("\n\n"),
        )
        when {
            message.delivered -> Unit
            filesSent != null -> Box(Modifier.padding(start = 48.dp)) { SendingFiles(filesSent, onCancel) }
            // Read out once, as it appears.
            else -> Text(
                "Sending",
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(end = 16.dp, bottom = 6.dp).semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
    }
}

@Composable
private fun AssistantText(item: Item, body: ItemBody.Text, context: TimelineContext) {
    val quiet = body.commentary
    Column {
        MarkdownText(
            body.text,
            finished = item.id != context.streaming,
            pictures = context.picturesOf(item),
            appendOrigin = body.appendOrigin,
            style = if (quiet) MaterialTheme.typography.bodyMedium else MaterialTheme.typography.bodyLarge,
            color = if (quiet) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.onSurface,
            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 6.dp),
        )
        context.noPictures?.let { hint ->
            if (remember(body.text) { namesPicture(body.text) }) {
                Box(Modifier.padding(horizontal = 16.dp)) { UpdateHint(hint) }
            }
        }
    }
}

/** [text] set as Markdown, as an answer is, with its [pictures] where it names them; [finished] once no more of it is coming. */
@Composable
internal fun MarkdownText(
    text: String,
    modifier: Modifier = Modifier,
    finished: Boolean = true,
    style: TextStyle = MaterialTheme.typography.bodyLarge,
    color: Color = MaterialTheme.colorScheme.onSurface,
    appendOrigin: Any? = null,
    pictures: ItemPictures? = null,
) {
    val markdown = remember { IncrementalMarkdown() }
    val blocks = remember(text, finished, appendOrigin) { markdown.blocks(text, finished, appendOrigin) }
    // Most answers show none, and keep the blocks they have.
    if (pictures == null || "![" !in text) return MarkdownBlocks(blocks, modifier, style, color)
    val shown = remember(blocks, pictures.pictures) { withFigures(blocks, pictures.pictures) }
    val figures = remember(shown, pictures) { ItemFigures(pictures.item, figuresIn(shown), pictures.chat) }
    CompositionLocalProvider(LocalItemFigures provides figures) { MarkdownBlocks(shown, modifier, style, color) }
}

/** [blocks] one beneath the other, as [MarkdownText] sets them; [whole], none of a block is left to scroll to or passed over: code and tables wrap, and stars stay. */
@Composable
internal fun MarkdownBlocks(
    blocks: List<MarkdownBlock>,
    modifier: Modifier = Modifier,
    style: TextStyle = MaterialTheme.typography.bodyLarge,
    color: Color = MaterialTheme.colorScheme.onSurface,
    whole: Boolean = false,
) {
    // A list item's marker takes a column of its own, wide enough for the
    // answer's longest number, and a nested list's marker sits where its
    // parent's text starts.
    val longestMarker = remember(blocks) {
        blocks.maxOfOrNull { (it as? MarkdownBlock.ListItem)?.marker.let { m -> if (m is ListMarker.Number) "${m.number}".length + 1 else 0 } } ?: 0
    }
    val markerWidth = with(LocalDensity.current) { (style.fontSize * maxOf(1.5f, 0.62f * longestMarker)).toDp() }
    val step = markerWidth + MARKER_GAP
    SelectionContainer {
        MarkdownColumn(blocks, style, color, markerWidth, step, modifier, whole)
    }
}

@Composable
private fun MarkdownColumn(blocks: List<MarkdownBlock>, style: TextStyle, color: Color, markerWidth: Dp, step: Dp, modifier: Modifier, whole: Boolean) {
    Column(modifier) {
        blocks.forEachIndexed { index, block ->
            if (index > 0) {
                // A list's items sit closer together than the blocks around them.
                val tight = block.inList && blocks[index - 1].inList && (block as? MarkdownBlock.ListItem)?.marker != ListMarker.None
                Spacer(Modifier.height(if (tight) 4.dp else 8.dp))
            }
            // Its own scope, so a block already shown is skipped as the answer streams on.
            MarkdownBlockView(block, style, color, markerWidth, step, whole)
        }
    }
}

@Composable
private fun MarkdownBlockView(block: MarkdownBlock, style: TextStyle, color: Color, markerWidth: Dp, step: Dp, whole: Boolean) {
    when (block) {
        is MarkdownBlock.Code -> Code(
            block.text,
            modifier = Modifier.padding(start = step * block.depth),
            caption = block.language.ifEmpty { "Code" },
            copyable = true,
            whole = whole,
        )
        is MarkdownBlock.Heading -> Text(
            inlineMarkdown(block.text, whole),
            style = if (block.level <= 2) MaterialTheme.typography.titleMedium else MaterialTheme.typography.titleSmall,
            color = color,
        )
        is MarkdownBlock.Paragraph -> Text(inlineMarkdown(block.text, whole), style = style, color = color)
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
            Text(inlineMarkdown(block.text, whole), style = style, color = color, modifier = Modifier.weight(1f))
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
                whole,
            )
        }
        is MarkdownBlock.Figures -> FigureGroup(block.figures, Modifier.padding(start = step * block.depth, top = 4.dp, bottom = 4.dp))
        MarkdownBlock.Rule -> HorizontalDivider(Modifier.padding(vertical = 4.dp))
        is MarkdownBlock.Table -> MarkdownTable(block, Modifier.padding(start = step * block.depth), whole)
    }
}

/**
 * A pipe table: each column as wide as its widest cell, up to a limit past
 * which its cells wrap. Wider than the screen, columns give up their room
 * down to their longest words before the whole scrolls sideways; a [whole]
 * one breaks those words instead.
 */
@Composable
private fun MarkdownTable(table: MarkdownBlock.Table, modifier: Modifier, whole: Boolean) {
    val colors = MaterialTheme.colorScheme
    val style = MaterialTheme.typography.bodyMedium
    val horizontal = rememberScrollState()
    val rule = colors.outlineVariant
    val cell = @Composable { text: String, column: Int, header: Boolean ->
        Text(
            inlineMarkdown(text, whole),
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
                .then(
                    if (whole) {
                        Modifier
                    } else {
                        Modifier
                            .sidewaysScrollAffordance(horizontal, colors.background, colors.onSurfaceVariant.copy(alpha = 0.45f))
                            .horizontalScroll(horizontal)
                    },
                )
                .padding(bottom = 8.dp),
        ) { measurables, room ->
            val columns = table.header.size
            val limit = TABLE_COLUMN_LIMIT.roundToPx()
            fun widest(column: Int, width: (Measurable) -> Int) =
                (column until measurables.size step columns).maxOf { width(measurables[it]) }.coerceAtMost(limit)
            val wanted = IntArray(columns) { column -> widest(column) { it.maxIntrinsicWidth(Constraints.Infinity) } }
            val least = IntArray(columns) { column ->
                widest(column) { it.minIntrinsicWidth(Constraints.Infinity) }.let { if (whole) minOf(it, available / columns) else it }
            }
            val widths = fitColumns(wanted, least, available)
            val heights = measurables.indices.chunked(columns).map { row ->
                row.maxOf { measurables[it].minIntrinsicHeight(widths[it % columns]) }
            }
            val placeables = measurables.mapIndexed { i, measurable ->
                measurable.measure(Constraints.fixed(widths[i % columns], heights[i / columns]))
            }
            // As wide as it has to be: narrower, it would be set in the middle rather than where the text starts.
            layout(widths.sum().coerceAtLeast(room.minWidth), heights.sum()) {
                var y = 0
                placeables.chunked(columns).forEachIndexed { row, cells ->
                    var x = 0
                    cells.forEachIndexed { column, placeable ->
                        placeable.placeRelative(x, y)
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
        is MarkdownBlock.Figures -> depth > 0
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
 * A [caption] heads it, as a code block's language does, with a copy
 * button when [copyable]. A [whole] one is laid out in full instead, its
 * long lines wrapped, so none of it is out of sight.
 */
@Composable
fun Code(
    text: String,
    clipped: Boolean = false,
    preserveTrailingWhitespace: Boolean = false,
    modifier: Modifier = Modifier,
    caption: String? = null,
    copyable: Boolean = false,
    whole: Boolean = false,
) {
    val background = MaterialTheme.colorScheme.surfaceContainerHigh
    val thumb = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.45f)
    val horizontal = rememberScrollState()
    val shown = if (preserveTrailingWhitespace) text else text.trimEnd()
    Surface(
        color = background,
        shape = RoundedCornerShape(8.dp),
        modifier = modifier.fillMaxWidth(),
    ) {
        Column {
            if (caption != null) {
                CodeCaption(caption, shown.takeIf { copyable }, whole)
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.6f))
            }
            if (clipped) {
                Text(
                    "Earlier output is on the computer",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(start = 10.dp, end = 10.dp, top = 8.dp),
                )
            }
            Box(
                if (whole) {
                    Modifier
                } else {
                    Modifier
                        .heightIn(max = 360.dp)
                        .sidewaysScrollAffordance(horizontal, background, thumb)
                        .verticalScroll(rememberScrollState())
                        .horizontalScroll(horizontal)
                },
            ) {
                Text(
                    shown,
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    softWrap = whole,
                    modifier = Modifier.padding(10.dp).widthIn(min = 0.dp),
                )
            }
        }
    }
}

/** A code frame's heading: its language, or what it holds, and a button that copies [copy] when given. */
@Composable
private fun CodeCaption(caption: String, copy: String?, whole: Boolean = false) {
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            kotlinx.coroutines.delay(1500)
            copied = false
        }
    }
    Row(
        Modifier.fillMaxWidth().heightIn(min = 32.dp).padding(start = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            caption,
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = if (whole) Int.MAX_VALUE else 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        if (copy != null) {
            IconButton(
                onClick = {
                    scope.launch {
                        clipboard.setClipEntry(ClipEntry(ClipData.newPlainText(caption, copy)))
                        copied = true
                    }
                },
                modifier = Modifier.size(48.dp),
            ) {
                Icon(
                    if (copied) Icons.Outlined.Check else Icons.Outlined.ContentCopy,
                    if (copied) "Copied" else "Copy this block",
                    Modifier.size(16.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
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

/** [text] set as [inlineRuns] reads it, a link to the web opening in the browser; others, as to a file, are only words here. [whole], the stars of bold and emphasis stay: they may be a glob's. */
@Composable
private fun inlineMarkdown(text: String, whole: Boolean): AnnotatedString {
    val codeBackground = MaterialTheme.colorScheme.surfaceContainerHigh
    val linkColor = MaterialTheme.colorScheme.primary
    return remember(text, whole, codeBackground, linkColor) {
        val links = TextLinkStyles(SpanStyle(color = linkColor, textDecoration = TextDecoration.Underline))
        buildAnnotatedString {
            for (run in inlineRuns(text, stars = whole)) {
                val style = SpanStyle(
                    fontFamily = FontFamily.Monospace.takeIf { run.code },
                    background = if (run.code) codeBackground else Color.Unspecified,
                    fontWeight = FontWeight.SemiBold.takeIf { run.bold },
                    fontStyle = FontStyle.Italic.takeIf { run.emphasis },
                )
                val address = run.link?.takeIf(::isWebAddress)
                if (address == null) withStyle(style) { append(run.text) }
                else withLink(LinkAnnotation.Url(address, links)) { withStyle(style) { append(run.text) } }
            }
        }
    }
}

/** [text] as written, the web addresses in it opening in the browser. */
@Composable
internal fun withAddresses(text: String): AnnotatedString {
    val linkColor = MaterialTheme.colorScheme.primary
    return remember(text, linkColor) {
        val links = TextLinkStyles(SpanStyle(color = linkColor, textDecoration = TextDecoration.Underline))
        buildAnnotatedString {
            append(text)
            webAddresses(text).forEach { at -> addLink(LinkAnnotation.Url(text.substring(at), links), at.first, at.last + 1) }
        }
    }
}

/** Whether [address] may open in the browser: nothing an agent or a pull request wrote reaches another app. */
internal fun isWebAddress(address: String): Boolean =
    address.startsWith("https://", ignoreCase = true) || address.startsWith("http://", ignoreCase = true)
