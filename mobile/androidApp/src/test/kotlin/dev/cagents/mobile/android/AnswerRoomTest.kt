package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.AnswerRoom
import kotlin.test.Test
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class AnswerRoomTest {
    private val approval = listOf("Deny", "Allow once")

    /** Seven dp to a letter, about what 14sp text takes. */
    private fun fits(request: String, labels: List<String> = approval, screen: Float = 411f) =
        AnswerRoom.fits(request, labels, screen) { it.length * 7f }

    @Test
    fun aRequestIsAnsweredThereOnlyWhereItAllShows() {
        assertTrue(fits("Bash: cargo test"))
        assertFalse(fits("Bash: rm -rf target/snapshots && cargo test -p cagents-ui-kit"))
        assertFalse(fits("Bash: cargo test", screen = 260f))
        // A line's end hides what follows it, however short.
        assertFalse(fits("Bash: make\nmake install"))
        assertFalse(fits(""))
    }

    @Test
    fun everyAnswerShowsToo() {
        assertTrue(fits("Which one?", listOf("One", "Two", "Three")))
        assertFalse(fits("Which one?", listOf("1", "2", "3", "4")))
        assertFalse(fits("Which one?", listOf("The staging environment", "The production environment")))
        assertFalse(fits("Which one?", emptyList()))
    }

    @Test
    fun aWideScreenPromisesNoMoreThanAPhone() {
        val request = "x".repeat(40)
        assertFalse(fits(request))
        assertFalse(fits(request, screen = 1280f))
    }
}
