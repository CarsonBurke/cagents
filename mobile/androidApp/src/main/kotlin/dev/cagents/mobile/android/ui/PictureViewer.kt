package dev.cagents.mobile.android.ui

import android.graphics.Bitmap
import androidx.compose.foundation.Image
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateCentroid
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.isSpecified
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChanged
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException

/** An answer's pictures at full size, one at a time: a swipe goes to the next, and two fingers or a double tap look closer. */
@Composable
internal fun PictureViewer(opened: OpenFigures, pictures: ChatPictures, onDismiss: () -> Unit) {
    // Those there is something to see of; the one tapped was.
    val figures = remember(opened) { opened.figures.filter { it.picture.unavailable == null } }
    val first = remember(opened) { figures.indexOf(opened.figures[opened.first]).coerceAtLeast(0) }
    val pager = rememberPagerState(initialPage = first) { figures.size }
    FullScreenDialog(onDismiss) {
        Surface(color = MaterialTheme.colorScheme.surface, modifier = Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize().safeDrawingPadding()) {
                Row(
                    Modifier.fillMaxWidth().padding(start = 4.dp, end = 16.dp, top = 4.dp, bottom = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    IconButton(onClick = onDismiss) { Icon(Icons.Outlined.Close, "Close") }
                    Text(
                        figures.getOrNull(pager.currentPage)?.caption.orEmpty().ifEmpty { "Picture" },
                        style = MaterialTheme.typography.titleMedium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    if (figures.size > 1) {
                        Text(
                            "${pager.currentPage + 1} of ${figures.size}",
                            style = MaterialTheme.typography.labelLarge,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                HorizontalPager(pager, Modifier.weight(1f).fillMaxWidth()) { page ->
                    WholePicture(opened.item, figures[page], pictures, showing = pager.settledPage == page)
                }
            }
        }
    }
}

@Composable
private fun WholePicture(item: String, figure: Figure, pictures: ChatPictures, showing: Boolean) {
    var bitmap by remember(item, figure) { mutableStateOf<Bitmap?>(null) }
    var failure by remember(item, figure) { mutableStateOf<String?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    LaunchedEffect(item, figure, attempt) {
        failure = null
        try {
            bitmap = pictures.loadWhole(item, figure.picture)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            failure = pictureFailure(e)
        }
    }
    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
        val ready = bitmap
        val failed = failure
        when {
            ready != null -> ZoomablePicture(ready, figure.caption.ifEmpty { "Picture" }, showing)
            failed != null -> Column(horizontalAlignment = Alignment.CenterHorizontally) {
                Text(failed, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(16.dp))
                TextButton(onClick = { attempt++ }) { Text("Try again") }
            }
            else -> CircularProgressIndicator()
        }
    }
}

/** [bitmap] whole on the screen until two fingers or a double tap look closer; then one finger moves it. */
@Composable
private fun ZoomablePicture(bitmap: Bitmap, description: String, showing: Boolean) {
    var zoom by remember(bitmap) { mutableStateOf(Zoom()) }
    // Whole again once swiped away.
    LaunchedEffect(showing) { if (!showing) zoom = Zoom() }
    Image(
        remember(bitmap) { bitmap.asImageBitmap() },
        description,
        Modifier
            .fillMaxSize()
            .clipToBounds()
            .pointerInput(bitmap) {
                detectTapGestures(onDoubleTap = { at ->
                    zoom = if (zoom.scale > 1f) {
                        Zoom()
                    } else {
                        zoom.moved(at.x - size.width / 2f, at.y - size.height / 2f, 0f, 0f, CLOSER, size.width, size.height)
                    }
                })
            }
            .pointerInput(bitmap) {
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false)
                    do {
                        val event = awaitPointerEvent()
                        // One finger on the whole picture is the swipe to the next, which the pager takes.
                        if (event.changes.count { it.pressed } > 1 || zoom.scale > 1f) {
                            val at = event.calculateCentroid(useCurrent = false)
                            if (at.isSpecified) {
                                val pan: Offset = event.calculatePan()
                                zoom = zoom.moved(
                                    at.x - size.width / 2f, at.y - size.height / 2f, pan.x, pan.y,
                                    event.calculateZoom(), size.width, size.height,
                                )
                            }
                            event.changes.forEach { if (it.positionChanged()) it.consume() }
                        }
                    } while (event.changes.any { it.pressed })
                }
            }
            .graphicsLayer {
                scaleX = zoom.scale
                scaleY = zoom.scale
                translationX = zoom.x
                translationY = zoom.y
            },
    )
}
