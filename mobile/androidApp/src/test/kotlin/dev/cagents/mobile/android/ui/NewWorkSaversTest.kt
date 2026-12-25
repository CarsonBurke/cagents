package dev.cagents.mobile.android.ui

import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.SaverScope
import dev.cagents.mobile.client.CheckoutChoice
import dev.cagents.mobile.client.ModelPick
import dev.cagents.mobile.client.ModePick
import dev.cagents.mobile.client.StartChoices
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class NewWorkSaversTest {
    private val scope = SaverScope { true }

    private fun <T> Saver<T, Any>.roundTrip(value: T): T? = with(this) { scope.save(value) }?.let(::restore)

    @Test
    fun anOpenSheetComesBackAsItWas() {
        val tab = NewWorkTarget("sheet-1", "/home/person/shop/.git", "c1", computer = "desk")
        assertEquals(tab, NewWorkTarget.Saver.roundTrip(tab))
        val channel = NewWorkTarget("sheet-2", "/home/person/shop/.git")
        assertEquals(channel, NewWorkTarget.Saver.roundTrip(channel))
        val anywhere = NewWorkTarget("sheet-3", project = null)
        assertEquals(anywhere, NewWorkTarget.Saver.roundTrip(anywhere))
        val about = NewWorkTarget("sheet-4", "/home/person/shop/.git", computer = "desk", about = "https://example.com/pull/7")
        assertEquals(about, NewWorkTarget.Saver.roundTrip(about))
        assertNull(NewWorkTarget.Saver.roundTrip(null))
        // As the last version of the app saved it.
        assertNull(NewWorkTarget.Saver.restore(listOf("sheet-1", "", "", "desk")))
    }

    @Test
    fun theChoicesComeBackAsTheyWere() {
        listOf(
            StartChoices(),
            StartChoices("claude", ModePick("acceptEdits"), CheckoutChoice.New),
            StartChoices("omp", checkout = CheckoutChoice.Worktree("fix/totals")),
            // The provider's own default, chosen over the mode used last.
            StartChoices(permissionMode = ModePick(null)),
            StartChoices(provider = "claude", account = "claude/system", model = ModelPick("opus", "high")),
            // The provider's own default, chosen over the model the computer remembers.
            StartChoices(model = ModelPick(null, null)),
        ).forEach { assertEquals(it, ChoicesSaver.roundTrip(it)) }
    }
}
