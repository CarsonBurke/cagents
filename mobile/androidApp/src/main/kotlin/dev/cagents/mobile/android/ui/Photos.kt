package dev.cagents.mobile.android.ui

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.MAX_UPLOAD_IMAGES
import java.io.File
import java.util.Base64
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * The photos going with a message being written, in a conversation or a new
 * chat. Those added wait for [restored], once the draft kept before is back.
 */
@Stable
internal class MessagePhotos(private val scope: CoroutineScope, private val restored: () -> Boolean) {
    /** In the order they were added. */
    var images by mutableStateOf<List<ImageAttachment>>(emptyList())
        private set

    /** How many are being made ready to send. */
    var preparing by mutableIntStateOf(0)
        private set

    /** Why the last one couldn't be added. */
    var problem by mutableStateOf<String?>(null)
        private set

    /** Whether a message of at most [limit] takes no more. Where one fits, a new one takes its place. */
    fun full(limit: Int): Boolean = limit > 1 && images.size + preparing >= limit

    /** The kept draft's, unless one is here already. */
    fun restore(kept: List<ImageAttachment>) {
        if (images.isEmpty()) images = kept
    }

    /**
     * Adds the photos at [uris], each scaled and encoded to send, in order,
     * as many as fit in one message of at most [limit]. Where only one fits,
     * a new one takes the place of the one there. [done] runs for each once
     * it has been read, as to delete a photo the camera wrote.
     */
    fun attach(context: Context, uris: List<Uri>, limit: Int, done: (Uri) -> Unit = {}) {
        if (uris.isEmpty()) return
        val app = context.applicationContext
        problem = null
        // Held as being made ready until the kept draft is back, which a photo
        // from a camera that outlived the app can arrive before.
        preparing += uris.size
        scope.launch {
            snapshotFlow { restored() }.first { it }
            val replacing = limit == 1
            val room = if (replacing) 1 else (limit - images.size - (preparing - uris.size)).coerceAtLeast(0)
            val taken = uris.take(room)
            preparing -= uris.size - taken.size
            uris.drop(room).forEach(done)
            if (taken.size < uris.size) problem = photoLimitNote(limit)
            // One at a time: each decodes a photo of up to 24 MB.
            for (uri in taken) {
                try {
                    val image = prepareImage(app, uri)
                    images = if (replacing) listOf(image) else images + image
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    problem = "Couldn’t prepare this image. Try a smaller photo."
                } finally {
                    preparing--
                    done(uri)
                }
            }
        }
    }

    /** Takes [image] off the message. */
    fun remove(image: ImageAttachment) {
        images = images.filterNot { it === image }
        problem = null
    }

    /** Lets go of those [sent]; any added meanwhile stay for the next message. */
    fun sent(sent: List<ImageAttachment>) {
        images = images.filterNot { image -> sent.any { it === image } }
    }

    fun clear() {
        images = emptyList()
    }

    /** Says why one couldn't be added; null once that is read. */
    fun tell(why: String?) {
        problem = why
    }
}

/** Why a photo was left out: only [limit] go with one message. */
internal fun photoLimitNote(limit: Int): String =
    if (limit == 1) "One photo goes with a message here." else "Up to $limit photos go with one message."

/**
 * Where a message's photos come from: the camera, or the photos on the
 * phone, several at once where the message can take them. They live with the
 * screen rather than the sheet that offers them, so their answer outlasts it.
 */
@Stable
internal class PhotoSources(val takePhoto: () -> Unit, val choosePhotos: () -> Unit)

/** The [PhotoSources] of [photos], adding to a message of at most [limit] photos; [tell] says why one can't. */
@Composable
internal fun rememberPhotoSources(photos: MessagePhotos, limit: Int, tell: (String) -> Unit): PhotoSources {
    val context = LocalContext.current
    val latestLimit by rememberUpdatedState(limit)
    // Where the camera writes the photo it takes, kept across the app being ended while it is open.
    var shot by rememberSaveable { mutableStateOf<String?>(null) }
    val camera = rememberLauncherForActivityResult(ActivityResultContracts.TakePicture()) { taken ->
        val path = shot ?: return@rememberLauncherForActivityResult
        shot = null
        val file = File(path)
        if (taken && file.length() > 0) {
            photos.attach(context, listOf(cameraUri(context, file)), latestLimit) { file.delete() }
        } else {
            file.delete()
        }
    }
    fun openCamera() {
        val file = cameraFile(context)
        shot = file.path
        runCatching { camera.launch(cameraUri(context, file)) }.onFailure {
            shot = null
            file.delete()
            tell("This phone has no camera app to take a photo with.")
        }
    }
    // The app holds the camera permission for scanning pairing codes, so
    // Android has the camera app ask for it too.
    val cameraAllowed = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        when {
            granted -> openCamera()
            // Android asks again only while it would show why; after that, only Settings can allow it.
            context.findActivity()?.shouldShowRequestPermissionRationale(Manifest.permission.CAMERA) == true ->
                tell("Taking a photo needs the camera.")
            else -> tell("Taking a photo needs the camera. Allow it in the app’s settings.")
        }
    }
    val one = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) photos.attach(context, listOf(uri), latestLimit)
    }
    val pickUpTo = remember { PickUpTo() }
    val several = rememberLauncherForActivityResult(pickUpTo) { uris ->
        photos.attach(context, uris, latestLimit)
    }
    return remember(photos) {
        PhotoSources(
            takePhoto = {
                if (ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                    openCamera()
                } else {
                    cameraAllowed.launch(Manifest.permission.CAMERA)
                }
            },
            choosePhotos = {
                val request = PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly)
                // Where only one goes, a new one takes the place of the one there.
                val room = if (latestLimit == 1) 1 else latestLimit - photos.images.size - photos.preparing
                when {
                    room <= 0 -> tell(photoLimitNote(latestLimit))
                    room == 1 -> one.launch(request)
                    else -> {
                        pickUpTo.max = room
                        several.launch(request)
                    }
                }
            },
        )
    }
}

/**
 * The photo picker for several photos, offering only as many as there is
 * room for in the message, rather than the most one can take, so none
 * chosen is left out afterwards.
 */
private class PickUpTo : ActivityResultContracts.PickMultipleVisualMedia(MAX_UPLOAD_IMAGES) {
    var max = MAX_UPLOAD_IMAGES

    override fun createIntent(context: Context, input: PickVisualMediaRequest): Intent =
        super.createIntent(context, input).apply {
            // The system picker's key, and the one Google Play's backport of it reads.
            for (key in listOf("android.provider.extra.PICK_IMAGES_MAX", "androidx.activity.result.contract.extra.PICK_IMAGES_MAX")) {
                if (hasExtra(key)) putExtra(key, max)
            }
        }
}

/** A new file in the app's cache for the camera to write a photo to; it goes once the photo is read. */
private fun cameraFile(context: Context): File {
    val dir = File(context.cacheDir, CAMERA_DIR).apply { mkdirs() }
    // Left by a photo whose screen went before it was read.
    dir.listFiles()?.filter { System.currentTimeMillis() - it.lastModified() > 24 * 60 * 60 * 1000L }?.forEach(File::delete)
    return File.createTempFile("photo-", ".jpg", dir)
}

private fun cameraUri(context: Context, file: File): Uri =
    FileProvider.getUriForFile(context, context.packageName + ".photos", file)

private const val CAMERA_DIR = "camera"

/**
 * The photos going with the next message, as thumbnails that can each be
 * taken off, and one placeholder for each still being made ready.
 */
@Composable
internal fun PhotoStrip(images: List<ImageAttachment>, preparing: Int, removable: Boolean, onRemove: (ImageAttachment) -> Unit) {
    LazyRow(
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        contentPadding = PaddingValues(horizontal = 4.dp),
        modifier = Modifier.padding(bottom = 8.dp),
    ) {
        items(images) { image ->
            Box(Modifier.size(THUMBNAIL + 8.dp)) {
                Thumbnail(image, Modifier.align(Alignment.BottomStart))
                if (removable) {
                    // A small mark on the corner, with the touch target the full size.
                    IconButton(onClick = { onRemove(image) }, modifier = Modifier.align(Alignment.TopEnd).padding(0.dp).size(32.dp)) {
                        Surface(shape = CircleShape, color = MaterialTheme.colorScheme.inverseSurface, contentColor = MaterialTheme.colorScheme.inverseOnSurface) {
                            Icon(Icons.Outlined.Close, "Remove ${image.name}", Modifier.padding(2.dp).size(14.dp))
                        }
                    }
                }
            }
        }
        items(preparing) {
            Box(Modifier.size(THUMBNAIL + 8.dp)) {
                Box(
                    Modifier.align(Alignment.BottomStart).size(THUMBNAIL).clip(RoundedCornerShape(12.dp))
                        .background(MaterialTheme.colorScheme.surfaceContainerHighest),
                    contentAlignment = Alignment.Center,
                ) { CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp) }
            }
        }
    }
}

private val THUMBNAIL = 64.dp

@Composable
private fun Thumbnail(image: ImageAttachment, modifier: Modifier) {
    val edge = with(LocalDensity.current) { THUMBNAIL.roundToPx() }
    // Decoded small and off the main thread: a photo is up to a few megabytes of base64.
    val bitmap by produceState<ImageBitmap?>(null, image) {
        value = withContext(Dispatchers.Default) { thumbnailOf(image, edge) }
    }
    Box(
        modifier.size(THUMBNAIL).clip(RoundedCornerShape(12.dp)).background(MaterialTheme.colorScheme.surfaceContainerHighest),
        contentAlignment = Alignment.Center,
    ) {
        val shown = bitmap
        if (shown != null) {
            Image(shown, "Photo to send: ${image.name}", contentScale = ContentScale.Crop, modifier = Modifier.fillMaxSize())
        } else {
            Icon(Icons.Outlined.Image, image.name, tint = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

private fun thumbnailOf(image: ImageAttachment, edge: Int): ImageBitmap? = runCatching {
    val bytes = Base64.getDecoder().decode(image.pngBase64)
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    var sample = 1
    while (minOf(bounds.outWidth, bounds.outHeight) / (sample * 2) >= edge) sample *= 2
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, BitmapFactory.Options().apply { inSampleSize = sample })?.asImageBitmap()
}.getOrNull()
