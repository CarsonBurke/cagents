package dev.cagents.mobile

import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.firstMessage
import dev.cagents.mobile.client.shortStarter
import dev.cagents.mobile.client.showsBeginning
import dev.cagents.mobile.client.startingTask
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** The headings the desktop's rows give (`Runtime::delivery_heading`), so phone and desktop agree. */
class DeliveryHeadingTest {
    private fun heading(kind: DeliveryKind, from: String = "", sender: String = "", summary: String = "", body: String = "") =
        ItemBody.Delivery(delivery = kind, from = from, sender = sender, summary = summary, body = body).heading()

    @Test
    fun namesWhoSentItFirst() {
        assertEquals("Message from tester: Suite passes", heading(DeliveryKind.Message, "tester", "a3d7ff73", "Suite passes"))
        assertEquals("Report from Review: Done", heading(DeliveryKind.Report, "Review", summary = "Done"))
        assertEquals("Message from tester", heading(DeliveryKind.Message, "tester", "a3d7ff73"))
    }

    @Test
    fun anUnnamedSenderIsDescribedByItsSummary() {
        assertEquals("Agent \"Review\" finished", heading(DeliveryKind.Report, summary = "Agent \"Review\" finished"))
        assertEquals("Message from another agent", heading(DeliveryKind.Message, sender = "a3d7ff73-35a8-4f99"))
        assertEquals("Report from another agent", heading(DeliveryKind.Report))
    }

    /** Oh My Pi addresses an agent by its name. */
    @Test
    fun aNameThatIsAlsoTheAddressIsKept() {
        assertEquals("Message from Researcher", heading(DeliveryKind.Message, "Researcher", "Researcher"))
        assertEquals("Message from a3d7ff73", heading(DeliveryKind.Message, "a3d7ff73", "a3d7ff73"))
        val unnamed = ItemBody.Delivery(DeliveryKind.Message, from = "Researcher", sender = "Researcher", body = "Done.")
        assertEquals("Message from Researcher", unnamed.heading(mapOf("Researcher" to "")))
    }

    @Test
    fun anUnnamedSenderTheConversationListsIsNamed() {
        val agents = mapOf("t1" to "Check the links", "t2" to "")
        fun report(sender: String, from: String = "", summary: String = "") =
            ItemBody.Delivery(DeliveryKind.Report, from = from, sender = sender, summary = summary, body = "Done.").heading(agents)
        assertEquals("Report from Check the links", report("t1"))
        assertEquals("Report from Check the links", report("t1", from = "t1"))
        assertEquals("Report from tester", report("t1", from = "tester"))
        assertEquals("Links checked", report("t1", summary = "Links checked"))
        assertEquals("Report from another agent", report("t2"))
        assertEquals("Report from another agent", report("t3"))
    }

    @Test
    fun aSummaryThatRepeatsTheBodyIsLeftOut() {
        assertEquals("Message from tester", heading(DeliveryKind.Message, "tester", summary = "Suite passes", body = "Suite passes\n"))
        assertEquals("Message from tester: Suite passes", heading(DeliveryKind.Message, "tester", summary = "Suite passes", body = "All 12."))
    }

    @Test
    fun onlyAReportedOutcomeIsAFailure() {
        fun fails(summary: String, kind: DeliveryKind = DeliveryKind.Notice, from: String = "", body: String = "") =
            ItemBody.Delivery(kind, from = from, summary = summary, body = body).reportsFailure
        assertTrue(fails("Agent \"Review\" failed"))
        assertTrue(fails("Workflow \"Build\" failed", DeliveryKind.Report))
        assertTrue(fails("Run the tests · failed (exit 2)"))
        assertTrue(fails("Background command failed"))
        assertFalse(fails("Agent \"Review\" finished", body = "One test failed"))
        assertFalse(fails("Agent failed to start"))
        assertFalse(fails("Run the tests · finished"))
        assertFalse(fails("Agent \"Review\" failed", DeliveryKind.Message))
        assertFalse(fails("Agent \"Review\" failed", DeliveryKind.Report, from = "Teammate"))
        assertFalse(fails("Run the tests · failed", DeliveryKind.Report))
        assertFalse(fails("Monitor event: the tests · failed"))
    }

    private val task = ItemBody.Delivery(DeliveryKind.Message, from = "Tidy the release notes and links", sender = "a3d7ff73", body = "Check every link.")

    private fun chat(vararg bodies: ItemBody, state: ConversationState = ConversationState()) = Conversation(
        "s", state,
        bodies.mapIndexed { at, body -> Item("$at", if (at % 2 == 0) Role.User else Role.Assistant, body) },
        loaded = true,
    )

    /** #12222: the start of a chat another chat started was taken for history that failed to load. */
    @Test
    fun theTaskThatStartedAChatSaysSo() {
        val chat = chat(task, ItemBody.Text("All fine."), task)
        assertEquals("0", chat.startingTask?.id)
        assertTrue(chat.showsBeginning)
        // Alone, its row says it already.
        assertFalse(chat(task, ItemBody.Text("All fine.")).showsBeginning)
        val heading = task.heading(started = true)
        assertEquals("Started by Tidy the release notes and links", heading)
        assertEquals("Started by Tidy the release no…", shortStarter(heading))
        assertEquals("Started by tester", shortStarter("Started by tester"))
        val question = chat(task.copy(summary = "Which links?"))
        assertNull(question.startingTask)
        assertFalse(question.showsBeginning)
    }

    @Test
    fun aChatBeginsOnlyWhereNothingComesBefore() {
        assertNull(chat(task, state = ConversationState(hasEarlier = true)).firstMessage)
        assertNull(chat(task, state = ConversationState(loadingEarlier = true)).firstMessage)
        assertFalse(chat(ItemBody.Delivery(DeliveryKind.Notice, summary = "Earlier messages are not shown"), task, task).showsBeginning)
        val asked = ItemBody.Text("Look here")
        assertFalse(chat(asked, ItemBody.Text("Done")).showsBeginning)
        assertTrue(chat(asked, ItemBody.Text("Done"), asked).showsBeginning)
    }

    @Test
    fun aNoticeIsItsOwnSummary() {
        assertEquals("Compacted", heading(DeliveryKind.Notice, from = "x", summary = "Compacted"))
        assertEquals("Background work changed state", heading(DeliveryKind.Notice))
        assertEquals("Background work changed state", heading(DeliveryKind.Unknown))
    }
}
