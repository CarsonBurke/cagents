package dev.cagents.mobile.android.ui

import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.speech.RecognitionListener
import android.speech.RecognizerIntent
import android.speech.SpeechRecognizer
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue

/**
 * Where dictated words go: in place of what was selected when dictation
 * began, between [before] and [after], spaced from them as typed words would
 * be, with the caret after the last word heard.
 */
internal data class DictationSplice(val before: String, val after: String) {
    /** The field with [heard] in its place. */
    fun with(heard: String): TextFieldValue {
        val words = heard.trim()
        if (words.isEmpty()) return TextFieldValue(before + after, TextRange(before.length))
        // A space after a word or punctuation, not after an opening bracket or quote;
        // before a following word, not before punctuation.
        val lead = if (before.isNotEmpty() && !before.last().isWhitespace() && before.last() !in "([{\"'“‘") " " else ""
        val trail = if (after.isNotEmpty() && after.first().isLetterOrDigit()) " " else ""
        val upToCaret = before + lead + words
        return TextFieldValue(upToCaret + trail + after, TextRange(upToCaret.length))
    }

    companion object {
        fun at(field: TextFieldValue): DictationSplice =
            DictationSplice(field.text.substring(0, field.selection.min), field.text.substring(field.selection.max))
    }
}

/** The words heard so far: what each finished utterance said, then what the current one says so far. */
internal fun heardSoFar(finished: List<String>, partial: String): String =
    (finished + partial).map { it.trim() }.filter { it.isNotEmpty() }.joinToString(" ")

/**
 * What a recognizer's error says to the person, or null for one that only
 * means it heard no words, after which it listens again.
 */
internal fun dictationError(code: Int): String? = when (code) {
    SpeechRecognizer.ERROR_NO_MATCH, SpeechRecognizer.ERROR_SPEECH_TIMEOUT -> null
    SpeechRecognizer.ERROR_INSUFFICIENT_PERMISSIONS -> "Dictation needs the microphone. Allow it in the app’s settings."
    SpeechRecognizer.ERROR_AUDIO -> "The microphone couldn’t be opened."
    SpeechRecognizer.ERROR_NETWORK, SpeechRecognizer.ERROR_NETWORK_TIMEOUT, SpeechRecognizer.ERROR_SERVER ->
        "Speech recognition needs a connection on this phone."
    SpeechRecognizer.ERROR_LANGUAGE_NOT_SUPPORTED, SpeechRecognizer.ERROR_LANGUAGE_UNAVAILABLE ->
        "Speech recognition isn’t available in this phone’s language yet."
    SpeechRecognizer.ERROR_RECOGNIZER_BUSY -> "Another app is using speech recognition."
    else -> "Dictation stopped. Try again."
}

/**
 * How long it listens without hearing a word before it lets the microphone
 * go. The desktop listens until Done; a phone left listening in a pocket
 * would hold its microphone, so a long quiet ends it here.
 */
private const val QUIET_BEFORE_STOPPING_MS = 120_000L

/** How long to wait for the last words after Done before stopping without them. */
private const val FINISHING_MS = 3_000L

/** A recognizer asked to listen again too soon after the last utterance may say it is busy; it gets this long, this many times. */
private const val RETRY_MS = 300L
private const val RETRIES = 3

/**
 * Speaking a message into the composer through the phone's speech
 * recognition, on the phone itself where it can. As on the desktop, the
 * words go in at the caret as they are heard, it listens through pauses
 * until the person is done, typing stops it, and Discard takes back what it
 * wrote. [field] and [write] are the composer's field.
 */
@Stable
internal class Dictation(
    private val context: Context,
    private val field: () -> TextFieldValue,
    private val write: (TextFieldValue) -> Unit,
) {
    enum class Phase { Off, Opening, Listening, Finishing }

    var phase by mutableStateOf(Phase.Off)
        private set

    /** How loud the microphone hears the person, from 0 to 1, for the level it shows. */
    var level by mutableFloatStateOf(0f)
        private set

    /** Why it stopped, when that wasn't the person's choice. */
    var note by mutableStateOf<String?>(null)
        private set

    /** Whether the phone can turn speech into text at all. */
    val available: Boolean = onDevice(context) || SpeechRecognizer.isRecognitionAvailable(context)

    private val main = Handler(Looper.getMainLooper())
    private var recognizer: SpeechRecognizer? = null
    private var local = false
    private var splice: DictationSplice? = null
    private var original: TextFieldValue? = null
    private var written: TextFieldValue? = null
    private val finished = mutableListOf<String>()
    private var partial = ""
    private var heardAt = 0L
    private var retries = 0

    val on: Boolean get() = phase != Phase.Off

    /** Starts listening, with the microphone already allowed. */
    fun start() {
        if (on || !available) return
        note = null
        val now = field()
        original = now
        splice = DictationSplice.at(now)
        written = now
        finished.clear()
        partial = ""
        heardAt = SystemClock.elapsedRealtime()
        retries = 0
        phase = Phase.Opening
        open(onDevice(context))
    }

    /** Stops listening once the words being said are in, as Done does. */
    fun finish() {
        if (!on) return
        if (phase == Phase.Opening) return stop()
        phase = Phase.Finishing
        recognizer?.stopListening()
        // A recognizer that sends neither the last words nor an error mustn't leave it finishing.
        main.postDelayed({ if (phase == Phase.Finishing) stop() }, FINISHING_MS)
    }

    /** Stops listening and takes back what it wrote. */
    fun discard() {
        val back = original
        stop()
        back?.let(write)
    }

    /** The person changed the field: typing stops dictation, keeping what is there. */
    fun edited(value: TextFieldValue) {
        if (on && value.text != written?.text) stop()
    }

    /** Stops at once, keeping what it has written, as when the app is put away. */
    fun stop() {
        main.removeCallbacksAndMessages(null)
        recognizer?.destroy()
        recognizer = null
        phase = Phase.Off
        level = 0f
        splice = null
        original = null
    }

    fun tell(message: String?) {
        note = message
    }

    private fun open(onPhone: Boolean) {
        recognizer?.destroy()
        local = onPhone
        val created = runCatching {
            if (onPhone && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                SpeechRecognizer.createOnDeviceSpeechRecognizer(context)
            } else {
                SpeechRecognizer.createSpeechRecognizer(context)
            }
        }.getOrNull()
        if (created == null) {
            stop()
            note = "This phone has no speech recognition."
            return
        }
        recognizer = created
        created.setRecognitionListener(listener)
        listen()
    }

    private fun listen() {
        val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
            .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
            .putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true)
            .putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1)
            .putExtra(RecognizerIntent.EXTRA_PREFER_OFFLINE, true)
            .putExtra(RecognizerIntent.EXTRA_CALLING_PACKAGE, context.packageName)
        recognizer?.startListening(intent)
    }

    /** Listens for the next utterance, once the recognizer has let go of the last. */
    private fun again() {
        main.post { if (phase == Phase.Listening || phase == Phase.Opening) listen() }
    }

    private fun show() {
        val words = heardSoFar(finished, partial)
        val value = splice?.with(words) ?: return
        written = value
        write(value)
    }

    private val listener = object : RecognitionListener {
        override fun onReadyForSpeech(params: Bundle?) {
            retries = 0
            if (phase == Phase.Opening) phase = Phase.Listening
        }

        override fun onBeginningOfSpeech() {}

        override fun onRmsChanged(rmsdB: Float) {
            // Speech sits around 2 to 10 dB above the recognizer's floor.
            level = ((rmsdB + 2f) / 12f).coerceIn(0f, 1f)
        }

        override fun onBufferReceived(buffer: ByteArray?) {}

        override fun onEndOfSpeech() {
            level = 0f
        }

        override fun onPartialResults(partialResults: Bundle?) {
            partial = partialResults?.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)?.firstOrNull().orEmpty()
            if (partial.isNotBlank()) heardAt = SystemClock.elapsedRealtime()
            show()
        }

        override fun onResults(results: Bundle?) {
            val heard = results?.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)?.firstOrNull().orEmpty()
            partial = ""
            if (heard.isNotBlank()) {
                finished += heard
                heardAt = SystemClock.elapsedRealtime()
            }
            show()
            if (phase == Phase.Finishing) stop() else again()
        }

        override fun onError(error: Int) {
            if (phase == Phase.Finishing || phase == Phase.Off) return stop()
            // The phone's own recognizer lacks this language: the regular one may have it.
            if (local && (error == SpeechRecognizer.ERROR_LANGUAGE_UNAVAILABLE || error == SpeechRecognizer.ERROR_LANGUAGE_NOT_SUPPORTED) &&
                SpeechRecognizer.isRecognitionAvailable(context)
            ) {
                return open(onPhone = false)
            }
            // Asked to listen again before it had let go of the last utterance: a fresh
            // recognizer, a moment later, rather than giving up on the person.
            if ((error == SpeechRecognizer.ERROR_RECOGNIZER_BUSY || error == SpeechRecognizer.ERROR_CLIENT) && retries < RETRIES) {
                retries++
                partial = ""
                main.postDelayed({ if (on && phase != Phase.Finishing) open(local) }, RETRY_MS * retries)
                return
            }
            val message = dictationError(error)
            when {
                message != null -> {
                    stop()
                    note = message
                }
                SystemClock.elapsedRealtime() - heardAt >= QUIET_BEFORE_STOPPING_MS -> {
                    stop()
                    note = "Stopped listening after two minutes without words."
                }
                else -> {
                    partial = ""
                    again()
                }
            }
        }

        override fun onEvent(eventType: Int, params: Bundle?) {}
    }

    private companion object {
        fun onDevice(context: Context): Boolean =
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && SpeechRecognizer.isOnDeviceRecognitionAvailable(context)
    }
}
