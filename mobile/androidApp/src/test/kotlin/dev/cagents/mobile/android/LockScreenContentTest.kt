package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.LockScreenContent
import kotlin.test.Test
import kotlin.test.assertEquals

class LockScreenContentTest {
    @Test
    fun theAppLockKeepsWhatAnAgentAsksOffTheLockScreen() {
        assertEquals(LockScreenContent.NeedsYouOnly, LockScreenContent.of(appLockOn = true))
        assertEquals(LockScreenContent.AsSystemDecides, LockScreenContent.of(appLockOn = false))
    }
}
