package dev.cagents.mobile.android.ui

import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.BitmapFactory
import android.speech.RecognizerIntent
import android.speech.SpeechRecognizer
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Mic
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.busyModeCaption
import dev.cagents.mobile.client.busyModeSwitch
import dev.cagents.mobile.client.busyModes
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.SendMode
import java.util.Base64
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

/** How long after a send Stop stays inactive, so a second tap meant for Send doesn't stop the turn it steered. */
private val STOP_ARM_DELAY = 1500.milliseconds

/**
 * Writes to the conversation. While a turn runs, Send steers it by default,
 * as the line under the field says, and "Queue instead" holds the message
 * for after the turn. Stop stays beside it for as long as the turn runs.
 * The + opens what else can go with a message or change about the
 * conversation; a `/` at the start offers the provider's commands and skills.
 */
@Composable
internal fun Composer(
    vm: MainViewModel,
    session: String,
    conversation: Conversation,
    connected: Boolean,
    caps: Capabilities,
    watch: ConversationWatch,
    /** Whether the agent waits on a decision, which a stop wouldn't end. */
    waiting: Boolean,
    onSent: () -> Unit,
) {
    val state = conversation.state
    val controls = state.controls?.takeIf { caps.can(Feature.QueueControl) }
    val modes = busyModes(controls)
    // Null until the person picks the alternative; a send, or the turn's end, goes back to the default.
    var picked by rememberSaveable(session) { mutableStateOf<SendMode?>(null) }
    // A reply while the agent waits on a decision goes the default way, which the line under the field says only while it works.
    val busyMode = picked?.takeIf { it in modes && !waiting } ?: modes.first()
    val text = watch.text
    val image = watch.image
    val sending = watch.sending
    val preparing = watch.preparing
    val commands = caps.can(Feature.SlashCommands)
    // Stop stays put while Send comes and goes beside it; still, a second tap
    // meant for Send mustn't interrupt the turn it just steered.
    var stopArmed by remember { mutableStateOf(true) }
    var lastSend by remember { mutableIntStateOf(0) }
    LaunchedEffect(lastSend) {
        if (lastSend == 0) return@LaunchedEffect
        stopArmed = false
        delay(STOP_ARM_DELAY)
        stopArmed = true
    }
    val focus = remember { FocusRequester() }
    LaunchedEffect(watch.focusRequests) { if (watch.focusRequests > 0) runCatching { focus.requestFocus() } }

    val busy = state.busy
    LaunchedEffect(busy) { if (!busy) picked = null }
    val hasDraft = text.isNotBlank() || image != null
    val canAttach = caps.can(Feature.ConversationDetails) && state.canAttachImage
    val photosOn = caps.updateFor(Feature.ConversationDetails)
    val canSend = connected && hasDraft && !sending && !preparing && watch.restored && (state.ready || busy) &&
        (image == null || canAttach)
    val offered = remember(text, conversation.catalog, controls, commands, busy) {
        suggestions(text, conversation.catalog, controls, commands, busy)
    }
    val more = SheetOffer(conversation, caps).any

    Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
        if (offered.isNotEmpty()) {
            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerHigh,
                shape = RoundedCornerShape(16.dp),
                modifier = Modifier.fillMaxWidth().padding(bottom = 8.dp),
            ) {
                Column(Modifier.heightIn(max = 240.dp).verticalScroll(rememberScrollState()).padding(vertical = 4.dp)) {
                    offered.forEach { suggestion ->
                        Column(
                            Modifier
                                .fillMaxWidth()
                                .clickable(onClickLabel = if (suggestion.skill) "Use skill" else "Use command") {
                                    watch.input = TextFieldValue(suggestion.insert, TextRange(suggestion.insert.length))
                                }
                                .heightIn(min = 48.dp)
                                .padding(horizontal = 16.dp, vertical = 8.dp),
                        ) {
                            Text(
                                (if (suggestion.skill) "Skill · " else "/") + suggestion.name,
                                style = MaterialTheme.typography.bodyMedium,
                                fontWeight = FontWeight.Medium,
                            )
                            if (suggestion.description.isNotBlank()) {
                                Text(
                                    suggestion.description,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            }
        }
        // A command typed during a turn has nothing to match; say why rather than nothing.
        if (busy && commands && offered.isEmpty() && text.startsWith('/') && text.none { it.isWhitespace() } &&
            conversation.catalog.commands.isNotEmpty()
        ) {
            Text(
                "Commands run when this turn ends",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(start = 16.dp, bottom = 8.dp),
            )
        }
        image?.let { PhotoTray(it, removable = !sending && !preparing) { watch.image = null } }
        if (preparing) CircularProgressIndicator(Modifier.padding(bottom = 8.dp).size(20.dp), strokeWidth = 2.dp)
        watch.imageError?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        if (image != null && !canAttach && connected) {
            Text(
                "This conversation can’t take a photo now. Remove it to send.",
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                style = MaterialTheme.typography.bodySmall,
            )
        }
        Row(verticalAlignment = Alignment.Bottom) {
            if (more) {
                IconButton(onClick = { watch.sheet = SheetFrom.Composer }, enabled = !sending) {
                    Icon(Icons.Outlined.Add, "Add a photo, command or setting")
                }
            } else if (photosOn != null) {
                // Where the + would be, say what would bring it.
                IconButton(onClick = { vm.tell(photoHint(photosOn)) }) {
                    Icon(
                        Icons.Outlined.Add, "Add a photo, needs a newer cagents on $photosOn",
                        tint = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                    )
                }
            }
            val focusManager = LocalFocusManager.current
            OutlinedTextField(
                value = watch.input,
                onValueChange = { watch.input = it },
                readOnly = !watch.restored,
                placeholder = {
                    Text(
                        when {
                            !connected -> "Waiting for the connection…"
                            waiting -> "Reply without deciding"
                            busy -> "Message the agent"
                            !state.ready -> "Starting…"
                            else -> "Message"
                        },
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                },
                trailingIcon = if (text.isEmpty() && watch.restored) ({ Dictation(watch) { vm.tell("This phone has no speech recognition.") } }) else null,
                maxLines = 6,
                shape = RoundedCornerShape(24.dp),
                modifier = Modifier.weight(1f).focusRequester(focus).escapeLeavesField(focusManager),
            )
            if (!busy || hasDraft) {
                Spacer(Modifier.width(8.dp))
                FilledIconButton(
                    onClick = {
                        stopArmed = false
                        lastSend++
                        watch.send(if (busy) busyMode else SendMode.Send) { delivered ->
                            if (delivered) {
                                picked = null
                                onSent()
                                // Count the delay from when the text cleared.
                                lastSend++
                            }
                        }
                    },
                    enabled = canSend,
                    modifier = Modifier.size(52.dp),
                ) { Icon(Icons.AutoMirrored.Outlined.Send, when {
                    !busy -> "Send"
                    busyMode == SendMode.Queue -> "Queue"
                    busyMode == SendMode.Steer -> "Steer"
                    else -> "Send"
                }) }
            }
            if (busy && !waiting) {
                Spacer(Modifier.width(8.dp))
                FilledTonalIconButton(
                    onClick = { vm.interrupt(session) },
                    enabled = connected && stopArmed,
                    colors = IconButtonDefaults.filledTonalIconButtonColors(
                        containerColor = MaterialTheme.colorScheme.errorContainer,
                        contentColor = MaterialTheme.colorScheme.onErrorContainer,
                    ),
                    modifier = Modifier.size(52.dp),
                ) { Icon(Icons.Outlined.Stop, "Stop the turn") }
            }
        }
        if (busy && !waiting) {
            // What Send does while the turn runs, and the one other way.
            Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.padding(start = 16.dp).heightIn(min = 40.dp)) {
                Text(
                    busyModeCaption(busyMode),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.weight(1f, fill = false),
                )
                modes.firstOrNull { it != busyMode }?.let { other ->
                    TextButton(onClick = { picked = other }) { Text(busyModeSwitch(other)) }
                }
            }
        }
    }
}

/** The photo going with the next message, as a thumbnail that can be taken off. */
@Composable
private fun PhotoTray(image: ImageAttachment, removable: Boolean, onRemove: () -> Unit) {
    // Decoded off the main thread: a photo is up to a few megabytes of base64.
    val bitmap by produceState<ImageBitmap?>(null, image) {
        value = withContext(Dispatchers.Default) {
            runCatching {
                val bytes = Base64.getDecoder().decode(image.pngBase64)
                BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.asImageBitmap()
            }.getOrNull()
        }
    }
    Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.padding(bottom = 8.dp)) {
        Box {
            val shown = bitmap
            if (shown != null) {
                Image(
                    shown, "Photo to send: ${image.name}",
                    contentScale = ContentScale.Crop,
                    modifier = Modifier.size(72.dp).clip(RoundedCornerShape(12.dp)),
                )
            } else {
                Text(image.name, style = MaterialTheme.typography.bodySmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
        }
        IconButton(onClick = onRemove, enabled = removable) { Icon(Icons.Outlined.Close, "Remove photo") }
    }
}

/**
 * Speaking a message instead of typing it, through the phone's own speech
 * recognition, which asks for the microphone itself. Absent where the phone
 * has none.
 */
@Composable
private fun Dictation(watch: ConversationWatch, onUnavailable: () -> Unit) {
    val context = LocalContext.current
    val available = remember { SpeechRecognizer.isRecognitionAvailable(context) }
    if (!available) return
    val listen = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val heard = result.data?.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS)?.firstOrNull()
        if (!heard.isNullOrBlank()) {
            // The microphone shows only while the field is empty.
            watch.input = TextFieldValue(heard, TextRange(heard.length))
        }
    }
    IconButton(onClick = {
        try {
            listen.launch(
                Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
                    .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM),
            )
        } catch (_: ActivityNotFoundException) {
            onUnavailable()
        }
    }) { Icon(Icons.Outlined.Mic, "Dictate a message") }
}
