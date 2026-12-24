package dev.cagents.mobile.android.ui

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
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
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.ArrowDropUp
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
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.busyModes
import dev.cagents.mobile.client.chatSettingsHint
import dev.cagents.mobile.client.fileHint
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.client.runsCommand
import dev.cagents.mobile.client.sendLabel
import dev.cagents.mobile.client.sendModeDetail
import dev.cagents.mobile.client.sendModeHint
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.SendMode
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.delay

/** How long after a send Stop stays inactive, so a second tap meant for Send doesn't stop the turn it went to. */
private val STOP_ARM_DELAY = 1500.milliseconds

/**
 * Writes to the conversation in the [MessageBox], as the desktop's composer
 * does: with the + for photos, files, commands and permissions, the model,
 * the microphone, and Send. While a turn runs, the agent reads the message as
 * it works, as the field says until the person writes, and the arrow beside
 * Send, or holding Send, offers sending it when the turn is done instead, or
 * stopping. With nothing written, Stop takes Send's place. A `/` at the start offers the
 * provider's commands and skills.
 */
@Composable
internal fun Composer(
    vm: MainViewModel,
    session: String,
    conversation: Conversation,
    connected: Boolean,
    caps: Capabilities,
    /** Whose chat it is, for the model's mark. */
    provider: String?,
    /** What [provider] is called. */
    agent: String?,
    watch: ConversationWatch,
    /** Whether the agent waits on a decision, which a stop wouldn't end. */
    waiting: Boolean,
    onSent: () -> Unit,
) {
    val state = conversation.state
    val controls = state.controls?.takeIf { caps.can(Feature.QueueControl) }
    val modes = busyModes(controls)
    val text = watch.text
    val images = watch.attached.images
    val files = watch.attached.files
    val sending = watch.sending
    val preparing = watch.attached.preparing > 0
    val readingFiles = watch.attached.preparingFiles > 0
    val commands = caps.can(Feature.SlashCommands)
    // A second tap meant for Send, where Stop takes its place once the text
    // clears, mustn't interrupt the turn it just went to.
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

    val dictating = rememberDictating(watch, { watch.input }) { watch.input = it }

    val busy = state.busy
    val hasDraft = text.isNotBlank() || images.isNotEmpty() || files.isNotEmpty()
    val canAttach = caps.can(Feature.ConversationDetails) && state.canAttachImage
    val canAttachFiles = caps.can(Feature.AttachFiles) && state.canAttachImage
    val photosOn = caps.updateFor(Feature.ConversationDetails)
    // A reply while the agent waits on a decision goes the default way.
    val mode = if (busy) modes.first() else SendMode.Send
    // The computer refuses it, but only once the files have gone there.
    val loadedCommand = mode == SendMode.Send && (images.isNotEmpty() || files.isNotEmpty()) &&
        runsCommand(text, conversation.catalog, controls, commands)
    val canSend = connected && hasDraft && !sending && !preparing && !readingFiles && watch.restored && (state.ready || busy) &&
        (images.isEmpty() || canAttach) && (files.isEmpty() || canAttachFiles) && !loadedCommand
    val offered = remember(text, conversation.catalog, controls, commands, busy) {
        suggestions(text, conversation.catalog, controls, commands, busy)
    }
    val more = SheetOffer(conversation, caps).any

    fun send(how: SendMode) {
        // What was heard so far goes with it, as on the desktop.
        dictating.stop()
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

    Column(Modifier.padding(horizontal = 8.dp, vertical = 6.dp)) {
        if (offered.isNotEmpty()) {
            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerHigh,
                shape = RoundedCornerShape(16.dp),
                // Gives way to the message box, which stays whole over the keyboard.
                modifier = Modifier.weight(1f, fill = false).fillMaxWidth().padding(bottom = 8.dp),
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
        if (images.isNotEmpty() && !canAttach && connected) {
            Hint(if (images.size == 1) "This chat can’t take a photo now. Remove it to send." else "This chat can’t take photos now. Remove them to send.")
        }
        if (files.isNotEmpty() && !canAttachFiles && connected) {
            val outdated = caps.updateFor(Feature.AttachFiles)
            Hint(
                when {
                    outdated != null -> fileHint(outdated)
                    files.size == 1 -> "This chat can’t take a file now. Remove it to send."
                    else -> "This chat can’t take files now. Remove them to send."
                },
            )
        }
        if (loadedCommand && !sending) Hint("Send photos and files with a message, not a command.")
        watch.attached.error?.let { Note(it, error = true, onDismiss = watch.attached::dismissError) }
        DictationNote(dictating)
        MessageBox(
            value = watch.input,
            onValueChange = { watch.input = it },
            placeholder = when {
                !connected -> "Waiting for the connection…"
                waiting -> "Reply without deciding"
                busy -> sendModeHint(mode)
                !state.ready -> "Starting…"
                else -> "Message"
            },
            dictating = dictating,
            focus = focus,
            readOnly = !watch.restored,
            attachments = {
                if (images.isNotEmpty() || preparing) {
                    PhotoStrip(images, watch.attached.preparing, removable = !sending, onRemove = watch.attached::remove)
                }
                if (files.isNotEmpty() || readingFiles) {
                    FileStrip(files, watch.attached.preparingFiles, removable = !sending, onRemove = watch.attached::remove)
                }
                watch.filesSent?.let { SendingFiles(it, onCancel = watch::cancelSending) }
            },
            add = {
                if (more) {
                    IconButton(onClick = { watch.sheet = ChatSheet.Add }, enabled = !sending, modifier = Modifier.size(48.dp)) {
                        Icon(Icons.Outlined.Add, if (canAttachFiles) "Add photos, files, commands and more" else if (canAttach) "Add photos, commands and more" else "Commands and permissions")
                    }
                } else if (photosOn != null) {
                    // Where the + would be, say what would bring it.
                    IconButton(onClick = { vm.tell(photoHint(photosOn)) }, modifier = Modifier.size(48.dp)) {
                        Icon(
                            Icons.Outlined.Add, "Add a photo, needs a newer cagents on $photosOn",
                            tint = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                        )
                    }
                }
            },
            model = {
                chatModelLabel(conversation.catalog, state, agent)?.let { label ->
                    val outdated = caps.updateFor(Feature.ChatSettings)
                    ModelButton(
                        provider, label,
                        onChoose = when {
                            changesModel(conversation, caps) -> ({ watch.sheet = ChatSheet.Model })
                            outdated != null -> ({ vm.tell(chatSettingsHint(outdated)) })
                            else -> null
                        },
                    )
                }
            },
            send = {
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
            },
        )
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
internal fun SendButton(mode: SendMode, enabled: Boolean, others: List<SendMode>, onStop: (() -> Unit)?, onSend: (SendMode) -> Unit) {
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
                        .width(48.dp)
                        .clickable(role = Role.Button, onClickLabel = "More ways to send") { open = true },
                    contentAlignment = Alignment.Center,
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

internal tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findActivity()
    else -> null
}
