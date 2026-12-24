package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.MergeQuestion.Doing
import dev.cagents.mobile.protocol.MergeOffer
import dev.cagents.mobile.protocol.WorkDone
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.seconds

@OptIn(ExperimentalCoroutinesApi::class)
class PullRequestMergeTest {
    private val live = MutableStateFlow(true)
    private var offer = MergeOffer(seen = "one", number = 12, base = "main", commit = "a", verb = "Merge")
    private var answer = CompletableDeferred<WorkDone>()
    private var sent = 0

    /** The computer can't be asked, which `live` says a moment later. */
    private var away = false
    private val told = mutableListOf<String>()

    private fun TestScope.confirmed(): PullRequestMerge {
        val merge = PullRequestMerge(
            "item", backgroundScope, live,
            take = { sent++; answer.await() },
            ask = { if (!away) offer else throw ConnectionLost("Not connected.", unsent = true) },
            explain = { it.message.orEmpty() },
            tell = { told += it },
        )
        merge.open("a")
        merge.seen = true
        runCurrent()
        merge.confirm()
        runCurrent()
        return merge
    }

    private fun PullRequestMerge.putAway() {
        open = false
        seen = false
    }

    @Test
    fun `a merge goes on without its sheet and says when it is done`() = runTest {
        val merge = confirmed()
        merge.putAway()
        answer.complete(WorkDone("Merged #12 into main."))
        runCurrent()
        assertEquals(listOf("Merged #12 into main."), told)
        assertNull(merge.question.value)
        assertEquals(1, merge.merged.value)
    }

    @Test
    fun `opened again while it merges it shows that merge and sends no other`() = runTest {
        val merge = confirmed()
        merge.putAway()
        merge.open("a")
        merge.confirm()
        runCurrent()
        assertTrue(merge.open)
        assertEquals(Doing.Merging, merge.question.value?.doing)
        assertEquals(1, sent)
    }

    @Test
    fun `one refused with its sheet closed says why there and once it is opened`() = runTest {
        val merge = confirmed()
        merge.putAway()
        answer.completeExceptionally(IllegalStateException("The base branch moved."))
        runCurrent()
        assertEquals(listOf("#12 wasn't merged. The base branch moved."), told)
        merge.open("a")
        runCurrent()
        assertEquals("The base branch moved.", merge.question.value?.problem)
    }

    @Test
    fun `one refused in front of the person says so only there`() = runTest {
        val merge = confirmed()
        answer.completeExceptionally(IllegalStateException("The base branch moved."))
        runCurrent()
        assertEquals(emptyList(), told)
        assertEquals("The base branch moved.", merge.question.value?.problem)
    }

    @Test
    fun `after a lost answer it waits for the computer to say whether it merged`() = runTest {
        val merge = confirmed()
        merge.putAway()
        away = true
        answer.completeExceptionally(ConnectionLost("Lost.", unsent = false))
        runCurrent()
        live.value = false
        advanceTimeBy(10.seconds)
        assertEquals(emptyList(), told)
        away = false
        offer = offer.copy(seen = null, merged = true)
        live.value = true
        runCurrent()
        assertEquals(listOf("#12 is merged."), told)
        assertFalse(merge.open)
    }

    @Test
    fun `a lost answer that stays unknown is never called a merge that failed`() = runTest {
        confirmed().putAway()
        answer.completeExceptionally(ConnectionLost("Lost.", unsent = false))
        advanceTimeBy(2.seconds)
        assertEquals(listOf("#12 may have merged: the answer was lost."), told)
    }
}
