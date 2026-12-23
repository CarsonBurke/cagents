package dev.cagents.mobile.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.gestures.animateScrollBy
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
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
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.paneTitle
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.cagents.mobile.client.TerminalView
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.TerminalScreen
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map

/**
 * A terminal agent's tab: its screen as the computer last sent it, followed
 * while this is the tab showing. What it printed above that screen opens in
 * place of it, as a copy that stays put until the person goes back to the
 * latest. The phone can't type into it.
 */
@Composable
internal fun TerminalPane(vm: MainViewModel, session: Session, following: Boolean) {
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
    val live = LocalLive.current
    val reading = viewModel(key = "terminal/${session.id}") {
        TerminalReading { above, read, refused -> vm.readTerminalHistory(session.id, above, read, refused) }
    }
    val reads = live && view?.followed == true
    LaunchedEffect(reading, reads) { if (reads) reading.followed() }
    BackHandler(enabled = following && reading.paused) { reading.latest() }
    val screen = view?.screen
    val ended = view?.ended
    Column(Modifier.fillMaxSize().navigationBarsPadding()) {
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
            ScreenNote(screen, reading.failure)
        }
    }
}

/** What the screen itself doesn't say: that it can't be typed into here, is cut short, or has been quiet for a while. Above that, any [failure] to read what is above it. */
@Composable
private fun ScreenNote(screen: TerminalScreen?, failure: String?) {
    val now = rememberNow()
    failure?.let { ReadingFailure(it, Modifier.padding(start = 16.dp, end = 16.dp, top = 12.dp)) }
    Text(
        listOfNotNull(
            if (screen?.clipped == true) "Read-only, and only part of the screen fits." else "Read-only.",
            screen?.lastOutputAt?.let { relativeAge(it, now) }?.let { if (it == "now") "Output just now." else "Last output $it ago." },
            "Answer it in its terminal on the computer.",
        ).joinToString(" "),
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = 12.dp),
    )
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
