package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch

/** What a page of [WorkPages] shows beside its item. */
internal class WorkPage(
    val place: WorkPlace,
    /** Whether it is the one that shows, rather than one passing by. */
    val shown: Boolean,
    /** Goes to the next one; null when it is the only one. */
    val onNext: (() -> Unit)?,
    /** Whether there is a next one. */
    val more: Boolean,
    /** Which it is, as "2 of 5"; null when it is the only one. */
    val position: String?,
)

/**
 * The work [places] one after another, a swipe or a tap apart, at [place]:
 * reading what several agents finished takes no way back to the list between
 * them. [onShown] is told where a swipe came to rest.
 */
@Composable
internal fun WorkPages(places: List<WorkPlace>, place: WorkPlace, onShown: (WorkPlace) -> Unit, page: @Composable (WorkPage) -> Unit) {
    // Another list is another set of pages, which starts at the one opened.
    key(places) {
        val pager = rememberPagerState(initialPage = places.indexOf(place).coerceAtLeast(0)) { places.size }
        val scope = rememberCoroutineScope()
        val told by rememberUpdatedState(onShown)
        LaunchedEffect(pager, place) {
            // Another one chosen in the list beside it: shown first, so the page left isn't told as swiped to.
            val asked = places.indexOf(place)
            if (asked >= 0 && asked != pager.settledPage) {
                try {
                    pager.scrollToPage(asked)
                } catch (e: CancellationException) {
                    // A finger on the pages decides where they go instead.
                    currentCoroutineContext().ensureActive()
                }
            }
            snapshotFlow { pager.settledPage }.collect { settled -> places.getOrNull(settled)?.let(told) }
        }
        HorizontalPager(pager, Modifier.fillMaxSize(), key = { index -> places[index].let { "${it.computer}/${it.item}" } }) { index ->
            page(
                WorkPage(
                    places[index],
                    shown = index == pager.settledPage,
                    onNext = if (places.size > 1) ({ scope.launch { pager.animateScrollToPage((index + 1).coerceAtMost(places.lastIndex)) } }) else null,
                    more = index < places.lastIndex,
                    position = if (places.size > 1) "${index + 1} of ${places.size}" else null,
                ),
            )
        }
    }
}
