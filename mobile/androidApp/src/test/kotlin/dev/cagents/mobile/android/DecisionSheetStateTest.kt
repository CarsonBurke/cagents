package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.DecisionSheetState
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestKind
import kotlin.test.Test
import kotlin.test.assertEquals

class DecisionSheetStateTest {
    private val question = PendingRequest("platforms", RequestKind.Question)
    private val approval = PendingRequest("release", RequestKind.Approval)

    @Test
    fun theSheetOpensOnTheRequestTheListsName() {
        val state = DecisionSheetState(selected = null)
        // Attention says the agent wants approval; the question came first.
        state.leading = "release"
        assertEquals(approval, state.current(listOf(question, approval)))
        // One the person stepped to stays.
        state.open("platforms")
        assertEquals(question, state.current(listOf(question, approval)))
        // Without a name from the lists, as from an older computer, the first.
        state.selected = null
        state.leading = null
        assertEquals(question, state.current(listOf(question, approval)))
    }
}
