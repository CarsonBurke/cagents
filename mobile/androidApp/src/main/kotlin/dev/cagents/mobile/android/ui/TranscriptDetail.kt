package dev.cagents.mobile.android.ui

import android.content.ClipData
import android.graphics.Bitmap
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import kotlinx.coroutines.launch
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.width
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Surface
import androidx.compose.ui.Alignment
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.DetailPage
import dev.cagents.mobile.protocol.MAX_DOWNLOAD_IMAGE_BYTES
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.ByteArrayOutputStream
import java.util.Base64

internal data class TranscriptDetail(val item: String, val kind: DetailKind, val title: String, val path: String? = null)

@Composable
internal fun TranscriptDetailDialog(
    vm: MainViewModel,
    session: String,
    detail: TranscriptDetail,
    onDismiss: () -> Unit,
) {
    val cursors = remember { mutableStateListOf<String?>(null) }
    var index by remember { mutableIntStateOf(0) }
    var attempt by remember { mutableIntStateOf(0) }
    var page by remember { mutableStateOf<DetailPage?>(null) }
    var image by remember { mutableStateOf<Bitmap?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var loading by remember { mutableStateOf(true) }

    LaunchedEffect(index, attempt) {
        page = null
        error = null
        loading = true
        val request = Call.ReadDetail(session, detail.item, detail.kind, detail.path, cursors[index])
        try {
            if (detail.kind == DetailKind.Image) {
                image = loadTranscriptImage(vm, request)
            } else {
                page = vm.readDetail(request)
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: "Couldn’t load this detail."
        } finally {
            loading = false
        }
    }

    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    val pages = index > 0 || page?.next != null
    Dialog(onDismissRequest = onDismiss, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        Surface(color = MaterialTheme.colorScheme.surface, modifier = Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize().safeDrawingPadding()) {
                Row(
                    Modifier.fillMaxWidth().padding(start = 4.dp, end = 16.dp, top = 4.dp, bottom = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    IconButton(onClick = onDismiss) { Icon(Icons.Outlined.Close, "Close") }
                    Text(
                        detail.title,
                        style = MaterialTheme.typography.titleMedium,
                        fontFamily = if (detail.path != null) FontFamily.Monospace else null,
                        maxLines = 1,
                        overflow = TextOverflow.StartEllipsis,
                        modifier = Modifier.weight(1f),
                    )
                    // Selection reaches only the lines on screen, so the
                    // whole page is copied from here.
                    val text = remember(page) { page?.let { copyable(it) } }
                    if (!text.isNullOrEmpty()) {
                        var copied by remember(text) { mutableStateOf(false) }
                        LaunchedEffect(copied) {
                            if (copied) {
                                kotlinx.coroutines.delay(1500)
                                copied = false
                            }
                        }
                        IconButton(onClick = {
                            scope.launch {
                                clipboard.setClipEntry(ClipEntry(ClipData.newPlainText(detail.title, text)))
                                copied = true
                            }
                        }) {
                            Icon(
                                if (copied) Icons.Outlined.Check else Icons.Outlined.ContentCopy,
                                if (copied) "Copied" else if (pages) "Copy this page" else "Copy all",
                            )
                        }
                    }
                }
                HorizontalDivider()
                Box(Modifier.weight(1f).fillMaxWidth()) {
                    val current = page
                    val bitmap = image
                    when {
                        loading -> CircularProgressIndicator(Modifier.align(Alignment.Center))
                        error != null -> Text(
                            error.orEmpty(),
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.padding(16.dp),
                        )
                        bitmap != null -> Image(
                            bitmap.asImageBitmap(), detail.title,
                            modifier = Modifier.fillMaxSize().padding(8.dp),
                        )
                        current != null -> when (current.kind) {
                            DetailKind.Output -> if (current.text.isEmpty()) {
                                Text("No output.", modifier = Modifier.padding(16.dp))
                            } else {
                                DetailLines(remember(current) { current.text.trimEnd('\n').lines() }, patch = false)
                            }
                            DetailKind.Diff -> {
                                val lines = remember(current) { current.patches.joinToString("\n") { it.text }.trimEnd('\n').lines() }
                                if (lines.all { it.isEmpty() }) {
                                    Text("No diff was recorded.", modifier = Modifier.padding(16.dp))
                                } else {
                                    DetailLines(lines, patch = true)
                                }
                            }
                            else -> Unit
                        }
                        else -> Unit
                    }
                }
                if (pages || error != null) {
                    HorizontalDivider()
                    Row(Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp)) {
                        if (index > 0) TextButton(enabled = !loading, onClick = { index-- }) { Text("Previous") }
                        Spacer(Modifier.weight(1f))
                        if (error != null) TextButton(onClick = {
                            if (index == 0) {
                                attempt++
                            } else {
                                while (cursors.lastIndex > 0) cursors.removeAt(cursors.lastIndex)
                                index = 0
                            }
                        }) { Text("Reload") }
                        page?.next?.let { next ->
                            TextButton(enabled = !loading, onClick = {
                                if (cursors.size == index + 1) {
                                    cursors.add(next)
                                } else if (cursors[index + 1] != next) {
                                    while (cursors.lastIndex > index) cursors.removeAt(cursors.lastIndex)
                                    cursors.add(next)
                                }
                                index++
                            }) { Text("Next") }
                        }
                    }
                }
            }
        }
    }
}

/**
 * Saved output or a patch, a line each, kept as written: the whole scrolls
 * sideways together, as a code view does, so long lines never wrap, and
 * only the lines on screen are laid out. A patch's lines take its colours.
 */
@Composable
private fun DetailLines(text: List<String>, patch: Boolean) {
    // Tabs as four columns, and a line past what a layout can be as wide as
    // split over several, so every line's width is its length in advances.
    val lines = remember(text) {
        text.flatMap { raw ->
            val line = raw.replace("\t", "    ")
            if (line.length <= DETAIL_LINE_MAX) listOf(line) else line.chunked(DETAIL_LINE_MAX)
        }
    }
    val headers = remember(lines, patch) { if (patch) patchHeaders(lines) else null }
    val colors = MaterialTheme.colorScheme
    val status = LocalStatusColors.current
    val horizontal = rememberScrollState()
    // Monospace, so the widest line's width is its length in advances: every
    // line, and a patch line's wash, spans it, whichever lines are laid out.
    // (Wide characters, as CJK's, take two advances and may be cut short.)
    val measurer = rememberTextMeasurer()
    val density = LocalDensity.current
    val advance = remember(measurer) {
        measurer.measure("0000000000", TextStyle(fontFamily = FontFamily.Monospace, fontSize = 12.sp)).size.width / 10f
    }
    val widest = remember(lines) { lines.maxOfOrNull { it.length } ?: 0 }
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val width = maxOf(maxWidth, with(density) { (advance * widest).toDp() } + 48.dp)
        SelectionContainer {
            LazyColumn(
                Modifier.fillMaxSize().horizontalScroll(horizontal).width(width),
                contentPadding = PaddingValues(vertical = 8.dp),
            ) {
                items(lines.size) { index ->
                    val line = lines[index]
                    if (headers?.get(index) == true) {
                        Text(
                            line,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            color = colors.onSurfaceVariant,
                            softWrap = false,
                            modifier = Modifier.fillMaxWidth().background(colors.surfaceContainerHigh).padding(horizontal = 10.dp, vertical = 2.dp),
                        )
                    } else if (patch) {
                        PatchLine(line, status.success, colors.error)
                    } else {
                        Text(
                            line,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            lineHeight = 18.sp,
                            softWrap = false,
                            modifier = Modifier.padding(horizontal = 10.dp),
                        )
                    }
                }
            }
        }
    }
}

/**
 * Which of a patch's [lines] are headers rather than changed lines: `@@`,
 * and `diff`, `index`, `---` and `+++` before a file's first hunk. Within a
 * hunk, `--- x` is a removed `-- x` and `+++` an added `++`.
 */
internal fun patchHeaders(lines: List<String>): BooleanArray {
    var inHunk = false
    return BooleanArray(lines.size) { index ->
        val line = lines[index]
        when {
            line.startsWith("@@") -> { inHunk = true; true }
            line.startsWith("diff ") -> { inHunk = false; true }
            inHunk -> false
            else -> line.startsWith("---") || line.startsWith("+++") || line.startsWith("index ")
        }
    }
}

/** The longest line the detail lays out as one; longer ones continue on the next. */
private const val DETAIL_LINE_MAX = 2000

/** A text page as the person reads it: its output, or its patches one after another. */
private fun copyable(page: DetailPage): String? = when (page.kind) {
    DetailKind.Output -> page.text
    DetailKind.Diff -> page.patches.joinToString("\n") { it.text }.trimEnd('\n')
    else -> null
}

private suspend fun loadTranscriptImage(vm: MainViewModel, request: Call.ReadDetail): Bitmap =
    withContext(Dispatchers.IO) {
        val bytes = ByteArrayOutputStream()
        var cursor: String? = null
        do {
            val page = vm.readDetail(request.copy(cursor = cursor))
            // 192 KiB of binary data per server page, independently encoded.
            require(page.base64.isNotEmpty() && page.base64.length <= 256 * 1024) {
                "The computer sent an invalid image page."
            }
            val chunk = Base64.getDecoder().decode(page.base64)
            require(bytes.size() + chunk.size <= MAX_DOWNLOAD_IMAGE_BYTES) {
                "This image is too large to preview."
            }
            bytes.write(chunk)
            cursor = page.next
        } while (cursor != null)

        val encoded = bytes.toByteArray()
        boundedBitmap(encoded, 2048) ?: error("This image can’t be displayed.")
    }
