package dev.cagents.mobile.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.gestures.animateScrollBy
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.DisableSelection
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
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
import androidx.compose.runtime.remember
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.paneTitle
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.TerminalView
import dev.cagents.mobile.client.allowTypingHint
import dev.cagents.mobile.client.typingHint
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.TerminalKey
import dev.cagents.mobile.protocol.TerminalPrompt
import dev.cagents.mobile.protocol.TerminalScreen
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map

/**
 * A terminal agent's tab: its screen as the computer last sent it, followed
 * while this is the tab showing. What it printed above that screen opens in
 * place of it, as a copy that stays put until the person goes back to the
 * latest. Beneath the live screen are the answers to what the agent asks, the
 * keys a phone's keyboard lacks, and a field to write in; on a computer that
 * doesn't let this phone type, what would.
 */
@Composable
internal fun TerminalPane(vm: MainViewModel, session: Session, computer: String, following: Boolean) {
    DisposableEffect(session.id, following) {
        if (following) vm.watchTerminal(session.id)
        onDispose { if (following) vm.unwatchTerminal(session.id) }
    }
    LaunchedEffect(session.id, following) { if (following) vm.sawSession(session.id) }
    val view: TerminalView? by remember(vm, session.id) {
        vm.remote.map { remote -> remote.terminal?.takeIf { it.session == session.id } }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(null)
    val keepsHistory by remember(vm) { vm.remote.map { it.supports(Feature.TerminalHistory) }.distinctUntilChanged() }
        .collectAsStateWithLifecycle(vm.remote.value.supports(Feature.TerminalHistory))
    val input by remember(vm) { vm.remote.map(TerminalAccess::of).distinctUntilChanged() }
        .collectAsStateWithLifecycle(TerminalAccess.of(vm.remote.value))
    val live = LocalLive.current
    val reading = viewModel(key = "terminal/${session.id}") {
        TerminalReading { above, read, refused -> vm.readTerminalHistory(session.id, above, read, refused) }
    }
    val reads = live && view?.followed == true
    LaunchedEffect(reading, reads) { if (reads) reading.followed() }
    BackHandler(enabled = following && reading.paused) { reading.latest() }
    val screen = view?.screen
    val ended = view?.ended
    Column(Modifier.fillMaxSize().imePadding().navigationBarsPadding()) {
        ended?.let { message ->
            Surface(
                color = MaterialTheme.colorScheme.secondaryContainer,
                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            ) {
                Row(Modifier.padding(start = 14.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(message, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f).padding(vertical = 8.dp))
                    if (!session.exited) TextButton(onClick = { vm.watchTerminal(session.id) }) { Text("Try again") }
                }
            }
        }
        Surface(
            color = MaterialTheme.colorScheme.surfaceContainer,
            contentColor = MaterialTheme.colorScheme.onSurface,
            modifier = Modifier.weight(1f).fillMaxWidth(),
        ) {
            when {
                screen != null || reading.paused -> TerminalText(
                    screen,
                    reading,
                    keepsHistory = keepsHistory,
                    reads = reads,
                    cutOff = when {
                        ended != null -> "The rest can't be read: the terminal is no longer followed."
                        !live -> "The rest can be read once the computer is back."
                        else -> null
                    },
                    modifier = Modifier.alpha(if (reading.paused || (live && ended == null)) 1f else 0.6f),
                )
                ended == null && live -> Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
            }
        }
        if (reading.paused) {
            Paused(reading.failure, asking = screen?.activity == Activity.Waiting && ended == null, onLatest = reading::latest)
        } else {
            ScreenNote(
                screen,
                readOnly = when (input) {
                    TerminalAccess.Unknown, TerminalAccess.Allowed -> null
                    TerminalAccess.Withheld -> allowTypingHint(computer)
                    TerminalAccess.Missing -> typingHint(computer)
                },
                reading.failure,
            )
            // Nothing can be typed into a terminal the agent has left.
            if (input == TerminalAccess.Allowed && ended == null && !session.exited) {
                val typing = viewModel(key = "typing/${session.id}") { TerminalTyping(vm, session.id) }
                LifecycleEventEffect(Lifecycle.Event.ON_STOP) { typing.keep() }
                TerminalInput(typing, screen, connected = live && following && screen != null)
            }
        }
    }
}

/** Whether this phone can type into the computer's terminals, and what stands in the way. */
internal enum class TerminalAccess {
    /** No computer has answered yet. */
    Unknown,
    Allowed,

    /** The person hasn't allowed this phone to. */
    Withheld,

    /** The computer's cagents is from before phones could. */
    Missing;

    companion object {
        fun of(remote: RemoteState): TerminalAccess = when {
            remote.supports(Feature.TerminalInput) -> Allowed
            remote.withholds(Feature.TerminalInput) -> Withheld
            remote.lacks(Feature.TerminalInput) -> Missing
            else -> Unknown
        }
    }
}

/** What the screen itself doesn't show: that it is [readOnly] and what would change that, cut short, or quiet for a while. Above that, any [failure] to read what is above it. */
@Composable
private fun ScreenNote(screen: TerminalScreen?, readOnly: String?, failure: String?) {
    val now = rememberNow()
    failure?.let { ReadingFailure(it, Modifier.padding(start = 16.dp, end = 16.dp, top = 12.dp)) }
    val note = listOfNotNull(
        "Read-only.".takeIf { readOnly != null },
        "Only part of the screen fits.".takeIf { screen?.clipped == true },
        screen?.lastOutputAt?.let { relativeAge(it, now) }?.takeIf { it != "now" }?.let { "Last output $it ago." },
        readOnly,
    ).joinToString(" ")
    if (note.isEmpty()) return
    Text(
        note,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = if (readOnly != null) 12.dp else 4.dp),
    )
}

/** What the person can type now: the answers the agent offers, the keys, and the field. */
@Composable
private fun TerminalInput(typing: TerminalTyping, screen: TerminalScreen?, connected: Boolean) {
    val focus = remember { FocusRequester() }
    // No screen has this number, so what is typed on one without answers nothing.
    val number = screen?.number ?: 0
    Column(Modifier.padding(bottom = 6.dp)) {
        screen?.prompt?.takeIf { it.choices.isNotEmpty() }?.let { prompt ->
            Choices(prompt, enabled = connected && typing.answered != prompt.id) { typing.choose(prompt.id, it) }
        }
        typing.refusal?.let {
            Text(
                it,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp).semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
        Keys(typing, number, connected) { runCatching { focus.requestFocus() } }
        Row(Modifier.padding(start = 12.dp, end = 8.dp), verticalAlignment = Alignment.Bottom) {
            val focusManager = LocalFocusManager.current
            TextField(
                value = typing.input,
                onValueChange = { typing.edit(number, it) },
                readOnly = !typing.restored,
                placeholder = {
                    Text(
                        when {
                            !connected -> "Waiting for the connection…"
                            typing.ctrl -> "Ctrl with the next key"
                            screen?.activity == Activity.Waiting -> "Type an answer"
                            else -> "Type in the terminal"
                        },
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                },
                maxLines = 4,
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
            FilledIconButton(
                onClick = { typing.send(number) },
                enabled = connected && typing.restored && !typing.sending && typing.input.text.isNotBlank(),
                modifier = Modifier.size(48.dp),
            ) { Icon(Icons.AutoMirrored.Outlined.Send, "Send and press Enter") }
        }
    }
}

/** The answers to the question on the screen above, as it numbers and words them. */
@Composable
private fun Choices(prompt: TerminalPrompt, enabled: Boolean, onChoose: (Int) -> Unit) {
    Column(
        Modifier
            .fillMaxWidth()
            // A long list leaves the question above it in view.
            .heightIn(max = 232.dp)
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 12.dp, vertical = 4.dp),
    ) {
        prompt.choices.forEach { choice ->
            FilledTonalButton(
                onClick = { onChoose(choice.number) },
                enabled = enabled,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(vertical = 3.dp),
            ) {
                Text("${choice.number}. ${choice.label}", Modifier.weight(1f))
            }
        }
    }
}

/** The keys a phone's keyboard lacks, most used first; Ctrl holds for the next key, typed or pressed. */
@Composable
private fun Keys(typing: TerminalTyping, screen: Long, enabled: Boolean, onCtrl: () -> Unit) {
    fun press(key: TerminalKey, ctrl: Boolean = false, shift: Boolean = false) = typing.press(screen, key, ctrl, shift)
    Row(
        Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(horizontal = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Key("Esc", "Escape", enabled) { press(TerminalKey.Named.Escape) }
        Key("↑", "Up", enabled) { press(TerminalKey.Named.Up) }
        Key("↓", "Down", enabled) { press(TerminalKey.Named.Down) }
        Key("⏎", "Enter", enabled) { press(TerminalKey.Named.Enter) }
        Key("Tab", "Tab", enabled) { press(TerminalKey.Named.Tab) }
        Key("⇧Tab", "Shift Tab", enabled) { press(TerminalKey.Named.Tab, shift = true) }
        Surface(
            checked = typing.ctrl,
            onCheckedChange = {
                typing.ctrl = it
                if (it) onCtrl()
            },
            enabled = enabled,
            shape = RoundedCornerShape(10.dp),
            color = if (typing.ctrl) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.surfaceContainerHigh,
            modifier = Modifier.semantics { contentDescription = "Control, held for the next key" },
        ) { KeyLabel("Ctrl", enabled) }
        Key("^C", "Control C", enabled) { press(TerminalKey.Character('c'), ctrl = true) }
        Key("←", "Left", enabled) { press(TerminalKey.Named.Left) }
        Key("→", "Right", enabled) { press(TerminalKey.Named.Right) }
        Key("⌫", "Backspace", enabled) { press(TerminalKey.Named.Backspace) }
        Key("PgUp", "Page up", enabled) { press(TerminalKey.Named.PageUp) }
        Key("PgDn", "Page down", enabled) { press(TerminalKey.Named.PageDown) }
    }
}

@Composable
private fun Key(label: String, spoken: String, enabled: Boolean, onPress: () -> Unit) {
    Surface(
        onClick = onPress,
        enabled = enabled,
        shape = RoundedCornerShape(10.dp),
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        modifier = Modifier.semantics { contentDescription = spoken },
    ) { KeyLabel(label, enabled) }
}

/** A key's face; what it is called comes from the key. */
@Composable
private fun KeyLabel(label: String, enabled: Boolean) {
    Box(Modifier.defaultMinSize(minWidth = 46.dp, minHeight = 40.dp).padding(horizontal = 10.dp).clearAndSetSemantics {}, Alignment.Center) {
        Text(label, style = MaterialTheme.typography.labelLarge, maxLines = 1, modifier = Modifier.alpha(if (enabled) 1f else 0.4f))
    }
}

/**
 * Beneath the terminal while an earlier part of it is read: that what shows
 * isn't the latest, why no more could be read, whether the agent is [asking]
 * something there, and the way back.
 */
@Composable
private fun Paused(failure: String?, asking: Boolean, onLatest: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().padding(start = 16.dp, end = 12.dp, top = 8.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            failure?.let { ReadingFailure(it) }
            if (asking || failure == null) {
                Text(
                    if (asking) "The agent waits for an answer." else "Reading earlier output.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = if (asking) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                )
            }
        }
        Spacer(Modifier.width(12.dp))
        FilledTonalButton(onClick = onLatest, modifier = Modifier.heightIn(min = 48.dp)) {
            Icon(Icons.Outlined.KeyboardArrowDown, contentDescription = null, modifier = Modifier.size(18.dp))
            Spacer(Modifier.width(6.dp))
            Text("Latest")
        }
    }
}

/**
 * A terminal's rows, newest at the bottom: its [screen] or, while the person
 * reads above it, the copy [reading] holds. They are set in a font small
 * enough for a whole row to fit the width, down to the smallest that still
 * reads, past which they scroll sideways. [keepsHistory] is whether the computer
 * can be asked for more, [reads] whether it can be now, and [cutOff] why it
 * can't, unless it soon will.
 */
@Composable
private fun TerminalText(screen: TerminalScreen?, reading: TerminalReading, keepsHistory: Boolean, reads: Boolean, cutOff: String?, modifier: Modifier = Modifier) {
    val measurer = rememberTextMeasurer()
    val base = remember { TextStyle(fontFamily = FontFamily.Monospace, fontSize = TERMINAL_LARGEST) }
    // How wide one cell is at the largest size, which the others scale from.
    val cell = remember(measurer) { measurer.measure("0".repeat(64), base).size.width / 64f }
    val sideways = rememberScrollState()
    // Scrolled to the bottom, where the newest rows are, from the start.
    val upwards = rememberScrollState()
    // And back there after reading above it, wherever that was gone up from.
    LaunchedEffect(reading.paused) { if (!reading.paused) upwards.scrollTo(0) }
    BoxWithConstraints(modifier.fillMaxSize().padding(horizontal = 8.dp, vertical = 8.dp)) {
        val columns = (reading.pages.firstOrNull()?.columns ?: screen?.columns ?: 1).coerceAtLeast(1)
        val fit = TERMINAL_LARGEST.value * constraints.maxWidth / (cell * columns)
        val size = fit.coerceIn(TERMINAL_SMALLEST.value, TERMINAL_LARGEST.value).sp
        val style = base.copy(fontSize = size, lineHeight = size * 1.25f)
        SelectionContainer {
            if (reading.paused) {
                val width = with(LocalDensity.current) { (cell * columns * size.value / TERMINAL_LARGEST.value).toDp() }
                EarlierRows(reading, reads, cutOff, style, from = upwards.value, Modifier.horizontalScroll(sideways).width(maxOf(width, maxWidth)))
            } else if (screen != null) {
                Column(Modifier.fillMaxSize().verticalScroll(upwards, reverseScrolling = true)) {
                    if (keepsHistory && screen.earlier) Earlier(reading, reads)
                    Text(screen.lines.joinToString("\n"), style = style, softWrap = false, modifier = Modifier.horizontalScroll(sideways))
                }
            }
        }
    }
}

/** Above the screen, the way to what was printed before it. */
@Composable
private fun Earlier(reading: TerminalReading, reads: Boolean) {
    DisableSelection {
        TextButton(onClick = reading::up, enabled = reads && !reading.loading, modifier = Modifier.heightIn(min = 48.dp)) {
            Text(if (reading.loading) "Reading earlier output…" else "Earlier output")
        }
    }
}

/**
 * The pages [reading] holds, and the next one up as its end comes into view.
 * They open [from] pixels above the newest row, where the screen they take
 * the place of was scrolled to, and go on up from there.
 */
@Composable
private fun EarlierRows(reading: TerminalReading, reads: Boolean, cutOff: String?, style: TextStyle, from: Int, modifier: Modifier = Modifier) {
    val left = remember { reading.place }
    // Its own each time the rows show: one kept through a rotation stays
    // tied to the screen that is gone, and no longer scrolls all the way.
    val state = remember { LazyListState(left?.block ?: 0, left?.offset ?: from) }
    DisposableEffect(state) {
        onDispose { if (reading.paused) reading.place = TerminalReading.Place(state.firstVisibleItemIndex, state.firstVisibleItemScrollOffset) }
    }
    LaunchedEffect(state) {
        if (left != null) return@LaunchedEffect
        val height = snapshotFlow { state.layoutInfo.viewportSize.height }.first { it > 0 }
        state.animateScrollBy(height * 0.6f)
    }
    // Reversed, so that a page put above leaves the rows on screen in place.
    LazyColumn(modifier.fillMaxHeight().semantics { paneTitle = "Earlier output" }, state, reverseLayout = true) {
        itemsIndexed(reading.blocks, key = { index, _ -> index }) { _, block ->
            Text(block, style = style, softWrap = false)
        }
        if (reading.more) {
            item(key = "top") {
                // Asked for again only by hand: it would fail again at once.
                val waits = reads && reading.failure == null
                LaunchedEffect(reading.pages.size, waits) { if (waits) reading.up() }
                when {
                    cutOff != null -> DisableSelection { Aside(cutOff) }
                    reading.failure != null -> DisableSelection {
                        TextButton(onClick = reading::up, enabled = reads, modifier = Modifier.heightIn(min = 48.dp)) { Text("Try again") }
                    }
                    else -> CircularProgressIndicator(
                        Modifier.padding(12.dp).size(24.dp).semantics { contentDescription = "Reading earlier output" },
                    )
                }
            }
        }
    }
}

@Composable
private fun Aside(text: String) = Text(
    text,
    style = MaterialTheme.typography.bodySmall,
    color = MaterialTheme.colorScheme.onSurfaceVariant,
    modifier = Modifier.padding(horizontal = 8.dp, vertical = 8.dp),
)

@Composable
private fun ReadingFailure(why: String, modifier: Modifier = Modifier) = Text(
    why,
    style = MaterialTheme.typography.bodySmall,
    color = MaterialTheme.colorScheme.error,
    modifier = modifier.semantics { liveRegion = LiveRegionMode.Polite },
)

/** The largest and smallest a terminal's text is set, to fit its width. */
private val TERMINAL_LARGEST = 12.sp
private val TERMINAL_SMALLEST = 8.sp
