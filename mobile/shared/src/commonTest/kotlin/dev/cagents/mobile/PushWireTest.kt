package dev.cagents.mobile

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.PushProof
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
        val line = """{"type":"welcome","api":1,"server_version":"0.3.0","features":["push_wake"],"push":{"vapid":"BKly","challenge":"oKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr8"}}"""
        val welcome = assertIs<ServerLine.WelcomeLine>(decodeServerLine(line)).welcome
        assertTrue(welcome.supports(Feature.PushWake))
        assertEquals("BKly", welcome.push?.vapid)
        assertEquals(PushProof.CHALLENGE_BYTES, PushProof.challenge(welcome.push!!.challenge!!)?.size)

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
            encodeRequest(7, Call.RegisterPush("SHA256:abc", "https://push.example/x", "BPub", "auth", "sig")),
        ).jsonObject
        assertEquals("notifications.register", register.op)
        assertEquals(
            mapOf(
                "phone" to "SHA256:abc",
                "endpoint" to "https://push.example/x",
                "p256dh" to "BPub",
                "auth" to "auth",
                "signature" to "sig",
            ),
            register.params.mapValues { it.value.jsonPrimitive.content },
        )
        // What addresses the phone stays out of logs.
        assertFalse("push.example" in Call.RegisterPush("SHA256:abc", "https://push.example/x", "BPub", "auth", "sig").toString())

        val unregister = Json.parseToJsonElement(encodeRequest(8, Call.UnregisterPush("SHA256:abc", "sig"))).jsonObject
        assertEquals("notifications.unregister", unregister.op)
        assertEquals(
            mapOf("phone" to "SHA256:abc", "signature" to "sig"),
            unregister.params.mapValues { it.value.jsonPrimitive.content },
        )
    }

    @Test
    fun theProofIsTheDocumentedSequenceOfStrings() {
        val challenge = PushProof.challenge("oKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr8")!!
        val proof = PushProof.register(
            challenge,
            "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg",
            "https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG",
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "BTBZMqHH6r4Tts7J_aSIgg",
        )
        assertEquals(
            "00000018636167656e74732d707573682d72656769737465722d763100000020a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf000000325348413235363a6c626d736f41307949456345695644526e4d57757a6d2b6e562b335a4545705649555271466f65537370670000003768747470733a2f2f66636d2e676f6f676c65617069732e636f6d2f66636d2f73656e642f64534851395a445632776b3a4150413931624700000057424356787372374e5f654e6756527176487444307a545a734563362d56562d4a764c65786871557a4f526378614f7a69362d41595758765442486d34626a79506a7337566438705a4748365352706b4e746f4941697734000000164254425a4d714848367234547473374a5f6153496767",
            proof.joinToString("") { (it.toInt() and 0xff).toString(16).padStart(2, '0') },
        )
        // Anything but 32 bytes isn't a challenge.
        assertNull(PushProof.challenge("oKGi"))
        assertNull(PushProof.challenge("not base64!"))
    }
}
