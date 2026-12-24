package dev.cagents.mobile

import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.ConversationUpdate
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.PermissionMode
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.TextAppend
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertSame
import kotlin.test.assertTrue
import kotlin.time.TimeSource

class ConversationTest {
    private val s = "session"
    private fun text(id: String, text: String) = Item(id, Role.Assistant, ItemBody.Text(text))
    private val Conversation.texts get() = items.map { it.id to (it.body as ItemBody.Text).text }

    private fun loaded(vararg items: Item) =
        Conversation(s).apply(ConversationUpdate(s, reset = true, items = items.toList())).conversation

    @Test
    fun aReadCheckpointChangesOnlyWhenTheConversationResets() {
        val held = Conversation(s).apply(ConversationUpdate(s, reset = true, readCheckpoint = "first")).conversation
        val updated = held.apply(ConversationUpdate(s, items = listOf(text("a", "Working")))).conversation
        val reattached = updated.apply(ConversationUpdate(s, reset = true, readCheckpoint = "second")).conversation
        assertEquals("first", held.readCheckpoint)
        assertEquals(held.readCheckpoint, updated.readCheckpoint)
        assertEquals("second", reattached.readCheckpoint)
        assertEquals(null, reattached.apply(ConversationUpdate(s, reset = true)).conversation.readCheckpoint)
    }

    @Test
    fun appendsStreamIntoTheirItemAndLeaveTheRestAlone() {
        val held = loaded(text("a", "Earlier"), text("b", "On it"))
        val next = held.apply(ConversationUpdate(s, appends = listOf(TextAppend("b", 5, ", done.", at = 9)))).conversation
        assertEquals(listOf("a" to "Earlier", "b" to "On it, done."), next.texts)
        assertEquals(9L, next.items[1].at)
        assertSame(held.items[0], next.items[0], "an untouched item stays the same object, so it isn't drawn again")
    }

    @Test
    fun appendOriginSurvivesAppendsAndEndsOnReplacement() {
        val held = loaded(text("answer", "Start"))
        val first = held.apply(ConversationUpdate(s, appends = listOf(TextAppend("answer", 5, " here")))).conversation
        val second = first.apply(ConversationUpdate(s, appends = listOf(TextAppend("answer", 10, ".")))).conversation
        val origin = assertNotNull((first.items.single().body as ItemBody.Text).appendOrigin)
        assertSame(origin, (second.items.single().body as ItemBody.Text).appendOrigin)

        val replaced = second.apply(ConversationUpdate(s, items = listOf(text("answer", "Revised")))).conversation
        assertEquals(null, (replaced.items.single().body as ItemBody.Text).appendOrigin)
    }

    @Test
    fun anEarlierAnswerWaitsForNewTextAfterASteer() {
        val busy = ConversationState(busy = true)
        var held = loaded().apply(
            ConversationUpdate(s, state = busy, items = listOf(text("answer", "Steps:\n-"))),
        ).conversation
        assertEquals("answer", held.streamingTextId)

        val steer = Item("steer", Role.User, ItemBody.Text("Keep it short"))
        held = held.apply(ConversationUpdate(s, state = busy, order = listOf("answer", "steer"), items = listOf(steer))).conversation
        assertEquals(null, held.streamingTextId, "the steer may follow a completed answer")

        held = held.apply(ConversationUpdate(s, state = busy, appends = listOf(TextAppend("answer", 8, "", at = 1)))).conversation
        assertEquals(null, held.streamingTextId, "a timestamp update did not add text")

        held = held.apply(ConversationUpdate(s, state = busy, appends = listOf(TextAppend("answer", 8, " first")))).conversation
        assertEquals("answer", held.streamingTextId)
        assertEquals("Steps:\n- first", (held.items.first().body as ItemBody.Text).text)
        held = held.apply(ConversationUpdate(s, state = busy.copy(title = "Steps"))).conversation
        assertEquals("answer", held.streamingTextId, "unrelated updates keep the confirmed answer streaming")
        assertEquals(null, held.apply(ConversationUpdate(s)).conversation.streamingTextId)
    }

    @Test
    fun aSteerCanArriveWithTextFromBeforeIt() {
        val busy = ConversationState(busy = true)
        val answer = text("answer", "Steps:").copy(at = 1)
        val held = loaded().apply(ConversationUpdate(s, state = busy, items = listOf(answer))).conversation
        val steer = Item("steer", Role.User, ItemBody.Text("Keep it short"), startedAt = 3, at = 3)
        val steering = held.apply(
            ConversationUpdate(s, state = busy, items = listOf(steer), appends = listOf(TextAppend("answer", 6, "\n-", at = 2))),
        ).conversation
        assertEquals(null, steering.streamingTextId)

        for (at in listOf(4L, null)) {
            val streaming = steering.apply(
                ConversationUpdate(s, state = busy, appends = listOf(TextAppend("answer", 8, " first", at = at))),
            ).conversation
            assertEquals("answer", streaming.streamingTextId)
        }
    }

    @Test
    fun onlyNewAssistantProseCanStartStreamingInTheNextTurn() {
        val busy = ConversationState(busy = true)
        val next = Item("prompt", Role.User, ItemBody.Text("Next question"))
        val thought = Item("thinking", Role.Assistant, ItemBody.Text("Checking", thinking = true))
        var held = loaded(text("old", "Done"))
        held = held.apply(ConversationUpdate(s, state = busy)).conversation
        assertEquals(null, held.streamingTextId, "the turn is busy before its prompt arrives")
        held = held.apply(ConversationUpdate(s, state = busy, items = listOf(next))).conversation
        assertEquals(null, held.streamingTextId)
        held = held.apply(ConversationUpdate(s, state = busy, items = listOf(text("answer", "On it")))).conversation
        assertEquals("answer", held.streamingTextId)
        held = held.apply(ConversationUpdate(s, state = busy, items = listOf(thought))).conversation
        assertEquals(null, held.streamingTextId, "the newer agent item ended the prose")
    }

    @Test
    fun aBusySnapshotEndingInAUserMessageWaitsForAProseUpdate() {
        val busy = ConversationState(busy = true)
        val prompt = Item("prompt", Role.User, ItemBody.Text("Keep it short"))
        val held = Conversation(s).apply(
            ConversationUpdate(s, reset = true, state = busy, items = listOf(text("answer", "Steps:"), prompt)),
        ).conversation
        assertEquals(null, held.streamingTextId)
        val next = held.apply(ConversationUpdate(s, state = busy, appends = listOf(TextAppend("answer", 6, "\n-")))).conversation
        assertEquals("answer", next.streamingTextId)
    }

    @Test
    fun aBusyReloadDoesNotStartStreamingThePreviousAnswerAheadOfTheNewPrompt() {
        val busy = ConversationState(busy = true)
        val answer = text("answer", "Steps:\n-")
        val reset = ConversationUpdate(s, reset = true, state = busy, items = listOf(answer))
        val fresh = Conversation(s).apply(reset).conversation
        assertEquals(null, fresh.streamingTextId)

        // A read checkpoint can refresh a live watch, while a reconnect
        // cannot know how many turns passed while the watch was away.
        val active = loaded().apply(ConversationUpdate(s, state = busy, items = listOf(answer))).conversation
        assertEquals("answer", active.apply(reset).conversation.streamingTextId)
        val reloaded = active.copy(staleSince = TimeSource.Monotonic.markNow()).apply(reset).conversation
        assertEquals(null, reloaded.streamingTextId)

        val updateTime = ConversationUpdate(s, state = busy, items = listOf(answer.copy(at = 2)))
        assertEquals(null, reloaded.apply(updateTime).conversation.streamingTextId)
        val append = ConversationUpdate(s, state = busy, appends = listOf(TextAppend("answer", 8, " first")))
        assertEquals("answer", reloaded.apply(append).conversation.streamingTextId)
    }

    @Test
    fun anItemWithoutAnOrderReplacesItsOwnOrGoesLast() {
        val held = loaded(text("a", "Earlier"), text("b", "On it"))
        val next = held.apply(
            ConversationUpdate(
                s,
                items = listOf(text("a", "Edited"), text("c", "New")),
                appends = listOf(TextAppend("c", 3, "er")),
            ),
        ).conversation
        assertEquals(listOf("a" to "Edited", "b" to "On it", "c" to "Newer"), next.texts)
    }

    @Test
    fun anOrderPlacesEveryItem() {
        val held = loaded(text("a", "A"), text("b", "B"))
        val next = held.apply(ConversationUpdate(s, order = listOf("b", "c", "a"), items = listOf(text("c", "C")))).conversation
        assertEquals(listOf("b", "c", "a"), next.items.map { it.id })
    }

    @Test
    fun anOrderNamingAnItemNeverSentIsOutOfStep() {
        val held = loaded(text("a", "A"), text("b", "B"))
        // "c" was in an update the app missed.
        val applied = held.apply(ConversationUpdate(s, order = listOf("a", "c", "b", "d"), items = listOf(text("d", "D"))))
        assertTrue(applied.desynced)
        assertSame(held, applied.conversation)
        // An order that drops an item removes it; that is no sign of a miss.
        val removed = held.apply(ConversationUpdate(s, order = listOf("b")))
        assertFalse(removed.desynced)
        assertEquals(listOf("b"), removed.conversation.items.map { it.id })
        // A reset holds only what it sends, so it has nothing to have missed.
        val reset = held.apply(ConversationUpdate(s, reset = true, order = listOf("x", "c"), items = listOf(text("c", "C"))))
        assertFalse(reset.desynced)
        assertEquals(listOf("c"), reset.conversation.items.map { it.id })
    }

    @Test
    fun anAppendThatDoesNotFollowOnIsOutOfStep() {
        val held = loaded(text("a", "Hello"))
        for (append in listOf(TextAppend("a", 3, "x"), TextAppend("missing", 0, "x"))) {
            val applied = held.apply(ConversationUpdate(s, appends = listOf(append)))
            assertTrue(applied.desynced)
            assertSame(held, applied.conversation)
        }
        assertFalse(held.apply(ConversationUpdate(s, appends = listOf(TextAppend("a", 5, "!")))).desynced)
    }

    @Test
    fun theCatalogOutlivesUpdatesThatDontResendItAndAResetReplacesIt() {
        val modes = Catalog(permissionModes = listOf(PermissionMode("plan", "Plan")))
        var held = Conversation("s").apply(ConversationUpdate("s", reset = true, items = listOf(text("a", "Hi")), catalog = modes)).conversation
        assertEquals(modes, held.catalog)
        held = held.apply(ConversationUpdate("s", appends = listOf(TextAppend("a", 2, "!")))).conversation
        assertEquals(modes, held.catalog, "streaming keeps it")
        held = held.apply(ConversationUpdate("s", order = listOf("a"))).conversation
        assertEquals(modes, held.catalog, "a reorder keeps it")
        // A computer that sends none starts the watch with none.
        held = held.apply(ConversationUpdate("s", reset = true, items = listOf(text("a", "Hi")))).conversation
        assertEquals(Catalog(), held.catalog)
    }
}
