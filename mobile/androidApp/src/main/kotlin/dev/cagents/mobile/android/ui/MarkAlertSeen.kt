package dev.cagents.mobile.android.ui

import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.snapshotFlow
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.flow.first

/** Observe the item in the viewport, including for lists that compose rows ahead of scrolling. */
@Composable
internal fun MarkAlertSeen(
    list: LazyListState,
    itemKey: String,
    alertKey: String?,
    changes: Int,
    onSeen: (String, Int) -> Unit,
    /** The content type of the list's sticky headers, which hide the rows they're pinned over. */
    stickyType: Any? = null,
) {
    if (alertKey == null) return
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val window = LocalWindowInfo.current
    LaunchedEffect(list, itemKey, alertKey, changes, lifecycle, window) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            fun visible(): Boolean {
                if (!window.isWindowFocused) return false
                val layout = list.layoutInfo
                // Bars that overlay the list pad it, and that padding scrolls with it.
                val start = layout.viewportStartOffset + layout.beforeContentPadding
                val top = layout.visibleItemsInfo
                    .filter { stickyType != null && it.contentType == stickyType && it.offset <= start }
                    .maxOfOrNull { it.offset + it.size }
                    ?.coerceAtLeast(start) ?: start
                val bottom = layout.viewportEndOffset - layout.afterContentPadding
                return layout.visibleItemsInfo.any { item ->
                    item.key == itemKey && item.offset >= top && item.offset + item.size <= bottom
                }
            }
            snapshotFlow(::visible).first { inViewport ->
                if (!inViewport) return@first false
                // Let the visible request draw before counting it.
                withFrameNanos { }
                visible()
            }
            onSeen(alertKey, changes)
        }
    }
}
