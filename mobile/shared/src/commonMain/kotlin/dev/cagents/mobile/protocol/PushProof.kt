package dev.cagents.mobile.protocol

import kotlin.io.encoding.Base64

/**
 * What the phone signs to register or unregister its push endpoint, so a
 * computer takes the registration only from the paired phone it names, and
 * only on this connection: SSH strings (a big-endian u32 length, then the
 * bytes) of a purpose, the welcome's [PushOffer.challenge], the phone's key
 * fingerprint and, to register, the endpoint and its keys as sent. See
 * docs/mobile-api.md.
 */
object PushProof {
    private val BASE64URL = Base64.UrlSafe.withPadding(Base64.PaddingOption.ABSENT_OPTIONAL)

    /** The challenge's length, in bytes. */
    const val CHALLENGE_BYTES = 32

    /** The welcome's challenge, or null when it isn't one. */
    fun challenge(encoded: String): ByteArray? =
        runCatching { BASE64URL.decode(encoded) }.getOrNull()?.takeIf { it.size == CHALLENGE_BYTES }

    fun register(challenge: ByteArray, phone: String, endpoint: String, p256dh: String, auth: String): ByteArray =
        strings("cagents-push-register-v1".encodeToByteArray(), challenge, phone.encodeToByteArray(),
            endpoint.encodeToByteArray(), p256dh.encodeToByteArray(), auth.encodeToByteArray())

    fun unregister(challenge: ByteArray, phone: String): ByteArray =
        strings("cagents-push-unregister-v1".encodeToByteArray(), challenge, phone.encodeToByteArray())

    /** An Ed25519 [signature] as the computer reads it: an SSH signature blob, base64url. */
    fun ed25519(signature: ByteArray): String {
        require(signature.size == 64) { "An Ed25519 signature is 64 bytes" }
        return BASE64URL.encode(strings("ssh-ed25519".encodeToByteArray(), signature))
    }

    private fun strings(vararg parts: ByteArray): ByteArray {
        val out = ByteArray(parts.sumOf { 4 + it.size })
        var at = 0
        for (part in parts) {
            val size = part.size
            out[at] = (size ushr 24).toByte()
            out[at + 1] = (size ushr 16).toByte()
            out[at + 2] = (size ushr 8).toByte()
            out[at + 3] = size.toByte()
            part.copyInto(out, at + 4)
            at += 4 + size
        }
        return out
    }
}
