package dev.cagents.mobile.android.ui

import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.SaverScope
import dev.cagents.mobile.client.CheckoutChoice
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.protocol.Surface
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class NewWorkSaversTest {
    private val scope = SaverScope { true }

    private fun <T> Saver<T, Any>.roundTrip(value: T): T? = with(this) { scope.save(value) }?.let(::restore)

    @Test
    fun anOpenSheetComesBackAsItWas() {
        val tab = NewWorkTarget("sheet-1", "/home/person/shop/.git", "c1", Surface.Terminal)
        assertEquals(tab, NewWorkTarget.Saver.roundTrip(tab))
        val channel = NewWorkTarget("sheet-2", "/home/person/shop/.git")
        assertEquals(channel, NewWorkTarget.Saver.roundTrip(channel))
        assertNull(NewWorkTarget.Saver.roundTrip(null))
    }

    @Test
    fun theChoicesComeBackAsTheyWere() {
        listOf(
            StartChoices(),
            StartChoices(Surface.Chat, "claude", "acceptEdits", CheckoutChoice.New),
            StartChoices(Surface.Terminal, "omp", null, CheckoutChoice.Worktree("fix/totals")),
        ).forEach { assertEquals(it, ChoicesSaver.roundTrip(it)) }
    }

    @Test
    fun aLongFirstMessageStaysOutOfTheSavedState() {
        val short = "Fix the invoice totals."
        assertEquals(short, with(SmallText) { scope.save(short) })
        // Binder's limit is shared by all the app's saved state: the run keeps a long one instead.
        assertNull(with(SmallText) { scope.save("x".repeat(32 * 1024 + 1)) })
        assertNull(with(SmallText) { scope.save("é".repeat(16 * 1024 + 1)) })
    }
}
