package dev.cagents.mobile.android.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.error
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp

/**
 * Where a message to an agent is written, the same in a new chat and in one
 * under way, as the desktop's composer is: one surface with what goes with
 * the message and its words, and beneath them, in one row, what [add]s to
 * it, the [model] it goes to, the microphone and [send]. The words take a
 * line until there are more. Where there is little room, as over the
 * keyboard of a phone on its side, they scroll and the row stays.
 */
@Composable
internal fun MessageBox(
    value: TextFieldValue,
    onValueChange: (TextFieldValue) -> Unit,
    placeholder: String,
    dictating: Dictating,
    focus: FocusRequester,
    add: @Composable () -> Unit,
    model: @Composable () -> Unit,
    send: @Composable () -> Unit,
    modifier: Modifier = Modifier,
    /** Shows the text but takes none, as while a kept draft is being read back. */
    readOnly: Boolean = false,
    enabled: Boolean = true,
    /** Why the words can't go as they are, which is said beside the box. */
    problem: String? = null,
    /** The photos and files going with it. */
    attachments: @Composable ColumnScope.() -> Unit = {},
) {
    val dictation = dictating.dictation
    val colors = MaterialTheme.colorScheme
    val density = LocalDensity.current
    val height = with(density) { LocalWindowInfo.current.containerSize.height.toDp() }
    val lines = when {
        height < SHORT_WINDOW -> 2
        density.fontScale > 1.3f -> 4
        else -> 6
    }
    Surface(
        color = colors.surfaceContainerHigh,
        contentColor = colors.onSurface,
        shape = RoundedCornerShape(28.dp),
        border = problem?.let { BorderStroke(1.dp, colors.error) },
        modifier = modifier.fillMaxWidth(),
    ) {
        Column(Modifier.padding(4.dp)) {
            Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
                attachments()
                if (dictation.on) DictationStrip(dictation)
                BasicTextField(
                    value = value,
                    onValueChange = {
                        dictation.edited(it)
                        onValueChange(it)
                    },
                    readOnly = readOnly,
                    enabled = enabled,
                    textStyle = MaterialTheme.typography.bodyLarge.copy(color = if (enabled) colors.onSurface else colors.onSurface.copy(alpha = 0.38f)),
                    cursorBrush = SolidColor(if (problem != null) colors.error else colors.primary),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                    maxLines = lines,
                    modifier = Modifier
                        .fillMaxWidth()
                        .focusRequester(focus)
                        .escapeLeavesField(LocalFocusManager.current)
                        .semantics { problem?.let { error(it) } },
                ) { field ->
                    Box(
                        Modifier.heightIn(min = 48.dp).padding(start = 14.dp, end = 14.dp, top = 12.dp, bottom = 4.dp),
                        propagateMinConstraints = true,
                    ) {
                        if (value.text.isEmpty()) {
                            Text(
                                placeholder,
                                style = MaterialTheme.typography.bodyLarge,
                                color = colors.onSurfaceVariant.copy(alpha = if (enabled) 1f else 0.38f),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        field()
                    }
                }
            }
            Row(verticalAlignment = Alignment.CenterVertically) {
                add()
                Box(Modifier.weight(1f)) { model() }
                if (dictation.available && !readOnly && enabled) MicButton(dictating)
                send()
            }
        }
    }
}

/** Shorter than this, as a phone on its side, a window has room for little above the keyboard. */
private val SHORT_WINDOW = 480.dp

/**
 * The one control for the model, which says whose it is by its [provider]'s
 * mark, and to a screen reader by the [agent]'s name where the model has none.
 * Without [onChoose] it only says so, as where the computer can't change it
 * from here.
 */
@Composable
internal fun ModelButton(provider: String?, label: String, enabled: Boolean = true, agent: String? = null, onChoose: (() -> Unit)?) {
    val color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = if (enabled) 1f else 0.38f)
    Row(
        Modifier
            .clip(RoundedCornerShape(24.dp))
            .then(if (onChoose == null) Modifier else Modifier.clickable(enabled = enabled, role = Role.DropdownList, onClick = onChoose))
            .heightIn(min = 48.dp)
            .padding(horizontal = 8.dp)
            .clearAndSetSemantics {
                val now = listOfNotNull(label, agent).joinToString(", ")
                contentDescription = if (onChoose == null) "Model: $now" else "Choose a model, now $now"
            },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (hasProviderMark(provider)) {
            ProviderMark(provider, 18.dp)
            Spacer(Modifier.width(6.dp))
        }
        Text(
            label,
            style = MaterialTheme.typography.labelLarge,
            color = color,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f, fill = false),
        )
        if (onChoose != null) Icon(Icons.Outlined.KeyboardArrowDown, null, Modifier.size(18.dp), tint = color)
    }
}
