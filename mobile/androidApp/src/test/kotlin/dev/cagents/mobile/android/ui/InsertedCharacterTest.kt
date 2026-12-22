package dev.cagents.mobile.android.ui

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

/** Telling a character typed with Ctrl held from any other change to the field. */
class InsertedCharacterTest {
    @Test
    fun findsTheOneCharacterTypedBeforeTheCursor() {
        assertEquals('c', insertedCharacter("", "c", 1))
        assertEquals('l', insertedCharacter("helo", "hello", 4))
        assertEquals('\n', insertedCharacter("run it", "run it\n", 7))
    }

    @Test
    fun leavesEveryOtherChangeAlone() {
        assertNull(insertedCharacter("run", "run", 3))
        assertNull(insertedCharacter("run", "ru", 2))
        assertNull(insertedCharacter("", "make", 4))
        // Completed by the keyboard: one longer, but not one character typed.
        assertNull(insertedCharacter("hlp", "help", 4))
    }
}
