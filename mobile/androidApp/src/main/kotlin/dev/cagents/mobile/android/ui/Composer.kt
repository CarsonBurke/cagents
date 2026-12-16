package dev.cagents.mobile.android.ui

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.filled.Mic
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.ArrowDropUp
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Mic
import androidx.compose.material.icons.outlined.Schedule
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.scale
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.busyModes
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.client.sendLabel
import dev.cagents.mobile.client.sendModeDetail
import dev.cagents.mobile.client.sendModeHint
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.SendMode
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.delay

/** How long after a send Stop stays inactive, so a second tap meant for Send doesn't stop the turn it steered. */
private val STOP_ARM_DELAY = 1500.milliseconds

/**
 * Writes to the conversation, as the desktop's composer does: one row, with
 * the + for photos, commands and settings, the field, the microphone to
 * dictate into it, and Send. While a turn runs, Send steers it, as the field
 * says until the person writes, and the arrow beside Send, or holding Send,
 * offers queueing the message for the next turn instead, or stopping. With
 * nothing written, Stop takes Send's place. A `/` at the start offers the
 * provider's commands and skills.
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
    val text = watch.text
    val images = watch.images
    val sending = watch.sending
    val preparing = watch.preparing > 0
    val commands = caps.can(Feature.SlashCommands)
    // A second tap meant for Send, where Stop takes its place once the text
    // clears, mustn't interrupt the turn it just steered.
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

    val context = LocalContext.current
    val dictation = remember(watch) { Dictation(context.applicationContext, { watch.input }) { watch.input = it } }
    DisposableEffect(dictation) { onDispose { dictation.stop() } }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { dictation.stop() }
    var micRefused by rememberSaveable(session) { mutableStateOf(false) }
    val askForMic = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        micRefused = !granted
        if (granted) {
            dictation.start()
        } else {
            // Android asks again only while it would show why; after that, only Settings can allow it.
            val asksAgain = context.findActivity()?.shouldShowRequestPermissionRationale(Manifest.permission.RECORD_AUDIO) == true
            dictation.tell(if (asksAgain) "Dictation needs the microphone." else "Dictation needs the microphone. Allow it in the app’s settings.")
        }
    }
    val dictate = {
        if (ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
            micRefused = false
            dictation.start()
        } else {
            askForMic.launch(Manifest.permission.RECORD_AUDIO)
        }
    }

    val busy = state.busy
    val hasDraft = text.isNotBlank() || images.isNotEmpty()
    val canAttach = caps.can(Feature.ConversationDetails) && state.canAttachImage
    val photosOn = caps.updateFor(Feature.ConversationDetails)
    val canSend = connected && hasDraft && !sending && !preparing && watch.restored && (state.ready || busy) &&
        (images.isEmpty() || canAttach)
    val offered = remember(text, conversation.catalog, controls, commands, busy) {
        suggestions(text, conversation.catalog, controls, commands, busy)
    }
    val more = SheetOffer(conversation, caps).any
    // A reply while the agent waits on a decision goes the default way.
    val mode = if (busy) modes.first() else SendMode.Send

    fun send(how: SendMode) {
        // What was heard so far goes with it, as on the desktop.
        dictation.stop()
        stopArmed = false
        lastSend++
        watch.send(how) { delivered ->
            if (delivered) {
                onSent()
                // Count the delay from when the text cleared.
                lastSend++
            }
        }
    }

    Column(Modifier.padding(start = 4.dp, end = 8.dp, top = 6.dp, bottom = 6.dp)) {
        if (offered.isNotEmpty()) {
            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerHigh,
                shape = RoundedCornerShape(16.dp),
                modifier = Modifier.fillMaxWidth().padding(start = 4.dp, bottom = 8.dp),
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
            Hint("Commands run when this turn ends")
        }
        if (images.isNotEmpty() || preparing) {
            PhotoStrip(images, watch.preparing, removable = !sending, onRemove = watch::remove)
        }
        if (images.isNotEmpty() && !canAttach && connected) {
            Hint(if (images.size == 1) "This conversation can’t take a photo now. Remove it to send." else "This conversation can’t take photos now. Remove them to send.")
        }
        watch.imageError?.let { Note(it, error = true, onDismiss = watch::dismissImageError) }
        dictation.note?.let { note ->
            Note(
                note,
                action = "Settings".takeIf { micRefused },
                onAction = { context.openAppSettings() },
                onDismiss = { dictation.tell(null) },
            )
        }
        if (dictation.on) DictationStrip(dictation)
        Row(verticalAlignment = Alignment.Bottom) {
            if (more) {
                IconButton(onClick = { watch.sheet = SheetFrom.Composer }, enabled = !sending) {
                    Icon(Icons.Outlined.Add, if (canAttach) "Add photos, commands and more" else "Commands and settings")
                }
            } else if (photosOn != null) {
                // Where the + would be, say what would bring it.
                IconButton(onClick = { vm.tell(photoHint(photosOn)) }) {
                    Icon(
                        Icons.Outlined.Add, "Add a photo, needs a newer cagents on $photosOn",
                        tint = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                    )
                }
            } else {
                Spacer(Modifier.width(8.dp))
            }
            val focusManager = LocalFocusManager.current
            TextField(
                value = watch.input,
                onValueChange = {
                    dictation.edited(it)
                    watch.input = it
                },
                readOnly = !watch.restored,
                placeholder = {
                    Text(
                        when {
                            !connected -> "Waiting for the connection…"
                            waiting -> "Reply without deciding"
                            busy -> sendModeHint(mode)
                            !state.ready -> "Starting…"
                            else -> "Message"
                        },
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                },
                trailingIcon = if (dictation.available && watch.restored) ({ MicButton(dictation, dictate) }) else null,
                maxLines = 6,
                shape = RoundedCornerShape(24.dp),
                colors = TextFieldDefaults.colors(
                    focusedContainerColor = MaterialTheme.colorScheme.surfaceContainerHighest,
                    unfocusedContainerColor = MaterialTheme.colorScheme.surfaceContainerHighest,
                    disabledContainerColor = MaterialTheme.colorScheme.surfaceContainerHighest,
                    focusedIndicatorColor = Color.Transparent,
                    unfocusedIndicatorColor = Color.Transparent,
                    disabledIndicatorColor = Color.Transparent,
                ),
                modifier = Modifier.weight(1f).heightIn(min = 48.dp).focusRequester(focus).escapeLeavesField(focusManager),
            )
            Spacer(Modifier.width(6.dp))
            if (busy && !hasDraft && !waiting) {
                FilledTonalIconButton(
                    onClick = { vm.interrupt(session) },
                    enabled = connected && stopArmed,
                    colors = IconButtonDefaults.filledTonalIconButtonColors(
                        containerColor = MaterialTheme.colorScheme.errorContainer,
                        contentColor = MaterialTheme.colorScheme.onErrorContainer,
                    ),
                    modifier = Modifier.size(48.dp),
                ) { Icon(Icons.Outlined.Stop, "Stop the turn") }
            } else {
                SendButton(
                    mode = mode,
                    enabled = canSend,
                    // Only while a turn runs is there another way to send.
                    others = if (busy && !waiting && hasDraft) modes.drop(1) else emptyList(),
                    onStop = { vm.interrupt(session); Unit }.takeIf { busy && !waiting && connected },
                    onSend = ::send,
                )
            }
        }
    }
}

private fun sendIcon(mode: SendMode): ImageVector =
    if (mode == SendMode.Queue) Icons.Outlined.Schedule else Icons.AutoMirrored.Outlined.Send

/**
 * Send, in [mode]. Where the message could go [others] ways, as while a turn
 * runs, the arrow beside it, or holding it, opens them, with Stop.
 */
@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun SendButton(mode: SendMode, enabled: Boolean, others: List<SendMode>, onStop: (() -> Unit)?, onSend: (SendMode) -> Unit) {
    var open by remember { mutableStateOf(false) }
    // Stop is offered here too, so a turn can be stopped without clearing what is written.
    val choices = others.isNotEmpty() || onStop != null
    val container = if (enabled) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface.copy(alpha = 0.12f)
    val content = if (enabled) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface.copy(alpha = 0.38f)
    Box {
        Row(
            Modifier.height(48.dp).clip(CircleShape).background(container),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                Modifier
                    .size(48.dp)
                    .combinedClickable(
                        enabled = enabled,
                        role = Role.Button,
                        onClickLabel = sendLabel(mode),
                        onLongClickLabel = "More ways to send".takeIf { choices },
                        onLongClick = if (choices) ({ open = true }) else null,
                        onClick = { onSend(mode) },
                    ),
                contentAlignment = Alignment.Center,
            ) { Icon(sendIcon(mode), sendLabel(mode), tint = content) }
            if (choices) {
                Box(
                    Modifier
                        .height(48.dp)
                        .width(28.dp)
                        .clickable(role = Role.Button, onClickLabel = "More ways to send") { open = true },
                    contentAlignment = Alignment.CenterStart,
                ) { Icon(Icons.Outlined.ArrowDropUp, "More ways to send", tint = if (enabled) content else MaterialTheme.colorScheme.onSurfaceVariant) }
            }
        }
        DropdownMenu(expanded = open && choices, onDismissRequest = { open = false }) {
            (listOf(mode) + others).forEach { choice ->
                DropdownMenuItem(
                    enabled = enabled,
                    leadingIcon = { Icon(sendIcon(choice), null) },
                    text = {
                        Column {
                            Text(sendModeHint(choice), fontWeight = if (choice == mode) FontWeight.Medium else null)
                            Text(sendModeDetail(choice), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    },
                    onClick = {
                        open = false
                        onSend(choice)
                    },
                )
            }
            onStop?.let { stop ->
                HorizontalDivider()
                DropdownMenuItem(
                    leadingIcon = { Icon(Icons.Outlined.Stop, null, tint = MaterialTheme.colorScheme.error) },
                    text = { Text("Stop the turn", color = MaterialTheme.colorScheme.error) },
                    onClick = {
                        open = false
                        stop()
                    },
                )
            }
        }
    }
}

/** The microphone in the field: Dictate, or, while listening, Stop dictating. */
@Composable
private fun MicButton(dictation: Dictation, start: () -> Unit) {
    if (dictation.on) {
        IconButton(
            onClick = dictation::finish,
            colors = IconButtonDefaults.iconButtonColors(
                containerColor = MaterialTheme.colorScheme.primaryContainer,
                contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
            ),
        ) { Icon(Icons.Filled.Mic, "Stop dictating") }
    } else {
        IconButton(onClick = start) { Icon(Icons.Outlined.Mic, "Dictate") }
    }
}

/** While dictating, as the desktop's strip above the draft: how it is listening, and Discard and Done. */
@Composable
private fun DictationStrip(dictation: Dictation) {
    val level by animateFloatAsState(dictation.level, label = "level")
    Row(
        Modifier.fillMaxWidth().heightIn(min = 40.dp).padding(start = 16.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.size(20.dp), contentAlignment = Alignment.Center) {
            Box(
                Modifier
                    .size(10.dp)
                    .scale(1f + level)
                    .background(MaterialTheme.colorScheme.primary, CircleShape),
            )
        }
        Spacer(Modifier.width(8.dp))
        Text(
            when (dictation.phase) {
                Dictation.Phase.Opening -> "Opening the microphone…"
                Dictation.Phase.Finishing -> "Finishing…"
                else -> "Listening…"
            },
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f),
        )
        TextButton(onClick = dictation::discard) { Text("Discard") }
        TextButton(onClick = dictation::finish, enabled = dictation.phase != Dictation.Phase.Finishing) { Text("Done") }
    }
}

@Composable
private fun Hint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(start = 16.dp, bottom = 8.dp),
    )
}

/** Why something the person asked for didn't happen, until they dismiss it or try again. */
@Composable
private fun Note(text: String, error: Boolean = false, action: String? = null, onAction: () -> Unit = {}, onDismiss: () -> Unit) {
    Row(Modifier.fillMaxWidth().padding(start = 16.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(
            text,
            style = MaterialTheme.typography.bodySmall,
            color = if (error) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f),
        )
        action?.let { TextButton(onClick = onAction) { Text(it) } }
        IconButton(onClick = onDismiss) { Icon(Icons.Outlined.Close, "Dismiss", Modifier.size(18.dp)) }
    }
}

internal tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findActivity()
    else -> null
}

private fun Context.openAppSettings() {
    runCatching {
        startActivity(
            Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", packageName, null))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }
}
