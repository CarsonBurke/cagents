package dev.cagents.mobile

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.QuickFieldAnswer
import dev.cagents.mobile.protocol.ServerLine
import dev.cagents.mobile.protocol.decodeServerLine
import dev.cagents.mobile.protocol.encodeRequest
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue

class PushWireTest {
    @Test
    fun aComputerThatWakesThePhoneSaysWithWhichKey() {
        val line = """{"type":"welcome","api":1,"server_version":"0.3.0","features":["push_wake"],"push":{"vapid":"BKly"}}"""
        val welcome = assertIs<ServerLine.WelcomeLine>(decodeServerLine(line)).welcome
        assertTrue(welcome.supports(Feature.PushWake))
        assertEquals("BKly", welcome.push?.vapid)

        val older = assertIs<ServerLine.WelcomeLine>(decodeServerLine("""{"type":"welcome","api":1,"server_version":"0.2.0"}""")).welcome
        assertFalse(older.supports(Feature.PushWake))
        assertNull(older.push)
    }

    @Test
    fun aRequestNamesItselfAndItsQuickAnswers() {
        val line = """{"type":"event","event":"sessions","data":{"sessions":[{"id":"s1","activity":"waiting",""" +
            """"request":{"kind":"approval","summary":"Bash: ls","id":"r1","token":"tok","quick":[""" +
            """{"label":"Allow once","action":"allow","answers":[{"field":"scope","values":["once"]}]},""" +
            """{"label":"Deny","action":"deny","declines":true}]}}]}}"""
        val event = assertIs<ServerLine.EventLine>(decodeServerLine(line)).event
        val request = assertIs<Event.Sessions>(event).sessions.single().request!!
        assertEquals("r1", request.id)
        assertEquals("tok", request.token)
        assertEquals(
            listOf(
                QuickAnswer("Allow once", "allow", listOf(QuickFieldAnswer("scope", listOf("once")))),
                QuickAnswer("Deny", "deny", declines = true),
            ),
            request.quick,
        )
    }

    @Test
    fun registeringAndUnregisteringNameThePhonesKey() {
        val register = Json.parseToJsonElement(
            encodeRequest(7, Call.RegisterPush("SHA256:abc", "https://push.example/x", "BPub", "auth")),
        ).jsonObject
        assertEquals("notifications.register", register.op)
        assertEquals(
            mapOf("fingerprint" to "SHA256:abc", "endpoint" to "https://push.example/x", "p256dh" to "BPub", "auth" to "auth"),
            register.params.mapValues { it.value.jsonPrimitive.content },
        )
        // What addresses the phone stays out of logs.
        assertFalse("push.example" in Call.RegisterPush("SHA256:abc", "https://push.example/x", "BPub", "auth").toString())

        val unregister = Json.parseToJsonElement(encodeRequest(8, Call.UnregisterPush("SHA256:abc"))).jsonObject
        assertEquals("notifications.unregister", unregister.op)
        assertEquals("SHA256:abc", unregister.params["fingerprint"]!!.jsonPrimitive.content)
    }
}
