package dev.cagents.mobile.android.ui

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusManager
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onKeyEvent
import androidx.compose.ui.input.key.type

/**
 * Esc that nothing on screen took, which a hardware keyboard uses as Back:
 * on a tablet without a navigation bar, it is how the conversation beside
 * the list closes. The activity hands it here; [handler] says whether it
 * did anything.
 */
class EscapeKey {
    internal var handler: (() -> Boolean)? = null

    fun press(): Boolean = handler?.invoke() ?: false
}

/** The list row to focus once it shows again, after Esc closed its conversation. */
class ReturnFocus {
    var session: String? by mutableStateOf(null)
}

val LocalReturnFocus = staticCompositionLocalOf { ReturnFocus() }

/**
 * Focuses the row of [session] when Esc has just closed its conversation,
 * so a keyboard user carries on from the item they had open. Place it
 * before the row's clickable, whose focus it requests.
 */
@Composable
internal fun returnFocusTo(session: String): Modifier {
    val returning = LocalReturnFocus.current
    if (returning.session != session) return Modifier
    val requester = remember { FocusRequester() }
    LaunchedEffect(requester) {
        runCatching { requester.requestFocus() }
        returning.session = null
    }
    return Modifier.focusRequester(requester)
}

/**
 * Esc in a text field leaves the field, as it does on a desktop, rather
 * than closing the screen it is on: a second Esc does that.
 */
internal fun Modifier.escapeLeavesField(focus: FocusManager): Modifier = onKeyEvent { event ->
    if (event.key != Key.Escape) return@onKeyEvent false
    if (event.type == KeyEventType.KeyUp) focus.clearFocus()
    true
}
