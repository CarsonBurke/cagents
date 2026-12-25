package dev.cagents.mobile.android

import android.os.SystemClock
import kotlin.time.AbstractLongTimeSource
import kotlin.time.DurationUnit

/** Counts while the phone sleeps too, which [kotlin.time.TimeSource.Monotonic] doesn't on Android. */
object SinceBoot : AbstractLongTimeSource(DurationUnit.NANOSECONDS) {
    override fun read(): Long = SystemClock.elapsedRealtimeNanos()
}
