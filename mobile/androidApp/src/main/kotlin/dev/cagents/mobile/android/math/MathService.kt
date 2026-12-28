package dev.cagents.mobile.android.math

import android.app.Service
import android.content.Intent
import android.os.Binder
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Parcel
import android.os.Process
import io.ratex.RaTeXEngine

/**
 * Typesets formulas with RaTeX, which the desktop uses too, in an isolated
 * process of its own: RaTeX is native code that reads what an agent wrote,
 * and ends its process where it meets something it can't handle. There that
 * costs one formula, and nothing of the phone's is within its reach.
 */
class MathService : Service() {
    private val clock by lazy { Handler(Looper.getMainLooper()) }

    override fun onBind(intent: Intent): IBinder = object : Binder() {
        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            if (code != TYPESET || reply == null) return super.onTransact(code, data, reply, flags)
            val tex = data.readString().orEmpty()
            val display = data.readInt() != 0
            // Nothing can stop RaTeX but the end of its process.
            val tooLong = Runnable { Process.killProcess(Process.myPid()) }
            clock.postDelayed(tooLong, LONGEST_MS)
            try {
                val list = RaTeXEngine.parseBlocking(tex, display)
                reply.writeInt(1)
                Formula.write(list, reply)
                // More than a reply holds.
                if (reply.dataSize() > MOST_BYTES) throw IllegalArgumentException("too large")
            } catch (_: Exception) {
                refuse(reply)
            } catch (_: LinkageError) {
                // No RaTeX for this phone's processor.
                refuse(reply)
            } finally {
                clock.removeCallbacks(tooLong)
            }
            return true
        }
    }

    private fun refuse(reply: Parcel) {
        reply.setDataSize(0)
        reply.setDataPosition(0)
        reply.writeInt(0)
    }

    companion object {
        /** Takes TeX and whether it is display math; replies 1 and a [Formula], or 0. */
        const val TYPESET = IBinder.FIRST_CALL_TRANSACTION
        /** The longest a formula may take before the process ends. */
        const val LONGEST_MS = 3_000L
        private const val MOST_BYTES = 512 * 1024
    }
}
