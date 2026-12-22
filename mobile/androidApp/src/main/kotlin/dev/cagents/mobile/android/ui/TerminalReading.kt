package dev.cagents.mobile.android.ui

import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import dev.cagents.mobile.protocol.TerminalHistory

/**
 * What the person reads of one terminal above its screen: a copy that stays
 * put while the agent prints more, until they go back to the latest. [read]
 * asks the computer for a page, as [MainViewModel.readTerminalHistory] does.
 */
internal class TerminalReading(
    private val read: (above: String?, read: (TerminalHistory) -> Unit, refused: (String, gone: Boolean) -> Unit) -> Unit,
) : ViewModel() {
    /** The pages read, newest first; empty while the screen is followed instead. */
    var pages by mutableStateOf(emptyList<TerminalHistory>())
        private set
    val paused get() = pages.isNotEmpty()

    /** The rows of [pages], newest first, by the few a screen reader reads out at once. */
    val blocks: List<String> by derivedStateOf { pages.flatMap(::blocksOf) }

    /** Whether there is more above what was read, as far as is known. */
    val more get() = !gone && pages.lastOrNull()?.above != null

    /** Whether the terminal no longer has what was above. */
    private var gone by mutableStateOf(false)

    var loading by mutableStateOf(false)
        private set

    /** Why the last page couldn't be read; while there is [more], asking for it again may work. */
    var failure by mutableStateOf<String?>(null)
        private set

    /** Where the rows are scrolled to, kept here through a rotation and another tab; null until they first show. */
    var list: LazyListState? = null

    /** Which reading an answer is for: going to the latest leaves those still on their way behind. */
    private var reading = 0

    /** Reads the screen and what is above it or, once that is there, the page above the last. */
    fun up() {
        if (loading || (paused && !more)) return
        loading = true
        failure = null
        val asked = reading
        read(
            pages.lastOrNull()?.above,
            { page ->
                if (asked == reading) {
                    loading = false
                    pages = pages + page
                }
            },
            { why, gone ->
                if (asked == reading) {
                    loading = false
                    failure = why
                    this.gone = gone
                }
            },
        )
    }

    /** The terminal is followed, perhaps again: what failed for want of that can be read. */
    fun followed() {
        if (!gone) failure = null
    }

    /** Back to following the screen. */
    fun latest() {
        reading++
        loading = false
        failure = null
        gone = false
        list = null
        pages = emptyList()
    }
}

private const val BLOCK_ROWS = 20

private fun blocksOf(page: TerminalHistory): List<String> =
    page.lines.asReversed().chunked(BLOCK_ROWS) { it.asReversed().joinToString("\n") }
