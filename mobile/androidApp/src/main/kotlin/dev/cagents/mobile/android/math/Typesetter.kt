package dev.cagents.mobile.android.math

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import android.os.Parcel
import android.os.RemoteException
import android.os.SystemClock
import android.util.Log
import android.util.LruCache
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.State
import androidx.compose.runtime.mutableStateOf
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.launch
import kotlinx.coroutines.selects.onTimeout
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.withTimeoutOrNull
import java.util.concurrent.Executor

/** What became of a formula. */
sealed interface Typeset {
    /** Not known yet: its source shows meanwhile, as it did while it was being written. */
    data object Waiting : Typeset
    data class Ready(val formula: Formula) : Typeset
    /** It can't be drawn, so its source is what there is to read. */
    data object Failed : Typeset
}

/**
 * The formulas of every chat, each typeset once, by [MathService]. That runs
 * from the first formula shown until none has been asked for in a while.
 */
class Typesetter(private val context: Context, scope: CoroutineScope) {
    private data class Source(val tex: String, val display: Boolean)

    private val known = LruCache<Source, MutableState<Typeset>>(KEPT)
    private val wanted = Channel<Pair<Source, MutableState<Typeset>>>(Channel.UNLIMITED)
    private val fonts = MathFonts(context.assets)

    init {
        scope.launch(Dispatchers.IO) { work() }
    }

    /** [tex] typeset in [display] or text style, as a state that changes once it is. */
    fun typeset(tex: String, display: Boolean): State<Typeset> = synchronized(known) {
        val source = Source(tex, display)
        known.get(source) ?: mutableStateOf(if (isTypesettable(tex)) Typeset.Waiting else Typeset.Failed).also {
            known.put(source, it)
            if (it.value == Typeset.Waiting) wanted.trySend(source to it)
        }
    }

    @OptIn(ExperimentalCoroutinesApi::class)
    private suspend fun work() {
        while (true) {
            var next: Pair<Source, MutableState<Typeset>>? = wanted.receive()
            val service = Connection()
            try {
                while (next != null) {
                    val (source, state) = next
                    val typeset = service.typeset(source)
                    // Unreached, it is asked for again when it next comes into view.
                    if (typeset == Typeset.Waiting) forget(source, state) else state.value = typeset
                    // Not withTimeoutOrNull, which can take one and then drop it.
                    next = select {
                        wanted.onReceive { it }
                        onTimeout(IDLE_MS) { null }
                    }
                }
            } finally {
                service.close()
            }
        }
    }

    private fun forget(source: Source, state: MutableState<Typeset>) = synchronized(known) {
        if (known.get(source) === state) known.remove(source)
    }

    /** The service, bound when first needed and again after its process ends. */
    private inner class Connection : ServiceConnection {
        @Volatile
        private var bound: CompletableDeferred<IBinder?>? = null

        /** What becomes of [source]; still [Typeset.Waiting] when the service can't be reached. */
        suspend fun typeset(source: Source): Typeset = typesetBy(::connected, SystemClock::elapsedRealtime) { ask(it, source) }
            .also { if (it == Typeset.Waiting) close() }

        /** What the process behind [binder] makes of [source]; null when it ended instead. */
        private fun ask(binder: IBinder, source: Source): Typeset? {
            val data = Parcel.obtain()
            val reply = Parcel.obtain()
            try {
                data.writeString(source.tex)
                data.writeInt(if (source.display) 1 else 0)
                binder.transact(MathService.TYPESET, data, reply, 0)
                val formula = if (reply.readInt() == 1) Formula.read(reply, fonts) else null
                return if (formula == null) Typeset.Failed else Typeset.Ready(formula)
            } catch (_: IllegalArgumentException) {
                return Typeset.Failed
            } catch (e: RemoteException) {
                Log.w("cagents", "Typesetting ended: ${e.javaClass.simpleName}")
                close()
                return null
            } finally {
                data.recycle()
                reply.recycle()
            }
        }

        private suspend fun connected(): IBinder? {
            val pending = bound ?: CompletableDeferred<IBinder?>().also { made ->
                bound = made
                val service = Intent(context, MathService::class.java)
                if (!context.bindService(service, Context.BIND_AUTO_CREATE, Executor { it.run() }, this)) made.complete(null)
            }
            return withTimeoutOrNull(BIND_MS) { pending.await() }
        }

        override fun onServiceConnected(name: ComponentName, service: IBinder) {
            bound?.complete(service)
        }

        // [ask] finds that out for itself.
        override fun onServiceDisconnected(name: ComponentName) = Unit

        override fun onNullBinding(name: ComponentName) {
            bound?.complete(null)
        }

        fun close() {
            if (bound == null) return
            bound = null
            context.unbindService(this)
        }
    }

    private companion object {
        const val KEPT = 2048
        const val IDLE_MS = 30_000L
        const val BIND_MS = 10_000L
    }
}

/**
 * What a formula becomes by [ask]ing a [process], which gives null when it
 * ended instead. That may have been for want of memory, or an earlier
 * formula's doing, so the formula gets a second process, unless it took so
 * long that it was ended for that: another would only keep the others waiting.
 */
internal suspend fun <P : Any> typesetBy(process: suspend () -> P?, now: () -> Long, ask: (P) -> Typeset?): Typeset {
    repeat(2) {
        val reached = process() ?: return Typeset.Waiting
        val began = now()
        ask(reached)?.let { return it }
        if (now() - began >= MathService.LONGEST_MS) return Typeset.Failed
    }
    return Typeset.Failed
}

/** Sources longer than this show as written, as on the desktop. */
private const val LONGEST_SOURCE = 4096

/**
 * What defines a macro. An answer's formula has no use for one, and a
 * definition that expands into itself makes a short source slow.
 */
private val defining = setOf("def", "gdef", "edef", "xdef", "let", "futurelet", "newcommand", "renewcommand", "providecommand", "global")
private val command = Regex("""\\([A-Za-z]+)""")

/** Whether to try [tex] at all. */
internal fun isTypesettable(tex: String): Boolean =
    tex.length <= LONGEST_SOURCE && tex.isNotBlank() && command.findAll(tex).none { it.groupValues[1] in defining }
