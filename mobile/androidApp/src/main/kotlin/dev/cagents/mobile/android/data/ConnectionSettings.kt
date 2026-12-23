package dev.cagents.mobile.android.data

import java.security.MessageDigest

/** Where a computer is and how to start the bridge there. */
data class ConnectionSettings(
    /**
     * The computer's addresses, in the order to try them. A pairing code
     * gives its Tailscale name and address first, then local ones.
     */
    val hosts: List<String> = emptyList(),
    val port: Int = 22,
    val user: String = "",
    /**
     * The remote command. A key restricted with `command=` in
     * authorized_keys runs that command whatever this says.
     */
    val command: String = DEFAULT_COMMAND,
    /** What to call the computer, from its pairing code; empty when set up by hand. */
    val name: String = "",
    /**
     * What everything the phone keeps for this computer goes under: the
     * [reach] it was first saved with, so it stays the same computer when its
     * addresses change. Empty until it is saved; see [Computers].
     */
    val key: String = "",
    /**
     * Whether its trusted host keys are its own. The one computer from before
     * there could be several shares none, and its keys are kept by address
     * alone. Two computers can have the same address on different networks.
     */
    val ownPins: Boolean = false,
) {
    /** The preferred address. */
    val host: String get() = hosts.firstOrNull().orEmpty()

    /** How to refer to the computer. */
    val label: String get() = name.ifBlank { host }

    val isComplete: Boolean get() = hosts.isNotEmpty() && user.isNotBlank() && port in 1..65535

    /** Which pinned host key applies to [host]. */
    fun hostKeyId(host: String): String = (if (ownPins) "$computerId/" else "") + addressId(host)

    private fun addressId(host: String) = "${host.trim().lowercase()}:$port"

    val hostKeyIds: List<String> get() = hosts.map(::hostKeyId)

    /**
     * Whether [other] reaches the same computer, the same way: what it
     * sends belongs to both. Trying the same addresses in another order,
     * or renaming it, doesn't make it another computer.
     */
    fun sameComputer(other: ConnectionSettings): Boolean = computer == other.computer

    /** Which computer and account these settings reach, whatever order its addresses are in. */
    val computer: String get() = key.ifEmpty { reach }

    /** Its addresses, account and command, which name a computer before it is saved. */
    val reach: String get() = (hosts.map(::addressId).distinct().sorted() + user + command).joinToString("\u0000")

    /** [computer] as a short name that fits in a notification tag, a link or a push registration. */
    val computerId: String get() = idOf(computer)

    companion object {
        const val DEFAULT_COMMAND = "cagents daemon bridge --mobile"

        /** A hash of [computer], a [ConnectionSettings.computer]. */
        fun idOf(computer: String): String = MessageDigest.getInstance("SHA-256")
            .digest(computer.toByteArray())
            .joinToString("") { "%02x".format(it) }
            .take(32)

        /**
         * The addresses as saved: [hosts], one per line, or, from before
         * there could be several, the single [host].
         */
        fun storedHosts(hosts: String?, host: String?): List<String> =
            (hosts ?: host).orEmpty().lines().map(String::trim).filter(String::isNotEmpty)

        /** Addresses as typed: separated by commas or spaces. */
        fun parseHosts(text: String): List<String> =
            text.split(',', ' ', '\n').map(String::trim).filter(String::isNotEmpty).distinct()
    }
}
