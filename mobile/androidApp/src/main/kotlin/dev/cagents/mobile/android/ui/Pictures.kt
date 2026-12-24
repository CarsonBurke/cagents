package dev.cagents.mobile.android.ui

import android.graphics.Bitmap
import android.util.LruCache
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.positionInWindow
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.Picture
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext

/** A picture of one item of one chat on one computer, as its file was. */
private data class PictureKey(val computer: String, val session: String, val item: String, val picture: String, val version: String)

/** What the app keeps of the pictures its chats show, for every computer together, the least lately seen let go first. */
private object KeptPictures {
    /** As the computer sent them, so that a look at full size doesn't fetch them again. */
    val files = object : LruCache<PictureKey, ByteArray>(24 * 1024 * 1024) {
        override fun sizeOf(key: PictureKey, value: ByteArray): Int = value.size
    }

    /** Ready to draw in a chat, by how many pixels wide they show there. */
    val drawn = object : LruCache<Pair<PictureKey, Int>, Bitmap>(minOf(Runtime.getRuntime().maxMemory() / 8, 64L * 1024 * 1024).toInt()) {
        override fun sizeOf(key: Pair<PictureKey, Int>, value: Bitmap): Int = value.allocationByteCount
    }
}

/** Lets go of the pictures of [computer]'s chats, which left this phone. */
internal fun forgetPictures(computer: String) {
    KeptPictures.files.snapshot().keys.filter { it.computer == computer }.forEach(KeptPictures.files::remove)
    KeptPictures.drawn.snapshot().keys.filter { it.first.computer == computer }.forEach(KeptPictures.drawn::remove)
}

/** Pictures opened at full size: [figures] of one [item], the [first] in front. */
internal data class OpenFigures(val item: String, val figures: List<Figure>, val first: Int)

/** The pictures of one chat: how to load one, and what [open]s them at full size. */
@Stable
internal class ChatPictures(private val vm: MainViewModel, private val session: String, val open: (OpenFigures) -> Unit) {
    private fun key(item: String, picture: Picture) = PictureKey(vm.id, session, item, picture.id, picture.version)

    /** The picture as it was last drawn [width] pixels wide, if it is still held. */
    fun kept(item: String, picture: Picture, width: Int): Bitmap? = KeptPictures.drawn[key(item, picture) to width]

    /** The picture to draw [width] pixels wide in the chat. */
    suspend fun load(item: String, picture: Picture, width: Int): Bitmap =
        decode(item, picture, width).also { KeptPictures.drawn.put(key(item, picture) to width, it) }

    /** The picture as large as a screen can hold, which only the page showing it keeps. */
    suspend fun loadWhole(item: String, picture: Picture): Bitmap = decode(item, picture, Int.MAX_VALUE)

    private suspend fun decode(item: String, picture: Picture, width: Int): Bitmap {
        val key = key(item, picture)
        val bytes = KeptPictures.files[key] ?: fetch(item, picture).also { KeptPictures.files.put(key, it) }
        return withContext(Dispatchers.IO) { drawable(bytes, width) ?: throw UndrawablePicture() }
    }

    /** Waits for the computer while it is away, and starts over where a new connection ended the transfer. */
    private suspend fun fetch(item: String, picture: Picture): ByteArray {
        var refused = false
        while (true) {
            // Only a chat being followed is read, which it is again some time after the computer is back.
            val state = vm.remote.first { remote ->
                val chat = remote.conversations[session]
                chat != null && (chat.ended != null || (remote.live && chat.loaded && !chat.stale))
            }
            if (state.conversations[session]?.ended != null) throw UndrawablePicture()
            try {
                return transcriptImage(vm, Call.ReadDetail(session, item, DetailKind.Image, picture = picture.id))
            } catch (_: ConnectionLost) {
                delay(RETRY_MS)
            } catch (e: RequestFailed) {
                if (refused) throw e
                refused = true
                delay(RETRY_MS)
            }
        }
    }
}

/** The picture, or null when it can't be drawn, also for want of memory: one picture less is no reason to end the app. */
private fun drawable(bytes: ByteArray, width: Int): Bitmap? = try {
    pictureBitmap(bytes, width)
} catch (_: OutOfMemoryError) {
    null
}

private const val RETRY_MS = 1000L

/** There is no picture to draw, whatever the reason. */
private class UndrawablePicture : Exception()

/** Why a picture didn't load, for the person. */
internal fun pictureFailure(e: Exception): String =
    (e as? RequestFailed)?.message?.takeIf { it.isNotBlank() } ?: "Couldn’t load this picture."

/** The [pictures] of one [item], which its text may show. */
internal data class ItemPictures(val item: String, val pictures: List<Picture>, val chat: ChatPictures)

/** Every figure of the item being drawn, which a swipe goes through once one is open. */
internal data class ItemFigures(val item: String, val figures: List<Figure>, val chat: ChatPictures)

internal val LocalItemFigures = staticCompositionLocalOf<ItemFigures?> { null }

/** Pictures that belong together: two side by side while each stays large enough to judge, else one above the other. */
@Composable
internal fun FigureGroup(figures: List<Figure>, modifier: Modifier = Modifier) {
    val of = LocalItemFigures.current ?: return
    BoxWithConstraints(modifier.fillMaxWidth()) {
        val room = maxWidth.value
        if (besideEachOther(figures, room)) {
            Row(horizontalArrangement = Arrangement.spacedBy(FIGURE_GAP.dp)) {
                figures.forEach { FigureView(it, of, drawn(it.picture, (room - FIGURE_GAP) / 2), Modifier.weight(1f), captionLines = 1) }
            }
        } else {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                figures.forEach { FigureView(it, of, drawn(it.picture, room), captionLines = 2) }
            }
        }
    }
}

/** A picture under its caption, or in few words why it isn't there. */
@Composable
private fun FigureView(figure: Figure, of: ItemFigures, drawn: Drawn, modifier: Modifier = Modifier, captionLines: Int) {
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    Column(modifier) {
        if (figure.caption.isNotEmpty()) {
            Text(
                figure.caption,
                style = MaterialTheme.typography.labelLarge,
                color = quiet,
                maxLines = captionLines,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.padding(bottom = 4.dp),
            )
        }
        val missing = figure.picture.unavailable
        if (missing != null) {
            Text(missing, style = MaterialTheme.typography.bodySmall, color = quiet)
        } else {
            PictureView(figure, of, drawn)
            if (figure.picture.changed) {
                Text(
                    "Changed after this message",
                    style = MaterialTheme.typography.labelSmall,
                    color = quiet,
                    modifier = Modifier.padding(top = 4.dp),
                )
            }
        }
    }
}

/**
 * One picture in the place held for it, so nothing moves as it arrives. It
 * loads once it comes near the screen, and a tap opens it at full size.
 */
@Composable
internal fun PictureView(figure: Figure, of: ItemFigures, drawn: Drawn, modifier: Modifier = Modifier) {
    val picture = figure.picture
    val width = pixels(drawn.width, LocalDensity.current.density)
    var bitmap by remember(of.chat, of.item, picture, width) { mutableStateOf(of.chat.kept(of.item, picture, width)) }
    var failure by remember(of.chat, of.item, picture) { mutableStateOf<String?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    // Unknown until it is placed; far away again, only the cache keeps it.
    var near by remember { mutableStateOf<Boolean?>(null) }
    val screen = LocalWindowInfo.current.containerSize.height
    LaunchedEffect(of.chat, of.item, picture, width, attempt, near) {
        if (near == false) bitmap = null
        if (near != true || bitmap != null) return@LaunchedEffect
        failure = null
        try {
            bitmap = of.chat.kept(of.item, picture, width) ?: of.chat.load(of.item, picture, width)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            failure = pictureFailure(e)
        }
    }
    val shape = RoundedCornerShape(8.dp)
    Box(
        modifier
            .size(drawn.width.dp, drawn.height.dp)
            .onGloballyPositioned { place ->
                val top = place.positionInWindow().y
                near = top < 2f * screen && top + place.size.height > -screen
            }
            .clip(shape)
            .background(MaterialTheme.colorScheme.surfaceContainerHigh)
            .border(1.dp, MaterialTheme.colorScheme.outlineVariant, shape)
            .semantics { if (bitmap == null) contentDescription = figure.caption.ifEmpty { "Picture" } }
            .clickable(onClickLabel = if (failure == null) "Show at full size" else "Try again") {
                if (failure == null) {
                    of.chat.open(OpenFigures(of.item, of.figures, of.figures.indexOfFirst { it === figure }.coerceAtLeast(0)))
                } else {
                    attempt++
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        val ready = bitmap
        val failed = failure
        when {
            ready != null -> Image(
                remember(ready) { ready.asImageBitmap() },
                figure.caption.ifEmpty { "Picture" },
                Modifier.fillMaxSize(),
                alignment = if (drawn.cropped) Alignment.TopCenter else Alignment.Center,
                contentScale = if (drawn.cropped) ContentScale.Crop else ContentScale.Fit,
            )
            failed != null -> Text(
                if (failed.endsWith("ry again.")) failed else "$failed Tap to try again.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(12.dp),
            )
            else -> CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp)
        }
    }
}

/** The one picture an image [item] is, in [room] of width; [caption] says what it is. */
@Composable
internal fun OwnPicture(of: ItemPictures, caption: String, room: Float, tallest: Float, modifier: Modifier = Modifier) {
    val picture = of.pictures.firstOrNull() ?: return
    val figure = remember(picture, caption) { Figure(caption, picture) }
    val missing = picture.unavailable
    if (missing != null) {
        Text(missing, modifier, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    } else {
        PictureView(figure, remember(of, figure) { ItemFigures(of.item, listOf(figure), of.chat) }, drawn(picture, room, tallest), modifier)
    }
}
