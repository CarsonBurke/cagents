package dev.cagents.mobile.android

import android.app.Notification
import dev.cagents.mobile.android.push.LockScreenContent
import dev.cagents.mobile.android.push.LockedNotice
import kotlin.test.Test
import kotlin.test.assertEquals

class LockScreenContentTest {
    @Test
    fun theAppLockKeepsWhatAnAgentAsksOffTheLockScreen() {
        assertEquals(LockScreenContent.NeedsYouOnly, LockScreenContent.of(appLockOn = true))
        assertEquals(LockScreenContent.AsSystemDecides, LockScreenContent.of(appLockOn = false))
        // Secret, not private: Android's setting could still show a private one in full, with its answers.
        assertEquals(Notification.VISIBILITY_SECRET, LockScreenContent.of(appLockOn = true).visibility)
        assertEquals(Notification.VISIBILITY_PRIVATE, LockScreenContent.of(appLockOn = false).visibility)
    }

    @Test
    fun underTheAppLockItSaysOnlyWhichComputerAndThatAnAgentNeedsAnAnswer() {
        assertEquals(LockedNotice("desk", "An agent needs an answer"), LockedNotice.of("desk", asks = true))
        // Only failed runs: there is nothing to answer.
        assertEquals(LockedNotice("desk", "An agent needs you"), LockedNotice.of("desk", asks = false))
        assertEquals(LockedNotice("An agent needs an answer", null), LockedNotice.of(null, asks = true))
    }
}
