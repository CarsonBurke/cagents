package dev.cagents.mobile.android

import dev.cagents.mobile.android.lock.AppLock
import dev.cagents.mobile.android.lock.Gate
import dev.cagents.mobile.android.lock.LockPreferences
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.seconds

class AppLockTest {
    private class Prefs(override var enabled: Boolean = true, override var acknowledgedNoScreenLock: Boolean = false) :
        LockPreferences

    private var now = 0L
    private var secure = true
    private var paired = true
    private val prefs = Prefs()

    private fun lock() = AppLock(prefs, guarding = { paired }, deviceSecure = { secure }, now = { now })

    private fun AppLock.away(seconds: Int) {
        onBackground()
        now += seconds * 1000L
        onForeground()
    }

    @Test
    fun opensLockedAndStaysOpenUntilAWhileAway() {
        val lock = lock()
        assertEquals(Gate.Locked, lock.gate.value)
        assertEquals(1, lock.prompts.value)
        lock.unlocked()
        lock.away(AppLock.TIMEOUT.inWholeSeconds.toInt() - 1)
        assertEquals(Gate.Open, lock.gate.value)
        lock.away(AppLock.TIMEOUT.inWholeSeconds.toInt())
        assertEquals(Gate.Locked, lock.gate.value)
    }

    @Test
    fun comingBackToTheLockAsksAgainButItDoesNotAskByItself() {
        val lock = lock()
        val first = lock.prompts.value
        // Dismissing the prompt leaves the lock as it is, with no new moment to ask.
        assertEquals(first, lock.prompts.value)
        lock.away(2)
        assertEquals(Gate.Locked, lock.gate.value)
        assertTrue(lock.prompts.value > first)
    }

    @Test
    fun eachMomentIsAskedAboutOnce() {
        val lock = lock()
        assertTrue(lock.claimPrompt())
        // The screen showing again, as after rotating, doesn't ask again.
        assertFalse(lock.claimPrompt())
        lock.promptEnded(confirmed = false)
        assertFalse(lock.claimPrompt())
        lock.away(2)
        assertTrue(lock.claimPrompt())
    }

    @Test
    fun aPromptThatIsAScreenOfItsOwnIsNotGoingAway() {
        // Android 10's screen lock check takes the app out of the foreground.
        val lock = lock()
        assertTrue(lock.claimPrompt())
        val asked = lock.prompts.value
        lock.away(90)
        assertEquals(asked, lock.prompts.value)
        assertFalse(lock.claimPrompt())
        lock.promptEnded(confirmed = true)
        lock.unlocked()
        assertEquals(Gate.Open, lock.gate.value)

        // Likewise while confirming a change in Settings.
        lock.promptStarted()
        lock.away(90)
        lock.promptEnded(confirmed = true)
        assertEquals(Gate.Open, lock.gate.value)
    }

    @Test
    fun aPromptLeftUnansweredWhileAwayLocksWhenDismissed() {
        // Android 10: Home on the screen lock check from Settings, and someone
        // else comes back to it and backs out.
        val lock = lock()
        lock.unlocked()
        lock.promptStarted()
        lock.away(90)
        assertEquals(Gate.Open, lock.gate.value)
        lock.promptEnded(confirmed = false)
        assertEquals(Gate.Locked, lock.gate.value)

        // A short trip away stays open, whatever the answer.
        lock.unlocked()
        lock.promptStarted()
        lock.away(5)
        lock.promptEnded(confirmed = false)
        assertEquals(Gate.Open, lock.gate.value)
    }

    @Test
    fun goingAwayFromASettingsPromptStillLocks() {
        val lock = lock()
        lock.unlocked()
        lock.promptStarted()
        lock.onBackground()
        // Leaving cancels the prompt.
        lock.promptEnded(confirmed = false)
        now += 90_000
        lock.onForeground()
        assertEquals(Gate.Locked, lock.gate.value)
    }

    @Test
    fun aPromptThatNeverAnsweredStopsHoldingTheLockOpen() {
        val lock = lock()
        lock.unlocked()
        lock.promptStarted()
        now += AppLock.PROMPT_GRACE.inWholeMilliseconds
        lock.away(60)
        assertEquals(Gate.Locked, lock.gate.value)
    }

    @Test
    fun nothingToGuardBeforeAComputerIsSetUp() {
        paired = false
        val lock = lock()
        assertEquals(Gate.Open, lock.gate.value)
        // Pairing doesn't lock the person out of the app they just paired.
        paired = true
        lock.away(1)
        assertEquals(Gate.Open, lock.gate.value)
        lock.away(120)
        assertEquals(Gate.Locked, lock.gate.value)
    }

    @Test
    fun turnedOffItNeverLocks() {
        prefs.enabled = false
        val lock = lock()
        assertEquals(Gate.Open, lock.gate.value)
        lock.away(3600)
        assertEquals(Gate.Open, lock.gate.value)
        lock.setEnabled(true)
        assertTrue(prefs.enabled)
        assertEquals(Gate.Open, lock.gate.value)
        lock.away(3600)
        assertEquals(Gate.Locked, lock.gate.value)
    }

    @Test
    fun aPhoneWithoutAScreenLockIsToldOnceAndLetIn() {
        secure = false
        val first = lock()
        assertEquals(Gate.NoScreenLock, first.gate.value)
        first.unlocked()
        // Not dismissed by going on: the explanation needs its own answer.
        assertFalse(prefs.acknowledgedNoScreenLock)

        val lock = lock()
        lock.continueWithoutScreenLock()
        assertEquals(Gate.Open, lock.gate.value)
        assertTrue(prefs.acknowledgedNoScreenLock)
        lock.away(3600)
        assertEquals(Gate.Open, lock.gate.value)
        assertEquals(Gate.Open, lock().gate.value)
    }

    @Test
    fun settingAScreenLockFromTheExplanationAsksForIt() {
        secure = false
        val lock = lock()
        assertEquals(Gate.NoScreenLock, lock.gate.value)
        secure = true
        lock.recheck()
        assertEquals(Gate.Locked, lock.gate.value)
        assertEquals(1, lock.prompts.value)
    }

    @Test
    fun aScreenLockRemovedLaterIsExplainedAgain() {
        secure = false
        lock().continueWithoutScreenLock()
        secure = true
        val lock = lock()
        assertEquals(Gate.Locked, lock.gate.value)
        assertFalse(prefs.acknowledgedNoScreenLock)
        secure = false
        lock.away(120)
        assertEquals(Gate.NoScreenLock, lock.gate.value)
    }

    @Test
    fun aCredentialGoneMidPromptTurnsTheLockIntoTheExplanation() {
        val lock = lock()
        secure = false
        lock.recheck()
        assertEquals(Gate.NoScreenLock, lock.gate.value)
    }

    @Test
    fun aCustomTimeoutApplies() {
        val lock = AppLock(prefs, { paired }, { secure }, { now }, timeout = 5.seconds)
        lock.unlocked()
        lock.away(5)
        assertEquals(Gate.Locked, lock.gate.value)
    }
}
