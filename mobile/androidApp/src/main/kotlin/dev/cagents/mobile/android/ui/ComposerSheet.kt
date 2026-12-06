package dev.cagents.mobile.android.ui

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Compress
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material.icons.outlined.Terminal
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
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.protocol.FastModeState
import dev.cagents.mobile.protocol.Feature

/**
 * What can be added to the next message and changed about the conversation:
 * a photo, a command or skill, the model and its reasoning, the permission
 * mode, fast mode, and compacting. Opened from the composer's + and the
 * conversation's settings button. Each choice shows what the computer last
 * confirmed, so a change appears once it has taken.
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
) {
    val state = conversation.state
    val catalog = conversation.catalog
    val settings = caps.can(Feature.ChatSettings)
    val commands = caps.can(Feature.SlashCommands)
    val controls = state.controls
    val context = LocalContext.current
    val close = { watch.settingsOpen = false }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) watch.attach(context, uri)
    }
    val canAttach = caps.can(Feature.ConversationDetails) && state.canAttachImage
    val canCompact = settings && controls?.compact == true
    val hasCommands = commands && (catalog.commands.isNotEmpty() || catalog.skills.isNotEmpty() || canCompact)

    ModalBottomSheet(onDismissRequest = close, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)) {
        Column(Modifier.verticalScroll(rememberScrollState()).navigationBarsPadding().padding(bottom = 16.dp)) {
            if (canAttach) {
                Action(Icons.Outlined.Image, "Photo", "Attach one to the next message", enabled = !watch.sending) {
                    close()
                    picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
                }
            }
            if (hasCommands) {
                Action(Icons.Outlined.Terminal, "Commands and skills", "Type / in the message to choose one") {
                    close()
                    if (!watch.text.startsWith('/')) watch.input = androidx.compose.ui.text.input.TextFieldValue("/", androidx.compose.ui.text.TextRange(1))
                    watch.focusField()
                }
            }
            if (canCompact) {
                // As on the desktop, compaction waits for the turn to end.
                Action(
                    Icons.Outlined.Compress, "Compact conversation",
                    if (state.busy) "Once this turn ends" else "Summarise the history to free context",
                    enabled = connected && !state.busy,
                ) {
                    close()
                    vm.compact(session)
                }
            }

            if (settings && catalog.models.isNotEmpty()) {
                Section("Model")
                Column(Modifier.selectableGroup()) {
                    catalog.models.forEach { model ->
                        val current = model.id == state.model
                        Choice(model.label, null, current, connected) {
                            // Without a level the provider returns to its default; keep the current one where the new model has it.
                            if (!current) vm.setModel(session, model.id, state.reasoning?.takeIf { it in model.reasoning })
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
                Section("Permissions")
                Column(Modifier.selectableGroup()) {
                    catalog.permissionModes.forEach { mode ->
                        val current = mode.id == state.permissionMode
                        Choice(mode.label, mode.description.ifEmpty { null }, current, connected) {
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
                Text(
                    "Update cagents on ${computer.ifBlank { "this computer" }} to change the model and permissions from here.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.fillMaxWidth().padding(16.dp),
                )
            }
            Spacer(Modifier.height(8.dp))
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
        modifier = Modifier.selectable(selected = false, enabled = enabled, role = Role.Button, onClick = onClick),
    )
}

@Composable
private fun Section(title: String) {
    HorizontalDivider(Modifier.padding(vertical = 8.dp))
    Text(
        title,
        style = MaterialTheme.typography.titleSmall,
        color = MaterialTheme.colorScheme.primary,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp).semantics { heading() },
    )
}

@Composable
private fun Choice(title: String, detail: String?, selected: Boolean, enabled: Boolean, onClick: () -> Unit) {
    ListItem(
        headlineContent = { Text(title) },
        supportingContent = detail?.let { { Text(it) } },
        leadingContent = { RadioButton(selected = selected, onClick = null, enabled = enabled) },
        modifier = Modifier.selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onClick),
    )
}

/** A reasoning level as the desktop names it: `xhigh` is "Extra high". */
internal fun reasoningLabel(level: String): String = when (level.lowercase()) {
    "xhigh" -> "Extra high"
    "minimal" -> "Minimal"
    else -> level.replaceFirstChar { it.uppercase() }
}
