package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.DecisionSheetState
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestKind
import kotlin.test.Test
import kotlin.test.assertEquals

class DecisionSheetStateTest {
    private val question = PendingRequest("platforms", RequestKind.Question)
    private val approval = PendingRequest("release", RequestKind.Approval)
    private val requests = listOf(question, approval)

    @Test
    fun theSheetOpensOnTheRequestTheListsName() {
        // Attention says the agent wants approval; the question came first.
        val state = DecisionSheetState(selected = null)
        assertEquals("release", state.opening(requests, leading = "release"))
        // Without a name from the lists, as from an older computer, the first.
        assertEquals("platforms", state.opening(requests, leading = null))
    }

    @Test
    fun whatIsInFrontStaysWhenAnotherRequestLeads() {
        val state = DecisionSheetState(selected = null)
        state.open("platforms")
        assertEquals("platforms", state.opening(requests, leading = "release"))
        assertEquals(question, state.current(requests))
        // Once it's answered and gone, the named one comes next.
        assertEquals("release", state.opening(listOf(approval), leading = "release"))
    }

    @Test
    fun aNameArrivingAfterTheRequestsStillOpensOnIt() {
        // Started from a notification: the conversation came before the list.
        val state = DecisionSheetState(selected = null)
        state.keepInFront(requests, leading = null)
        assertEquals(question, state.current(requests))
        state.keepInFront(requests, leading = "release")
        assertEquals(approval, state.current(requests))
        // Pinned now: a later request that leads doesn't move it.
        val newer = PendingRequest("deploy", RequestKind.Approval)
        state.keepInFront(requests + newer, leading = "deploy")
        assertEquals(approval, state.current(requests + newer))
    }
}
