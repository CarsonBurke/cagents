package dev.cagents.mobile.android

import dev.cagents.mobile.android.ssh.OneTimeKey
import dev.cagents.mobile.protocol.PushProof
import kotlin.test.Test
import kotlin.test.assertEquals

/** The worked example in docs/mobile-api.md, which the computer's tests check too. */
class PushProofTest {
    private val key = OneTimeKey(ByteArray(32) { it.toByte() })
    private val challenge = PushProof.challenge("oKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr8")!!

    @Test
    fun thePhoneSignsWhatTheComputerChecks() {
        assertEquals("SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg", key.fingerprint)
        val register = PushProof.register(
            challenge,
            key.fingerprint,
            "https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG",
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "BTBZMqHH6r4Tts7J_aSIgg",
        )
        assertEquals(
            "AAAAC3NzaC1lZDI1NTE5AAAAQMrOBiS3PRPJJ3sOSSCu0l0DKHXiu955AiGXOe35oHowDpgXTP0MUbrxldbJ7lY6sR_01S7YaITspxO3-g01fwU",
            PushProof.ed25519(key.sign(register)),
        )
        assertEquals(
            "AAAAC3NzaC1lZDI1NTE5AAAAQBcaHcZrBaMongbVk6AkH0ScqsaNYGs5LoTbs_DIDIf9pZy2f1qJS6a8lgVM98tyxJN4uyoNW2YWkGpo4wPJaAc",
            PushProof.ed25519(key.sign(PushProof.unregister(challenge, key.fingerprint))),
        )
    }
}
