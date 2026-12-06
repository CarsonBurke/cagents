package dev.cagents.mobile.android.lock

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlin.time.Duration
import kotlin.time.Duration.Companion.minutes

/** What the app shows instead of, or as, itself. */
enum class Gate {
    /** The app itself. */
    Open,

    /** Ask for a fingerprint, face or the screen lock before showing anything. */
    Locked,

    /**
     * The lock is on, but the phone has no screen lock to ask for: say so
     * once, and let the person in.
     */
    NoScreenLock,
}

/** The lock's choices, kept on the phone. */
interface LockPreferences {
    /** Whether to ask for the person; on unless they turned it off. */
    var enabled: Boolean

    /** The person has been told this phone has no screen lock and chose to go on. */
    var acknowledgedNoScreenLock: Boolean
}

/**
 * Keeps whoever picks up an unlocked phone from following and steering the
 * person's agents. The app locks when it starts and when it returns after
 * [timeout] in the background, while there is a computer to protect, and
 * opens again once BiometricPrompt has confirmed the person.
 *
 * It holds nothing secret: what it guards is what the screens would show and
 * do, so locking only stops them being shown. Whatever opened the app, such
 * as a pairing link, waits behind it.
 */
class AppLock(
    private val preferences: LockPreferences,
    /** Whether a computer is set up, and so there is anything to guard. */
    private val guarding: () -> Boolean,
    /** Whether the phone has a screen lock (PIN, pattern or password). */
    private val deviceSecure: () -> Boolean,
    /** Monotonic milliseconds, counting while the phone sleeps. */
    private val now: () -> Long,
    private val timeout: Duration = TIMEOUT,
) {
    private val _gate = MutableStateFlow(Gate.Open)
    val gate: StateFlow<Gate> = _gate.asStateFlow()

    private val _enabled = MutableStateFlow(preferences.enabled)
    val enabled: StateFlow<Boolean> = _enabled.asStateFlow()

    private val _prompts = MutableStateFlow(0)

    /**
     * Counts the moments to ask for the person without being asked: each
     * time the app locks, or comes back to the lock. Asking only then lets a
     * person who dismissed the prompt stay on the lock screen.
     */
    val prompts: StateFlow<Int> = _prompts.asStateFlow()

    /** The last moment asked about, so each is asked about once. */
    private var asked = 0

    /** When a prompt this app showed began; null when none is showing. */
    private var promptSince: Long? = null

    /** When the app last left the foreground; null while in it. */
    private var backgroundedAt: Long? = null

    /** Time away while a prompt showed, held until the prompt says whether the person was there. */
    private var awayDuringPrompt: Long? = null

    init {
        engage()
    }

    fun onBackground() {
        backgroundedAt = now()
    }

    fun onForeground() {
        val away = backgroundedAt?.let { now() - it } ?: return
        backgroundedAt = null
        // Where the prompt is a screen of its own, as Android 10's screen lock
        // check is, the app leaves the foreground for it, and comes back
        // before it answers. Whether that was going away depends on the
        // answer. A prompt dismissed by going away has ended by now.
        if (prompting()) {
            awayDuringPrompt = away
            return
        }
        if (away >= timeout.inWholeMilliseconds) {
            engage()
        } else if (_gate.value == Gate.Locked) {
            // Back soon after leaving the prompt: ask again.
            _prompts.value++
        }
    }

    /**
     * Whether to ask now, unasked: the app is locked at a moment not yet
     * asked about, with no prompt showing. Saying yes begins the prompt.
     */
    fun claimPrompt(): Boolean {
        if (_gate.value != Gate.Locked || prompting() || asked == _prompts.value) return false
        asked = _prompts.value
        promptStarted()
        return true
    }

    /** A prompt is showing, for unlocking or for a change in Settings. */
    fun promptStarted() {
        promptSince = now()
    }

    /**
     * The prompt gave its outcome: [confirmed] if it confirmed the person.
     * Otherwise, time away while it showed counts as time away.
     */
    fun promptEnded(confirmed: Boolean) {
        promptSince = null
        val away = awayDuringPrompt ?: return
        awayDuringPrompt = null
        if (!confirmed && away >= timeout.inWholeMilliseconds) engage()
    }

    /**
     * Whether a prompt is showing. One that never reported back stops
     * counting after a while, so going away still locks.
     */
    private fun prompting(): Boolean {
        val since = promptSince ?: return false
        return now() - since < PROMPT_GRACE.inWholeMilliseconds
    }

    /** BiometricPrompt confirmed the person. */
    fun unlocked() {
        _gate.value = Gate.Open
    }

    /** Told the phone has no screen lock, the person goes on without one. */
    fun continueWithoutScreenLock() {
        if (_gate.value != Gate.NoScreenLock) return
        preferences.acknowledgedNoScreenLock = true
        _gate.value = Gate.Open
    }

    /**
     * Looks again at the phone's screen lock, as after visiting the system's
     * settings, or when BiometricPrompt finds no credential after all.
     */
    fun recheck() {
        if (_gate.value == Gate.Open) return
        val gate = closed()
        if (gate == Gate.Locked && _gate.value != Gate.Locked) _prompts.value++
        _gate.value = gate
    }

    fun setEnabled(enabled: Boolean) {
        preferences.enabled = enabled
        _enabled.value = enabled
        // Turning it on doesn't lock the person out of the screen they are on.
        if (!enabled) _gate.value = Gate.Open
    }

    /** Locks now, if the lock applies. */
    private fun engage() {
        if (!preferences.enabled || !guarding()) return
        val gate = closed()
        // A phone told about before, still without a screen lock, has nothing to ask for.
        if (gate == Gate.NoScreenLock && preferences.acknowledgedNoScreenLock) return
        _gate.value = gate
        if (gate == Gate.Locked) _prompts.value++
    }

    private fun closed(): Gate = if (deviceSecure()) {
        // Should the screen lock go again later, say so again.
        preferences.acknowledgedNoScreenLock = false
        Gate.Locked
    } else {
        Gate.NoScreenLock
    }

    companion object {
        /** Long enough to look something up in another app and come back. */
        val TIMEOUT = 1.minutes

        /** Longer than anyone takes over a prompt they mean to answer. */
        val PROMPT_GRACE = 5.minutes
    }
}
