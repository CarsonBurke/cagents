package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.Settling
import kotlin.test.Test
import kotlin.test.assertEquals

class SettlingTest {
    private var now = 0L
    private val settling = Settling<String>(window = 2_000) { now }

    @Test
    fun aPostCountsAsShowingUntilAndroidHasHadTimeToListIt() {
        settling.posted("c/a", "key-a")
        now = 1_999
        assertEquals(mapOf("c/a" to "key-a"), settling.current())
        now = 2_000
        assertEquals(emptyMap(), settling.current())
    }

    @Test
    fun postingAgainStartsTheWindowOverWithTheNewPost() {
        settling.posted("c/a", "first")
        now = 1_500
        settling.posted("c/a", "moved")
        now = 3_000
        assertEquals(mapOf("c/a" to "moved"), settling.current())
    }

    @Test
    fun aNotificationTakenDownNoLongerCounts() {
        settling.posted("c/a", "key-a")
        settling.posted("c/b", "key-b")
        settling.gone("c/a")
        assertEquals(mapOf("c/b" to "key-b"), settling.current())
    }
}
