package dev.cagents.mobile.android

import android.app.Activity
import android.content.ClipData
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.os.Process
import android.widget.Toast
import androidx.core.content.IntentCompat
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** What another app shared: words, and [files] by their content URIs. */
data class Shared(val text: String = "", val files: List<String> = emptyList()) {
    companion object {
        /** What was shared as [text] with a [subject], as a browser does a page's address and title; null when there is nothing. */
        fun of(subject: String?, text: String?, files: List<String>): Shared? {
            val words = text.orEmpty().trim()
            val about = subject.orEmpty().trim()
            val all = when {
                // With files alone, a subject is what the other app calls the sharing.
                words.isEmpty() -> about.takeIf { files.isEmpty() }.orEmpty()
                about.isEmpty() || about in words -> words
                else -> "$about\n$words"
            }
            return Shared(all, files).takeIf { all.isNotEmpty() || files.isNotEmpty() }
        }

        /**
         * Whether a file at a URI of [scheme] and [authority] may be read for
         * another app. Only what a provider hands out, and never one of this
         * app's own, named [own]: the other app could name a file here that
         * it can't read itself.
         */
        fun readable(scheme: String?, authority: String?, own: String): Boolean {
            // As Android reads it, the user whose provider it is may come first.
            val provider = authority?.substringAfterLast('@').orEmpty()
            return scheme == "content" && provider.isNotEmpty() && provider != own && !provider.startsWith("$own.")
        }
    }
}

/**
 * What other apps shared, until it is in a chat's message. It is [offered]
 * until the person says which chat it goes to, and then waits for that one,
 * on that computer, to show and [take] it. Nothing is sent by sharing it.
 */
class SharedIn {
    private data class Place(val computer: String, val session: String)

    private val _offered = MutableStateFlow<Shared?>(null)
    val offered: StateFlow<Shared?> = _offered.asStateFlow()

    private val waiting = MutableStateFlow<Map<Place, List<Shared>>>(emptyMap())

    /** Counts what was given to a chat, for one already showing to look for its own. */
    val given: StateFlow<Any> = waiting.asStateFlow()

    /** Another app shared [shared], in place of anything the person hasn't said where to put. */
    fun offer(shared: Shared) {
        _offered.value = shared
    }

    /** [shared] has a place, or the person wants none for it. */
    fun settled(shared: Shared) {
        _offered.compareAndSet(shared, null)
    }

    /** The person puts [shared] in the message to [session] on [computer], a computer ID. */
    fun give(shared: Shared, computer: String, session: String) {
        waiting.update { it + (Place(computer, session) to it[Place(computer, session)].orEmpty() + shared) }
        settled(shared)
    }

    private val _opened = MutableSharedFlow<String?>(extraBufferCapacity = 1)

    /**
     * What was shared shows somewhere now: the New chat sheet named, or a
     * chat where null. Any other New chat sheet gives way to it.
     */
    val opened: SharedFlow<String?> = _opened.asSharedFlow()

    fun opens(sheet: String?) {
        _opened.tryEmit(sheet)
    }

    /** What waits for [session] on [computer], once. */
    fun take(computer: String, session: String): List<Shared> {
        val place = Place(computer, session)
        val taken = waiting.value[place] ?: return emptyList()
        waiting.update { it - place }
        return taken
    }
}

/**
 * Where other apps share words and files to cagents. Any app can start it,
 * so it only hands over what it was given, for the person to say in the app,
 * past its lock, which chat it goes to; see [SharedIn]. Then it gets out of the way.
 */
class ShareActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Reopened from Recents, the intent is the old one; don't act on it again.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
            val shared = runCatching { read(intent) }.getOrNull()
            if (shared == null) Toast.makeText(this, "cagents can’t take what was shared.", Toast.LENGTH_LONG).show() else open(shared)
        }
        finish()
    }

    private fun read(intent: Intent): Shared? {
        val streams = when (intent.action) {
            Intent.ACTION_SEND -> listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            Intent.ACTION_SEND_MULTIPLE -> IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty().filterNotNull()
            else -> return null
        }
        val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)
            ?: intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT)?.filterNotNull()?.joinToString("\n")
        // Read as it will be when it is opened: one made another way may say
        // something else of itself than its words do.
        val files = streams.map { Uri.parse(it.toString()) }.filter { Shared.readable(it.scheme, it.authority, packageName) }
        return Shared.of(intent.getStringExtra(Intent.EXTRA_SUBJECT), text?.toString(), files.map(Uri::toString)).also {
            if (it != null && files.size < streams.size) {
                Toast.makeText(this, "cagents can’t read some of what was shared.", Toast.LENGTH_LONG).show()
            }
        }
    }

    private fun open(shared: Shared) {
        graph.sharedIn.offer(shared)
        val main = Intent(this, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        // Leave to read the files lasts as long as an activity that was given
        // it, which this one won't: it goes on to the app's. Only what this
        // one has: Android refuses to pass on any other.
        val held = shared.files.map(Uri::parse).filter {
            checkUriPermission(it, Process.myPid(), Process.myUid(), Intent.FLAG_GRANT_READ_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED
        }
        if (held.isNotEmpty()) {
            main.clipData = ClipData.newRawUri(null, held.first()).apply { held.drop(1).forEach { addItem(ClipData.Item(it)) } }
            main.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        startActivity(main)
    }
}
