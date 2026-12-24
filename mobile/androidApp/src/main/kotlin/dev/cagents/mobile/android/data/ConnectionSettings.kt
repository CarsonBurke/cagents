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
    /**
     * What to call the computer: from its pairing code, or for one set up by
     * hand what it calls itself once it answers, until the person changes it.
     */
    val name: String = "",
    /**
     * What everything the phone keeps for this computer goes under. It
     * stands for one account on the computer with one host key, whatever its
     * name and addresses. Empty until it is saved; see [Computers].
     */
    val key: String = "",
    /**
     * The computer's host keys the person trusted or a pairing code named,
     * by type. They are what tells it from another computer, and stay when
     * the pins that let the phone connect are forgotten.
     */
    val hostKeys: Map<String, String> = emptyMap(),
    /**
     * Whether its trusted host keys are its own. The one computer from before
     * there could be several shares none, and its keys are kept by address
     * alone. Two computers can have the same address on different networks.
     */
    val ownPins: Boolean = false,
    /** Whether its host key came from a pairing code or a computer paired by one, rather than being trusted on first use. */
    val paired: Boolean = name.isNotEmpty(),
    /** Whether this phone was paired with it by its own code, so that it may introduce the person's others. */
    val byCode: Boolean = false,
    /** The address it last answered at; empty before it has. */
    val reachedAt: String = "",
) {
    /** The preferred address. */
    val host: String get() = hosts.firstOrNull().orEmpty()

    /** Its addresses, the one that worked last first. */
    val hostsToTry: List<String> get() = hosts.sortedByDescending { it == reachedAt }

    /** How to refer to the computer. */
    val label: String get() = name.ifBlank { host }

    val isComplete: Boolean get() = hosts.isNotEmpty() && user.isNotBlank() && port in 1..65535

    /** Which pinned host key applies to [host]. */
    fun hostKeyId(host: String): String = (if (ownPins) "$computerId/" else "") + addressId(host)

    private fun addressId(host: String) = "${host.trim().lowercase()}:$port"

    val hostKeyIds: List<String> get() = hosts.map(::hostKeyId)

    /**
     * The [hostKeyIds], but for those [besides], where a key other than this
     * computer's own is [trusted]: the person is asked before it is taken
     * for this computer.
     */
    fun strangers(besides: List<String>, trusted: (hostKeyId: String) -> Pair<String, String>?): List<String> =
        (hostKeyIds - besides.toSet()).filter { id -> trusted(id)?.let { (type, key) -> hostKeys[type] != key } == true }

    /**
     * Whether [other] is the same computer, so what it sends belongs to
     * both. Another name, or addresses in another order, doesn't make it
     * another computer.
     */
    fun sameComputer(other: ConnectionSettings): Boolean = computer == other.computer

    /** Which computer and account these are; [reach] until it is saved. */
    val computer: String get() = key.ifEmpty { reach }

    /** Its addresses, account and command, which name a computer before it is saved. */
    val reach: String get() = (hosts.map(::addressId).distinct().sorted() + user + command).joinToString("\u0000")

    /** [computer] as a short name that fits in a notification tag, a link or a push registration. */
    val computerId: String get() = idOf(computer)

    /** The preferences its notifications' state is in: the one computer from before there could be several keeps its own. */
    val pushFile: String get() = if (ownPins) "push-$computerId" else "push"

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
