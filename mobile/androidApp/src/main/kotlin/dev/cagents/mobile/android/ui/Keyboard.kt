package dev.cagents.mobile.android.ui

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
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
import androidx.compose.ui.platform.WindowInfo
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlin.time.Duration.Companion.seconds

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

/** The list row to focus once it shows again, after Esc closed what it opened. */
class ReturnFocus {
    /** The row's key: the session or channel place it opens. */
    var row: String? by mutableStateOf(null)

    /** The computer it is on, by its ID: another's row may have the same key. */
    var computer: String? = null
}

val LocalReturnFocus = staticCompositionLocalOf { ReturnFocus() }

/**
 * Focuses the field once [window], which it is in, has focus: one asked for
 * while a photo picker is still closing over it would show no keyboard.
 */
internal suspend fun FocusRequester.focusIn(window: WindowInfo) {
    snapshotFlow { window.isWindowFocused }.first { it }
    runCatching { requestFocus() }
}

/**
 * Focuses the row that opens [row] when Esc has just closed it, so a
 * keyboard user carries on from the item they had open. Place it before
 * the row's clickable, whose focus it requests. [computer] says whose row
 * it is in a list of several computers'.
 */
@Composable
internal fun returnFocusTo(row: String, computer: String? = null): Modifier {
    val returning = LocalReturnFocus.current
    if (returning.row != row || (computer != null && returning.computer != computer)) return Modifier
    val requester = remember { FocusRequester() }
    LaunchedEffect(requester) {
        runCatching { requester.requestFocus() }
        returning.row = null
    }
    return Modifier.focusRequester(requester)
}

/**
 * Forgets the row to focus when none took it soon after Esc, as when the
 * conversation's card is gone from the list: focus jumping to that row
 * later, when it next shows, would come from nowhere.
 */
@Composable
internal fun ForgetUnclaimedReturnFocus(returnFocus: ReturnFocus) {
    val row = returnFocus.row ?: return
    LaunchedEffect(row) {
        delay(RETURN_FOCUS_WINDOW)
        if (returnFocus.row == row) returnFocus.row = null
    }
}

/** How long after Esc a list row may take focus: a row that shows takes it within a frame or two. */
private val RETURN_FOCUS_WINDOW = 1.seconds

/**
 * Esc in a text field leaves the field, as it does on a desktop, rather
 * than closing the screen it is on: a second Esc does that.
 */
internal fun Modifier.escapeLeavesField(focus: FocusManager): Modifier = onKeyEvent { event ->
    if (event.key != Key.Escape) return@onKeyEvent false
    if (event.type == KeyEventType.KeyUp) focus.clearFocus()
    true
}
