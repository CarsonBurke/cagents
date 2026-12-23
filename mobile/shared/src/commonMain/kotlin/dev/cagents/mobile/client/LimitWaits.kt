package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.LimitWait
import dev.cagents.mobile.protocol.LimitWaitChange
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeMark
import kotlin.time.TimeSource

/** How a conversation that ran out of usage goes on, as the computer last said. */
data class LimitWaiting(
    /** Null until the computer has said, and when nothing keeps the conversation. */
    val wait: LimitWait? = null,
    /** What the person asked for, until the computer answers. */
    val changing: LimitWaitChange? = null,
    /** It was just asked to go on, and is about to. */
    val starting: Boolean = false,
    /**
     * The change whose answer was lost, so that it may have been made. How it
     * goes on, once read again, settles that; except for starting it, which
     * may have asked its agent to go on whatever the computer waits for now.
     */
    val unsure: LimitWaitChange? = null,
    /** Why what the person asked for wasn't done. */
    val refused: Exception? = null,
)

/**
 * Follows how one conversation goes on after a usage limit, and changes it.
 * A change is asked for once: while its answer is awaited no other is, and
 * when the answer is lost it is never repeated, only looked into.
 */
class LimitWaits(
    private val scope: CoroutineScope,
    private val ask: suspend () -> LimitWait?,
    private val decide: suspend (LimitWaitChange) -> LimitWait?,
    private val time: TimeSource = TimeSource.Monotonic,
) {
    private val _state = MutableStateFlow(LimitWaiting())
    val state: StateFlow<LimitWaiting> = _state.asStateFlow()

    private var reading: Job? = null
    private var started: TimeMark? = null

    /** When the computer last refused something, and whether it has said since how it goes on. */
    private var refusedAt: TimeMark? = null
    private var lookedSince = false

    /** Asks how it goes on now. What the person asked for is answered before anything else. */
    fun read() {
        if (_state.value.changing != null) return
        reading?.cancel()
        reading = scope.launch {
            val wait = try {
                ask()
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                // What it last said stays: the screen says when it isn't current.
                return@launch
            }
            // The look just after a refusal shows what it was about; a change after that ends it, as time does.
            val looked = lookedSince
            lookedSince = true
            _state.update { shown ->
                if (wait == null) {
                    // It went on, or is about to.
                    LimitWaiting()
                } else {
                    shown.copy(
                        wait = wait,
                        starting = shown.starting && started?.let { it.elapsedNow() < STARTS } == true,
                        unsure = shown.unsure.takeIf { it == LimitWaitChange.Start },
                        // Connected again, or what it said of itself no longer holds.
                        refused = shown.refused.takeUnless {
                            it is ConnectionLost || looked && wait != shown.wait || refusedAt?.let { at -> at.elapsedNow() >= REFUSED } == true
                        },
                    )
                }
            }
        }
    }

    /** Asks for [change], unless one is under way. */
    fun change(change: LimitWaitChange) {
        val shown = _state.value
        if (shown.changing != null || shown.starting) return
        reading?.cancel()
        _state.value = LimitWaiting(shown.wait, changing = change)
        scope.launch {
            try {
                val wait = decide(change)
                started = time.markNow()
                _state.value = LimitWaiting(wait, starting = wait != null && change == LimitWaitChange.Start)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                val lost = mayHaveBeenDone(e)
                refusedAt = time.markNow()
                lookedSince = false
                _state.value = LimitWaiting(shown.wait, unsure = change.takeIf { lost }, refused = e.takeUnless { lost })
                // What was refused may be why the answer it had is old, and a lost one may have been carried out.
                read()
            }
        }
    }

    private companion object {
        /** How long a conversation asked to go on may take to. */
        val STARTS = 45.seconds

        /** How long a refusal is shown while nothing changes: the computer may do it by now. */
        val REFUSED = 45.seconds
    }
}
