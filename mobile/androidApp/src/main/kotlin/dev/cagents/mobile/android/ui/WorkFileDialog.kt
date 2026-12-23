package dev.cagents.mobile.android.ui

import android.content.ClipData
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowLeft
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import dev.cagents.mobile.client.WorkFile
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.DetailPage
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * One changed file's patch over the whole screen, and the way to the next:
 * reading a change is going through its files. A long patch brings its next
 * page as its end nears.
 */
@Composable
internal fun WorkFileDialog(
    vm: MainViewModel,
    item: String,
    files: List<WorkFile>,
    index: Int,
    onShow: (index: Int) -> Unit,
    onDismiss: () -> Unit,
) {
    val file = files[index]
    Dialog(onDismissRequest = onDismiss, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        Surface(color = MaterialTheme.colorScheme.surface, modifier = Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize().safeDrawingPadding()) {
                // Read anew once its counts say it changed, and not for each commit that leaves it alone.
                key(file.change, file.range == null) { Patch(vm, item, file, onDismiss, Modifier.weight(1f)) }
                if (files.size > 1) {
                    HorizontalDivider()
                    Row(Modifier.fillMaxWidth().padding(horizontal = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                        IconButton(enabled = index > 0, onClick = { onShow(index - 1) }) {
                            Icon(Icons.AutoMirrored.Outlined.KeyboardArrowLeft, "Previous file")
                        }
                        Text(
                            "File ${index + 1} of ${files.size}" + if (file.range == null) ", not committed" else "",
                            style = MaterialTheme.typography.labelLarge,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Spacer(Modifier.weight(1f))
                        TextButton(enabled = index < files.lastIndex, onClick = { onShow(index + 1) }) {
                            Text("Next file")
                            Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, null)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun Patch(vm: MainViewModel, item: String, file: WorkFile, onDismiss: () -> Unit, modifier: Modifier) {
    var pages by remember { mutableStateOf(emptyList<DetailPage>()) }
    /** How many pages the reader has come to need. */
    var wanted by remember { mutableIntStateOf(1) }
    var attempt by remember { mutableIntStateOf(0) }
    var error by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(wanted, attempt) {
        while (pages.size < wanted && (pages.isEmpty() || pages.last().next != null)) {
            try {
                pages = pages + vm.workFile(file.call(item, pages.lastOrNull()?.next))
                error = null
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                error = e.message ?: "Couldn’t read this file."
                return@LaunchedEffect
            }
        }
    }
    val note = pages.firstOrNull()?.takeIf { it.kind != DetailKind.Diff }
    val patch = remember(pages) { if (note != null) null else patchLines(pages.flatMap { it.patches }) }

    Column(modifier) {
        Row(Modifier.fillMaxWidth().padding(start = 4.dp, end = 16.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            IconButton(onClick = onDismiss) { Icon(Icons.Outlined.Close, "Close") }
            Text(
                file.change.path,
                style = MaterialTheme.typography.titleMedium,
                fontFamily = FontFamily.Monospace,
                maxLines = 1,
                overflow = TextOverflow.StartEllipsis,
                modifier = Modifier.weight(1f),
            )
            // Selection reaches only the lines on screen; half a patch copied would pass for all of it.
            if (note == null && pages.isNotEmpty() && pages.last().next == null) CopyPatch(file, pages)
            Spacer(Modifier.width(8.dp))
            LineCounts(file.change)
        }
        HorizontalDivider()
        Box(Modifier.weight(1f).fillMaxWidth()) {
            when {
                pages.isEmpty() && error == null -> CircularProgressIndicator(Modifier.align(Alignment.Center))
                note != null -> Text(note.text, modifier = Modifier.align(Alignment.Center).padding(32.dp))
                patch != null && pages.isNotEmpty() -> DetailLines(patch.first, patch.second, onEnd = { if (error == null) wanted = pages.size + 1 })
            }
        }
        error?.let {
            HorizontalDivider()
            Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
                TextButton(onClick = {
                    // From the start: the file may have changed under the pages held.
                    pages = emptyList()
                    wanted = 1
                    error = null
                    attempt++
                }) { Text("Read again") }
            }
        }
    }
}

@Composable
private fun CopyPatch(file: WorkFile, pages: List<DetailPage>) {
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(1500)
            copied = false
        }
    }
    IconButton(onClick = {
        scope.launch {
            val text = pages.flatMap { it.patches }.joinToString("") { it.text }
            clipboard.setClipEntry(ClipEntry(ClipData.newPlainText(file.change.path, text)))
            copied = true
        }
    }) { Icon(if (copied) Icons.Outlined.Check else Icons.Outlined.ContentCopy, if (copied) "Copied" else "Copy the patch") }
}
