package dev.cagents.mobile

import dev.cagents.mobile.client.timeWorked
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.ToolStatus
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.longOrNull

/**
 * Holds the phone to crates/mobile-api/fixtures/worked-time.json, the cases the desktop's own test counts too
 * (`waits_are_no_work_here_or_on_the_phone` in crates/cagents-ui/src/app/chat_ui/time_worked.rs).
 */
class TimeWorkedTest {
    @Test
    fun waitsAreNoWorkHereOrOnTheDesktop() {
        val cases = Json.parseToJsonElement(File(System.getProperty("cagents.workedTimeFixture")).readText()).jsonArray.map { it.jsonObject }
        assertTrue(cases.isNotEmpty())
        for (case in cases) {
            val items = case.getValue("items").jsonArray.mapIndexed { at, item -> item(at, item.jsonObject) }
            val answer = if (case.getValue("answered").jsonPrimitive.boolean) items.last() else null
            assertEquals(
                case.getValue("worked").jsonPrimitive.longOrNull,
                timeWorked(if (answer == null) items else items.dropLast(1), answer),
                case.getValue("name").jsonPrimitive.content,
            )
        }
    }

    private fun item(at: Int, said: JsonObject): Item {
        val (role, body) = says(said.getValue("is").jsonPrimitive.content)
        return Item("i$at", role, body, startedAt = said["start"]?.jsonPrimitive?.long, at = said["at"]?.jsonPrimitive?.long)
    }

    private fun says(what: String): Pair<Role, ItemBody> = when (what) {
        "prompt" -> Role.User to ItemBody.Text("Words")
        "words" -> Role.Assistant to ItemBody.Text("Words")
        "narration" -> Role.Assistant to ItemBody.Text("Words", commentary = true)
        "thought" -> Role.Assistant to ItemBody.Text("Words", thinking = true)
        "command" -> Role.Assistant to ItemBody.Command(command = "cargo test", action = CommandAction.Run, status = ToolStatus.Succeeded)
        "question" -> Role.Assistant to ItemBody.Tool("AskUserQuestion", status = ToolStatus.Succeeded)
        "report" -> Role.User to ItemBody.Delivery(DeliveryKind.Report, sender = "survey", summary = "Agent \"Survey\" finished", body = "Done")
        "carried-on" -> Role.User to ItemBody.Delivery(DeliveryKind.Notice, summary = "Carried on now that there is usage again")
        "system-message" -> Role.System to ItemBody.Delivery(DeliveryKind.Message, from = "tester", body = "Done")
        "system-report" -> Role.System to ItemBody.Delivery(DeliveryKind.Report, sender = "survey", summary = "Agent \"survey\" finished", body = "Done")
        "system-agent-ended" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, sender = "survey", summary = "Agent \"survey\" was stopped")
        "system-command-ended" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, summary = "cargo test · failed (exit 1)", body = "Output")
        "compacted" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, summary = "Context compacted")
        "stopped" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, summary = "You stopped this turn")
        "stopped-by-agent" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, from = "Lead", summary = "Lead stopped this turn")
        "cut-short" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, summary = "This reply was cut short for your next message")
        "failed" -> Role.System to ItemBody.Delivery(DeliveryKind.Notice, from = "provider-error:claude", summary = "Claude couldn't answer", body = "You've hit your limit")
        else -> error("no item is $what")
    }
}
