package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.AttachFile
import androidx.compose.material.icons.outlined.Compress
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material.icons.outlined.PhotoCamera
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.fileHint
import dev.cagents.mobile.client.photoHint
import dev.cagents.mobile.client.reasoningFor
import dev.cagents.mobile.client.reasoningLabel
import dev.cagents.mobile.protocol.FastModeState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILES

/** Where the sheet was opened: the composer's + adds to the message; the conversation's settings only change it. */
internal enum class SheetFrom { Composer, Settings }

/**
 * What the sheet has for a conversation, which also decides whether the
 * composer shows its +.
 */
internal class SheetOffer(conversation: Conversation, caps: Capabilities) {
    private val state = conversation.state
    private val catalog = conversation.catalog
    val settings = caps.can(Feature.ChatSettings)
    val photo = caps.can(Feature.ConversationDetails) && state.canAttachImage
    /** The computer that would offer photos once updated, while it doesn't. */
    val photosOn = if (photo) null else caps.updateFor(Feature.ConversationDetails)
    val files = caps.can(Feature.AttachFiles) && state.canAttachImage
    /** The computer that would take files once updated, while it takes only photos. */
    val filesOn = if (photo) caps.updateFor(Feature.AttachFiles) else null
    val compact = settings && state.controls?.compact == true
    private val commands = caps.can(Feature.SlashCommands)
    val skills = commands && catalog.skills.isNotEmpty()
    /** Commands, skills, or compacting, whichever the computer runs. */
    val typed = commands && (catalog.commands.isNotEmpty() || catalog.skills.isNotEmpty() || compact)
    val any get() = photo || files || settings || typed
}

/**
 * What can be added to the next message and changed about the conversation:
 * a photo, a file, a command or skill, the model and its reasoning, the permission
 * mode, fast mode, and compacting. Opened from the composer's +, with all of
 * it, or from the conversation's settings, with only what changes the
 * conversation. Each choice shows what the computer last confirmed, so a
 * change appears once it has taken.
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
internal fun ComposerSheet(
    vm: MainViewModel,
    session: String,
    conversation: Conversation,
    caps: Capabilities,
    connected: Boolean,
    watch: ConversationWatch,
    from: SheetFrom,
    /** The camera and the photo picker, which live with the screen so their answer outlasts the sheet. */
    photos: PhotoSources,
    /** How many photos one message takes here. */
    photoLimit: Int,
    /** Opens the phone's files, which lives with the screen too. */
    chooseFiles: () -> Unit,
) {
    val state = conversation.state
    val catalog = conversation.catalog
    val offer = SheetOffer(conversation, caps)
    val settings = offer.settings
    val composing = from == SheetFrom.Composer
    val close = { watch.sheet = null }

    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(onDismissRequest = close, sheetState = sheet) {
        Column(Modifier.keepSheetInView(sheet).verticalScroll(rememberScrollState()).windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom)).clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth).padding(bottom = 16.dp)) {
            if (composing) {
                AddActions(
                    watch.attached, photoLimit.takeIf { offer.photo } ?: 0, offer.files, enabled = !watch.sending, photos,
                    chooseFiles = chooseFiles, onChosen = close,
                )
            }
            if (composing && offer.typed) {
                // A command sent while a turn runs would reach the agent as words; skills still load.
                val now = !state.busy || offer.skills
                Action(
                    Icons.Outlined.Terminal, "Commands and skills",
                    when {
                        !state.busy -> "Type / in the message to choose one"
                        offer.skills -> "Skills now, commands when this turn ends"
                        else -> "Available when this turn ends"
                    },
                    enabled = now,
                ) {
                    close()
                    if (!watch.text.startsWith('/')) watch.input = TextFieldValue("/", TextRange(1))
                    watch.focusField()
                }
            }
            if (offer.compact) {
                // As on the desktop, compaction waits for the turn to end.
                Action(
                    Icons.Outlined.Compress, "Compact chat",
                    if (state.busy) "Available when this turn ends" else "Summarise the history to free context",
                    enabled = connected && !state.busy,
                ) {
                    close()
                    vm.compact(session)
                }
            }

            if (settings && catalog.models.isNotEmpty()) {
                SheetSection("Model")
                Column(Modifier.selectableGroup()) {
                    catalog.models.forEach { model ->
                        val current = model.id == state.model
                        SheetChoice(model.label, null, current, connected) {
                            // Without a level the provider returns to its default; keep the current one where the new model has it.
                            if (!current) vm.setModel(session, model.id, reasoningFor(model, state.reasoning))
                        }
                        if (current && model.reasoning.isNotEmpty()) {
                            FlowRow(
                                horizontalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(8.dp),
                                modifier = Modifier.padding(start = 56.dp, end = 16.dp, bottom = 8.dp),
                            ) {
                                model.reasoning.forEach { level ->
                                    FilterChip(
                                        selected = level == state.reasoning,
                                        onClick = { if (level != state.reasoning) vm.setModel(session, model.id, level) },
                                        label = { Text(reasoningLabel(level)) },
                                        enabled = connected,
                                    )
                                }
                            }
                        }
                    }
                }
            }

            if (settings && catalog.permissionModes.isNotEmpty()) {
                SheetSection("Permissions")
                Column(Modifier.selectableGroup()) {
                    catalog.permissionModes.forEach { mode ->
                        val current = mode.id == state.permissionMode
                        SheetChoice(mode.label, mode.description.ifEmpty { null }, current, connected) {
                            if (!current) vm.setPermissionMode(session, mode.id)
                        }
                    }
                }
            }

            state.fastMode?.takeIf { settings }?.let { fast ->
                val on = fast.state == FastModeState.On || fast.state == FastModeState.Cooldown
                // A disabled fast mode can still be turned off.
                val enabled = connected && (on || fast.disabledReason == null)
                HorizontalDivider(Modifier.padding(vertical = 8.dp))
                ListItem(
                    headlineContent = { Text("Fast mode") },
                    supportingContent = {
                        val note = fast.disabledReason ?: if (fast.state == FastModeState.Cooldown) "Resting after heavy use; it resumes by itself" else null
                        note?.let { Text(it) }
                    },
                    trailingContent = { Switch(checked = on, onCheckedChange = null, enabled = enabled) },
                    modifier = Modifier.toggleable(on, enabled = enabled, role = Role.Switch) { vm.setFastMode(session, it) },
                )
            }

            caps.updateFor(Feature.ChatSettings)?.let { computer ->
                SheetHint("Update cagents on ${computer.ifBlank { "this computer" }} to change the model and permissions from here.")
            }
            offer.photosOn?.takeIf { composing }?.let { SheetHint(photoHint(it)) }
            offer.filesOn?.takeIf { composing }?.let { SheetHint(fileHint(it)) }
            Spacer(Modifier.height(8.dp))
        }
    }
}

/**
 * The ways to add to [attached]: up to [photoLimit] photos, or none, and
 * [files] where the computer takes them. [onChosen] closes what offers them.
 */
@Composable
internal fun AddActions(
    attached: Attachments,
    photoLimit: Int,
    files: Boolean,
    enabled: Boolean,
    photos: PhotoSources,
    chooseFiles: () -> Unit,
    onChosen: () -> Unit,
) {
    if (photoLimit > 0) {
        // Where one photo fits, a new one takes its place.
        val full = photoLimit > 1 && attached.images.size + attached.preparing >= photoLimit
        Action(Icons.Outlined.PhotoCamera, "Take a photo", if (full) photoLimitNote(photoLimit) else "With the camera", enabled = enabled && !full) {
            onChosen()
            photos.takePhoto()
        }
        Action(
            Icons.Outlined.Image,
            if (photoLimit > 1) "Choose photos" else "Choose a photo",
            when {
                full -> photoLimitNote(photoLimit)
                photoLimit > 1 -> "Up to $photoLimit with one message"
                else -> "From this phone"
            },
            enabled = enabled && !full,
        ) {
            onChosen()
            photos.choosePhotos()
        }
    }
    if (files) {
        val full = attached.files.size + attached.preparingFiles >= MAX_UPLOAD_FILES
        Action(
            Icons.Outlined.AttachFile, "Choose files",
            if (full) fileLimitNote else "Such as a log or a PDF, up to $MAX_UPLOAD_FILES with one message",
            enabled = enabled && !full,
        ) {
            onChosen()
            chooseFiles()
        }
    }
}

@Composable
private fun Action(icon: androidx.compose.ui.graphics.vector.ImageVector, title: String, detail: String, enabled: Boolean = true, onClick: () -> Unit) {
    ListItem(
        headlineContent = { Text(title) },
        supportingContent = { Text(detail) },
        leadingContent = { Icon(icon, null) },
        colors = if (enabled) ListItemDefaults.colors() else ListItemDefaults.colors(
            headlineColor = MaterialTheme.colorScheme.onSurface.copy(alpha = 0.38f),
            supportingColor = MaterialTheme.colorScheme.onSurface.copy(alpha = 0.38f),
        ),
        modifier = Modifier.clickable(enabled = enabled, role = Role.Button, onClick = onClick),
    )
}

@Composable
internal fun SheetHint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.fillMaxWidth().padding(16.dp),
    )
}

@Composable
internal fun SheetSection(title: String) {
    HorizontalDivider(Modifier.padding(vertical = 8.dp))
    Text(
        title,
        style = MaterialTheme.typography.titleSmall,
        color = MaterialTheme.colorScheme.primary,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp).semantics { heading() },
    )
}

@Composable
internal fun SheetChoice(
    title: String,
    detail: String?,
    selected: Boolean,
    enabled: Boolean,
    /** A mark at the choice's end, such as a provider's. */
    mark: (@Composable () -> Unit)? = null,
    onClick: () -> Unit,
) {
    ListItem(
        headlineContent = { Text(title) },
        supportingContent = detail?.let { { Text(it) } },
        trailingContent = mark,
        leadingContent = { RadioButton(selected = selected, onClick = null, enabled = enabled) },
        modifier = Modifier.selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onClick),
    )
}
