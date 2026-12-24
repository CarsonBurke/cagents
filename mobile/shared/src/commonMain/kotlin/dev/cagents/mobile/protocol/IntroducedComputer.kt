package dev.cagents.mobile.protocol

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonTransformingSerializer
import kotlinx.serialization.json.decodeFromJsonElement

/** Another of the person's computers that lets this phone in, by the name saved on the one telling of it. */
@Serializable
data class IntroducedComputer(
    val name: String,
    val user: String,
    val port: Int,
    /** Its Ed25519 host key's fingerprint, `SHA256:…` as `ssh-keygen -lf` prints it. */
    @SerialName("host_key") val hostKey: String,
    /** Its addresses, in the order to try them. */
    val hosts: List<String>,
) {
    /** Whether it is within the limits docs/mobile-api.md sets. */
    internal val wellFormed: Boolean
        get() = user.isNotBlank() && user.none(Char::isISOControl) &&
            port in 1..65535 &&
            FINGERPRINT.matches(hostKey) &&
            hosts.size in 1..MAX_HOSTS && hosts.all(::isHost)
}

private const val MAX_HOSTS = 16
private val FINGERPRINT = Regex("SHA256:[A-Za-z0-9+/]{43}")
private const val LABEL = "[A-Za-z0-9_]([A-Za-z0-9_-]{0,61}[A-Za-z0-9_])?"

/** A DNS name, or an IPv4 address, which reads like one. */
private val NAME = Regex("$LABEL([.]$LABEL)*[.]?")
private val IPV4 = Regex("[0-9]{1,3}([.][0-9]{1,3}){3}")
private val IPV6_GROUP = Regex("[0-9A-Fa-f]{1,4}")

private fun isHost(text: String): Boolean = if (':' in text) isIpv6(text) else text.length <= 253 && NAME.matches(text)

/** Eight groups, or fewer around one `::`; an IPv4 address at the end stands for two. */
private fun isIpv6(text: String): Boolean {
    val halves = text.split("::")
    val groups = halves.filter(String::isNotEmpty).flatMap { it.split(':') }
    val last = groups.lastOrNull() ?: return false
    val endsInIpv4 = IPV4.matches(last) && text.endsWith(last)
    if (!groups.dropLast(if (endsInIpv4) 1 else 0).all(IPV6_GROUP::matches)) return false
    val count = groups.size + if (endsInIpv4) 1 else 0
    return if (halves.size == 1) count == 8 else halves.size == 2 && count < 8
}

/** Leaves out each computer that isn't well formed, rather than failing the rest or the connection. */
internal object IntroducedComputers :
    JsonTransformingSerializer<List<IntroducedComputer>>(ListSerializer(IntroducedComputer.serializer())) {
    private const val MAX_COMPUTERS = 32

    override fun transformDeserialize(element: JsonElement): JsonElement = JsonArray(
        (element as? JsonArray).orEmpty()
            .filter { one -> runCatching { WireJson.decodeFromJsonElement<IntroducedComputer>(one) }.getOrNull()?.wellFormed == true }
            .take(MAX_COMPUTERS),
    )
}
