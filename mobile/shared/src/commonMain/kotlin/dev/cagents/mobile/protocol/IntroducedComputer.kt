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

private val NAME = Regex("$LABEL([.]$LABEL)*[.]?")
private val IPV6_GROUP = Regex("[0-9A-Fa-f]{1,4}")

/** Whether [text] is a DNS name or an IP address that may be another computer's. */
private fun isHost(text: String): Boolean {
    if (':' in text) return ipv6(text)?.let(::leadsOutIpv6) == true
    if (text.length > 253 || !NAME.matches(text)) return false
    val last = text.removeSuffix(".").substringAfterLast('.').lowercase()
    // What ends in a number is an address, if only a short or odd way to write one.
    if (last.all(Char::isDigit) || last.startsWith("0x")) return ipv4(text)?.let(::leadsOutIpv4) == true
    return last != "localhost"
}

/** The four parts of a plainly written IPv4 address. */
private fun ipv4(text: String): List<Int>? = text.split('.').takeIf { it.size == 4 }
    ?.map { part -> part.toIntOrNull()?.takeIf { it in 0..255 && it.toString() == part } ?: return null }

/** Not loopback, unspecified or link-local. */
private fun leadsOutIpv4(ipv4: List<Int>): Boolean = ipv4[0] != 0 && ipv4[0] != 127 && !(ipv4[0] == 169 && ipv4[1] == 254)

/** The eight groups of an IPv6 address, without a zone. */
private fun ipv6(text: String): List<Int>? {
    if ('.' in text) {
        // An IPv4 address at the end stands for two groups.
        val (a, b, c, d) = ipv4(text.substringAfterLast(':')) ?: return null
        return ipv6("${text.substringBeforeLast(':')}:${(a * 256 + b).toString(16)}:${(c * 256 + d).toString(16)}")
    }
    val halves = text.split("::").map { half ->
        if (half.isEmpty()) emptyList() else half.split(':').map { if (IPV6_GROUP.matches(it)) it.toInt(16) else return null }
    }
    val missing = 8 - halves.sumOf { it.size }
    return when (halves.size) {
        1 -> halves[0].takeIf { missing == 0 }
        2 -> if (missing > 0) halves[0] + List(missing) { 0 } + halves[1] else null
        else -> null
    }
}

/** Not loopback, unspecified or link-local, nor an IPv4 address that is. */
private fun leadsOutIpv6(ipv6: List<Int>): Boolean = when {
    ipv6[0] and 0xffc0 == 0xfe80 -> false
    ipv6.take(5).any { it != 0 } -> true
    ipv6[5] == 0xffff -> leadsOutIpv4(listOf(ipv6[6] shr 8, ipv6[6] and 0xff, ipv6[7] shr 8, ipv6[7] and 0xff))
    // `::`, `::1`, and the long retired way to write an IPv4 address.
    else -> ipv6[5] != 0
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

/** The `computers` event's data: all of them, as in [Welcome.computers]. */
@Serializable
internal data class IntroducedComputerList(
    @Serializable(with = IntroducedComputers::class)
    val computers: List<IntroducedComputer> = emptyList(),
)
