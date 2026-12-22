package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.OnTheirWay
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class OnTheirWayTest {
    private val answers = OnTheirWay<String>()

    @Test
    fun theFirstOfTwoAnswersIsTheOneThatGoes() {
        assertTrue(answers.begin("c/a", "t1", "allowing"))
        assertFalse(answers.begin("c/a", "t1", "denying"))
        assertEquals("allowing", answers.end("c/a", "t1"))
    }

    @Test
    fun anotherCanBeGivenOnceTheFirstHasFailed() {
        answers.begin("c/a", "t1", "allowing")
        answers.end("c/a", "t1")
        assertFalse(answers.has("c/a", "t1"))
        assertTrue(answers.begin("c/a", "t1", "denying"))
    }

    @Test
    fun aLaterRequestIsAnsweredWhileTheFirstIsStillOnItsWay() {
        answers.begin("c/a", "t1", "first")
        assertTrue(answers.begin("c/a", "t2", "second"))
        assertNull(answers.end("c/a", "t1"))
        assertTrue(answers.has("c/a", "t2"))
        assertEquals("second", answers.end("c/a", "t2"))
    }

    @Test
    fun nothingIsToldInANotificationTheAppTookDown() {
        answers.begin("c/a", "t1", "allowing")
        answers.takenDown("c/a")
        assertTrue(answers.has("c/a", "t1"))
        assertNull(answers.end("c/a", "t1"))
    }

    @Test
    fun nothingIsToldOnceAllAreTakenDownForGood() {
        answers.begin("c/a", "t1", "allowing")
        answers.clear()
        assertNull(answers.end("c/a", "t1"))
    }

    @Test
    fun agentsAreAnsweredApart() {
        answers.begin("c/a", "t1", "a")
        assertTrue(answers.begin("c/b", "t1", "b"))
        answers.takenDown("c/a")
        assertEquals("b", answers.end("c/b", "t1"))
    }
}
