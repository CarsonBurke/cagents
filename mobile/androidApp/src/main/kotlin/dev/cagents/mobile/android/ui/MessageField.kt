package dev.cagents.mobile.android.ui

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Mic
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Mic
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.scale
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect

// Speaking into a field, and the field for words that aren't a message to a
// running chat or a new one, which have [MessageBox].

/** Speaking into a field: its [dictation], and asking for the microphone it needs. */
@Stable
internal class Dictating(val dictation: Dictation, private val ask: () -> Unit) {
    fun start() = ask()

    /** Lets the microphone go, keeping what was heard so far. */
    fun stop() = dictation.stop()
}

/**
 * Speaking into the field [field] reads and [onField] writes, for as long as
 * it shows with the same [owner]. The microphone is let go when it leaves
 * the screen.
 */
@Composable
internal fun rememberDictating(owner: Any, field: () -> TextFieldValue, onField: (TextFieldValue) -> Unit): Dictating {
    val context = LocalContext.current
    val latestField by rememberUpdatedState(field)
    val latestOnField by rememberUpdatedState(onField)
    val dictation = remember(owner) { Dictation(context.applicationContext, { latestField() }) { latestOnField(it) } }
    DisposableEffect(dictation) { onDispose { dictation.stop() } }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { dictation.stop() }
    val askForMic = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) {
            dictation.start()
        } else {
            // Android asks again only while it would show why; after that, only Settings can allow it.
            val asksAgain = context.findActivity()?.shouldShowRequestPermissionRationale(Manifest.permission.RECORD_AUDIO) == true
            dictation.tell(if (asksAgain) "Dictation needs the microphone." else "Dictation needs the microphone. Allow it in the app’s settings.")
        }
    }
    return remember(dictation, askForMic) {
        Dictating(dictation) {
            if (context.mayListen()) dictation.start() else askForMic.launch(Manifest.permission.RECORD_AUDIO)
        }
    }
}

/** Above the field: why dictating stopped or couldn't start, and how it is listening while it does. */
@Composable
internal fun DictationStatus(dictating: Dictating) {
    DictationNote(dictating)
    if (dictating.dictation.on) DictationStrip(dictating.dictation)
}

/** Why dictating stopped or couldn't start. */
@Composable
internal fun DictationNote(dictating: Dictating) {
    val context = LocalContext.current
    val dictation = dictating.dictation
    dictation.note?.let { note ->
        Note(
            note,
            action = "Settings".takeIf { !context.mayListen() },
            onAction = { context.openAppSettings() },
            onDismiss = { dictation.tell(null) },
        )
    }
}

/** A rounded field for a few words, with the microphone that dictates into it. */
@Composable
internal fun MessageField(
    value: TextFieldValue,
    onValueChange: (TextFieldValue) -> Unit,
    placeholder: String,
    dictating: Dictating,
    modifier: Modifier = Modifier,
    /** Shows the text but takes none, as while a kept draft is being read back. */
    readOnly: Boolean = false,
    enabled: Boolean = true,
    isError: Boolean = false,
    minLines: Int = 1,
    keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
) {
    val dictation = dictating.dictation
    val container = MaterialTheme.colorScheme.surfaceContainerHighest
    TextField(
        value = value,
        onValueChange = {
            dictation.edited(it)
            onValueChange(it)
        },
        readOnly = readOnly,
        enabled = enabled,
        isError = isError,
        placeholder = { Text(placeholder, maxLines = 1, overflow = TextOverflow.Ellipsis) },
        trailingIcon = if (dictation.available && !readOnly && enabled) ({ MicButton(dictating) }) else null,
        keyboardOptions = keyboardOptions,
        minLines = minLines,
        maxLines = maxOf(6, minLines),
        shape = RoundedCornerShape(24.dp),
        colors = TextFieldDefaults.colors(
            focusedContainerColor = container,
            unfocusedContainerColor = container,
            disabledContainerColor = container,
            errorContainerColor = container,
            focusedIndicatorColor = Color.Transparent,
            unfocusedIndicatorColor = Color.Transparent,
            disabledIndicatorColor = Color.Transparent,
            errorIndicatorColor = Color.Transparent,
        ),
        modifier = modifier.heightIn(min = 48.dp).escapeLeavesField(LocalFocusManager.current),
    )
}

/** The microphone in the field: Dictate, or, while listening, Stop dictating. */
@Composable
internal fun MicButton(dictating: Dictating) {
    val dictation = dictating.dictation
    if (dictation.on) {
        IconButton(
            onClick = dictation::finish,
            colors = IconButtonDefaults.iconButtonColors(
                containerColor = MaterialTheme.colorScheme.primaryContainer,
                contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
            ),
        ) { Icon(Icons.Filled.Mic, "Stop dictating") }
    } else {
        IconButton(onClick = dictating::start) { Icon(Icons.Outlined.Mic, "Dictate") }
    }
}

/** While dictating, as the desktop's strip above the draft: how it is listening, and Discard and Done. */
@Composable
internal fun DictationStrip(dictation: Dictation) {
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
internal fun Hint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(start = 16.dp, bottom = 8.dp),
    )
}

/** Why something the person asked for didn't happen, until they dismiss it or try again. */
@Composable
internal fun Note(text: String, error: Boolean = false, action: String? = null, onAction: () -> Unit = {}, onDismiss: (() -> Unit)? = null) {
    Row(Modifier.fillMaxWidth().padding(start = 16.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(
            text,
            style = MaterialTheme.typography.bodySmall,
            color = if (error) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f),
        )
        action?.let { TextButton(onClick = onAction) { Text(it) } }
        onDismiss?.let { IconButton(onClick = it) { Icon(Icons.Outlined.Close, "Dismiss", Modifier.size(18.dp)) } }
    }
}

private fun Context.mayListen(): Boolean =
    ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

private fun Context.openAppSettings() {
    runCatching {
        startActivity(
            Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", packageName, null))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }
}
