package dev.cagents.mobile.android.ui

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.AttachFile
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.SendMode
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** How long after a send Stop stays inactive, so a second tap meant for Send doesn't stop the turn it steered. */
private val STOP_ARM_DELAY = 1500.milliseconds

/**
 * Writes to the conversation. While a turn runs, a message either steers it
 * or waits in the queue for it to end, and the stop button interrupts it.
 */
@Composable
internal fun Composer(
    vm: MainViewModel,
    session: String,
    state: ConversationState,
    connected: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    /** Whether the agent waits on a decision, which a stop wouldn't end. */
    waiting: Boolean,
    onSent: () -> Unit,
) {
    var mode by rememberSaveable(session) { mutableStateOf(SendMode.Steer) }
    var preparing by remember { mutableStateOf(false) }
    var imageError by remember { mutableStateOf<String?>(null) }
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) {
            preparing = true
            imageError = null
            scope.launch {
                try {
                    watch.image = prepareImage(context, uri)
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    imageError = "Couldn’t prepare this image. Try a smaller photo."
                } finally {
                    preparing = false
                }
            }
        }
    }
    val text = watch.text
    val image = watch.image
    val sending = watch.sending
    // Stop takes Send's place once the text clears; a second tap meant for
    // Send mustn't interrupt the turn it just steered.
    var stopArmed by remember { mutableStateOf(true) }
    var lastSend by remember { mutableIntStateOf(0) }
    LaunchedEffect(lastSend) {
        if (lastSend == 0) return@LaunchedEffect
        stopArmed = false
        delay(STOP_ARM_DELAY)
        stopArmed = true
    }
    val busy = state.busy
    val hasDraft = text.isNotBlank() || image != null
    val canAttach = caps.can(Feature.ConversationDetails) && state.canAttachImage
    val photosOn = caps.updateFor(Feature.ConversationDetails)
    val canSend = connected && hasDraft && !sending && !preparing && watch.restored && (state.ready || busy)
        && (image == null || canAttach)

    Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
        image?.let {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    it.name, modifier = Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodySmall,
                )
                IconButton(onClick = { watch.image = null }, enabled = !sending && !preparing) {
                    Icon(Icons.Outlined.Close, "Remove image")
                }
            }
        }
        imageError?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        if (image != null && !canAttach && connected) {
            Text(
                "This conversation can’t take a photo now. Remove it to send.",
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                style = MaterialTheme.typography.bodySmall,
            )
        }
        AnimatedVisibility(visible = busy && hasDraft) {
            SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth().padding(bottom = 8.dp)) {
                listOf(SendMode.Steer to "Steer now", SendMode.Queue to "After this turn").forEachIndexed { index, (value, label) ->
                    SegmentedButton(
                        selected = mode == value,
                        onClick = { mode = value },
                        shape = SegmentedButtonDefaults.itemShape(index, 2),
                    ) { Text(label) }
                }
            }
        }
        Row(verticalAlignment = Alignment.Bottom) {
            if (photosOn != null) {
                // Where the photo button would be, say what would bring it.
                IconButton(onClick = { vm.tell(photoHint(photosOn)) }) {
                    Icon(
                        Icons.Outlined.AttachFile, "Attach image, needs a newer cagents on $photosOn",
                        tint = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                    )
                }
            } else if (canAttach) {
                if (preparing) {
                    CircularProgressIndicator(Modifier.padding(12.dp).size(20.dp), strokeWidth = 2.dp)
                } else {
                    IconButton(
                        onClick = { picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly)) },
                        enabled = connected && !sending,
                    ) { Icon(Icons.Outlined.AttachFile, if (image == null) "Attach image" else "Replace image") }
                }
            }
            OutlinedTextField(
                value = watch.input,
                onValueChange = { watch.input = it },
                readOnly = !watch.restored,
                placeholder = {
                    Text(
                        when {
                            !connected -> "Waiting for the connection…"
                            waiting -> "Reply without deciding"
                            busy -> "Steer or queue a message"
                            !state.ready -> "Starting…"
                            else -> "Message"
                        },
                    )
                },
                maxLines = 6,
                shape = RoundedCornerShape(24.dp),
                modifier = Modifier.weight(1f),
            )
            Spacer(Modifier.width(8.dp))
            if (busy && !hasDraft && !waiting) {
                FilledTonalIconButton(
                    onClick = { vm.interrupt(session) },
                    enabled = connected && stopArmed,
                    colors = IconButtonDefaults.filledTonalIconButtonColors(
                        containerColor = MaterialTheme.colorScheme.errorContainer,
                        contentColor = MaterialTheme.colorScheme.onErrorContainer,
                    ),
                    modifier = Modifier.size(52.dp),
                ) { Icon(Icons.Outlined.Stop, "Stop the turn") }
            } else {
                FilledIconButton(
                    onClick = {
                        stopArmed = false
                        lastSend++
                        watch.send(text.trim(), if (busy) mode else SendMode.Send) { delivered ->
                            if (delivered) {
                                onSent()
                                // Count the delay from when the text cleared and Stop appeared.
                                lastSend++
                            }
                        }
                    },
                    enabled = canSend,
                    modifier = Modifier.size(52.dp),
                ) { Icon(Icons.AutoMirrored.Outlined.Send, if (busy && mode == SendMode.Queue) "Queue" else "Send") }
            }
        }
    }
}
