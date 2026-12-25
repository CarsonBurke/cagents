package dev.cagents.mobile.android.ui

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.client.fileName
import dev.cagents.mobile.client.fileSize
import dev.cagents.mobile.protocol.MAX_STAGED_BYTES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILE_BYTES
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Opens the phone's files, to add those chosen to [attached] with
 * room for [photoLimit] photos, after which it calls [onAdded]; [tell] says
 * why it can't. It lives with the screen, as [rememberPhotoSources] does.
 */
@Composable
internal fun rememberFilePicker(attached: Attachments, photoLimit: Int, tell: (String) -> Unit, onAdded: () -> Unit): () -> Unit {
    val context = LocalContext.current
    val latestLimit by rememberUpdatedState(photoLimit)
    val latestOnAdded by rememberUpdatedState(onAdded)
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        attached.addFiles(context, uris, latestLimit)
        if (uris.isNotEmpty()) latestOnAdded()
    }
    return remember(attached) {
        {
            runCatching { picker.launch(arrayOf("*/*")) }.onFailure { tell("This phone has no app to choose files with.") }
        }
    }
}

/** A file the person picked, as the app that has it describes it, which may leave out its [size]. */
internal class PickedFile(val name: String, val size: Long?, val image: Boolean)

internal suspend fun pickedFile(context: Context, uri: Uri): PickedFile = withContext(Dispatchers.IO) {
    val resolver = context.contentResolver
    var name: String? = null
    var size: Long? = null
    resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use {
        if (it.moveToFirst()) {
            name = it.getString(0)
            size = if (it.isNull(1)) null else it.getLong(1)
        }
    }
    PickedFile(fileName(name), size, image = resolver.getType(uri)?.startsWith("image/") == true)
}

/** Why [name] doesn't go with a message whose files are [others] already, when its [size] is too much, or null when it fits. */
internal fun tooLarge(name: String, size: Long, others: Long): String? = when {
    size > MAX_UPLOAD_FILE_BYTES -> "$name is over ${fileSize(MAX_UPLOAD_FILE_BYTES)}, the most a phone can send."
    others + size > MAX_STAGED_BYTES -> "$name doesn’t fit: the files of one message go up to ${fileSize(MAX_STAGED_BYTES)} together."
    else -> null
}

/** Why a file was left out. */
internal val fileLimitNote = "Up to $MAX_UPLOAD_FILES files go with one message."

/** The files going with the next message, each with its size and a way to take it off, and [preparing] still being read. */
@Composable
internal fun FileStrip(files: List<DraftFile>, preparing: Int, removable: Boolean, onRemove: (DraftFile) -> Unit) {
    LazyRow(
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        contentPadding = PaddingValues(horizontal = 12.dp),
        modifier = Modifier.padding(top = 8.dp),
    ) {
        items(files, key = { it.id }) { file ->
            FileCard {
                Icon(Icons.Outlined.Description, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
                Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp).widthIn(max = 176.dp).semantics(mergeDescendants = true) {}) {
                    Text(file.name, style = MaterialTheme.typography.bodyMedium, maxLines = 1, overflow = TextOverflow.MiddleEllipsis)
                    Text(fileSize(file.size), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                if (removable) {
                    IconButton(onClick = { onRemove(file) }, modifier = Modifier.size(48.dp)) {
                        Icon(Icons.Outlined.Close, "Remove ${file.name}", Modifier.size(18.dp))
                    }
                }
            }
        }
        items(preparing) {
            FileCard {
                CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                Text("Reading the file…", style = MaterialTheme.typography.bodyMedium, modifier = Modifier.padding(horizontal = 12.dp))
            }
        }
    }
}

@Composable
private fun FileCard(content: @Composable () -> Unit) {
    Surface(shape = RoundedCornerShape(12.dp), color = MaterialTheme.colorScheme.surfaceContainerHighest) {
        Row(Modifier.heightIn(min = 56.dp).padding(start = 12.dp), verticalAlignment = Alignment.CenterVertically) { content() }
    }
}

/** How much of the message's files the computer has, from 0 to 1, with a way to stop before the message goes. */
@Composable
internal fun SendingFiles(sent: Float, onCancel: () -> Unit) {
    val percent = (sent * 100).toInt()
    Row(Modifier.fillMaxWidth().padding(start = 14.dp, top = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f).semantics(mergeDescendants = true) { contentDescription = "Sending files, $percent percent" }) {
            Text("Sending files… $percent%", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            LinearProgressIndicator(progress = { sent }, modifier = Modifier.fillMaxWidth().padding(top = 4.dp))
        }
        Spacer(Modifier.width(8.dp))
        TextButton(onClick = onCancel, modifier = Modifier.heightIn(min = 48.dp)) { Text("Cancel") }
    }
}
