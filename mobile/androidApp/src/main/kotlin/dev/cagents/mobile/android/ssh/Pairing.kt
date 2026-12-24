package dev.cagents.mobile.android.ssh

import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.pairing.PairOutcome
import dev.cagents.mobile.pairing.PairingCode
import dev.cagents.mobile.pairing.PairingExchange
import dev.cagents.mobile.protocol.IntroducedComputer
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import java.io.IOException

/**
 * Pairs this phone with the computer that showed a [PairingCode]: connects
 * with the code's one-time key, trusting only the host key the code names,
 * asks the computer to authorize the phone's own key, and on success makes
 * that computer the one the app connects to. The computers it introduces
 * are added beside it.
 */
class Pairing(
    private val phoneKey: () -> PhoneKey,
    private val deviceName: () -> String,
    /** Changes the saved computers. */
    private val update: ((Computers) -> Computers) -> Unit,
    private val hostKeys: HostKeyStore,
) {
    /**
     * Runs the exchange, calling [onWaiting] once the computer is asking the
     * person. Cancelling it closes the connection, which withdraws the request.
     */
    suspend fun pair(code: PairingCode, onWaiting: () -> Unit): PairOutcome {
        val key = try {
            withContext(Dispatchers.IO) { phoneKey() }
        } catch (e: CancellationException) {
            throw e
        } catch (e: PhoneKeyUnusable) {
            return PairOutcome.Failed(e.message.orEmpty(), retry = false)
        } catch (e: Exception) {
            return PairOutcome.Failed("This phone couldn't load its key just now. Try again in a moment.", retry = true)
        }
        val channel = try {
            openSsh(
                SshTarget(
                    name = code.name,
                    hosts = code.hosts,
                    port = code.port,
                    user = code.user,
                    key = OneTimeKey(code.seed),
                    hostKeys = CodeHostKey(code),
                    // The one-time key's forced command runs whatever this says.
                    command = "cagents daemon bridge --pair",
                    unauthorized = {
                        ConnectFailure.Refused("${code.name} didn't accept this pairing code. It may have expired or been used: show a new one there.")
                    },
                ),
            )
        } catch (e: ConnectFailure) {
            return PairOutcome.Failed(e.message ?: "Couldn't reach ${code.name}.", retry = e.retry)
        }
        val outcome = try {
            PairingExchange.pair(channel, key.openSshKey, withContext(Dispatchers.IO) { deviceName() }, onWaiting)
        } catch (e: ConnectFailure) {
            PairOutcome.Failed(e.message ?: "The connection to ${code.name} was lost.")
        } catch (e: IOException) {
            PairOutcome.Failed("The connection to ${code.name} was lost. Show a new code there and try again.")
        } finally {
            // Disconnecting may write to the network.
            withContext(NonCancellable + Dispatchers.IO) { channel.close() }
        }
        if (outcome is PairOutcome.Paired) adopt(code)
        return outcome
    }

    /** Saves the computer, and shows it, its host key pinned for every address. */
    private fun adopt(code: PairingCode) = update { computers ->
        computers.pairedWith(code).also {
            // Before anything can connect to it.
            hostKeys.pin(it.current!!.hostKeyIds, code.hostKey, HostKeyStore.ED25519)
        }
    }

    /** Adds those the phone doesn't know of the computers [told] of by the one called [key]. */
    fun introduced(key: String, told: List<IntroducedComputer>) = update { computers ->
        computers.introducedBy(key, told).also { now ->
            // Before anything can connect to them.
            for (new in now.all - computers.all.toSet()) {
                hostKeys.pin(new.hostKeyIds, new.hostKeys.getValue(HostKeyStore.ED25519), HostKeyStore.ED25519)
            }
        }
    }
}

/**
 * These with the computer [code] is for, which shows: one the phone has is
 * brought up to date, keeping what the person set for it and all the phone
 * keeps for it; any other is added beside the rest.
 */
internal fun Computers.pairedWith(code: PairingCode): Computers {
    val known = all.firstOrNull(code::names)
    val paired = ConnectionSettings(
        hosts = code.hosts,
        port = code.port,
        user = code.user,
        command = known?.command ?: ConnectionSettings.DEFAULT_COMMAND,
        name = known?.name?.ifBlank { null } ?: code.name,
        hostKeys = mapOf(HostKeyStore.ED25519 to code.hostKey),
        paired = true,
        byCode = true,
    )
    return saving(paired, known)
}

/** The most computers the phone keeps that others told it of. */
private const val MAX_INTRODUCED = 32

/**
 * These and the computers [told] of by the one called [key], if it was paired
 * by its own code. One the phone knows stays as it is, and one the person
 * removed stays away.
 */
internal fun Computers.introducedBy(key: String, told: List<IntroducedComputer>): Computers {
    if (byKey(key)?.byCode != true) return this
    return told.fold(this) { computers, one ->
        if (one.hostKey in computers.removed || computers.all.any(one::mayBe)) return@fold computers
        // However many different ones it tells of over time.
        if (computers.all.count { it.paired && !it.byCode } >= MAX_INTRODUCED) return@fold computers
        val new = ConnectionSettings(
            hosts = one.hosts,
            port = one.port,
            user = one.user,
            name = one.name.filterNot(Char::isISOControl),
            hostKeys = mapOf(HostKeyStore.ED25519 to one.hostKey),
            paired = true,
        )
        computers.saving(new, show = false)
    }
}

/**
 * Whether this is [computer], by its host key, whatever the account. One set
 * up by hand whose Ed25519 key the phone hasn't seen is taken for it at the
 * same port and address: it is better left out than there twice.
 */
private fun IntroducedComputer.mayBe(computer: ConnectionSettings): Boolean {
    computer.hostKeys[HostKeyStore.ED25519]?.let { return it == hostKey }
    val addresses = computer.hosts.map { it.trim().lowercase() }.toSet()
    return computer.port == port && hosts.any { it.trim().lowercase() in addresses }
}

/**
 * Whether this code is for [computer], to the same account there. The host
 * key says so, whatever addresses or port the code lists. A code names the
 * computer's Ed25519 key: one known only by a key of another type may or may not
 * be it, so it isn't taken for it. One no key is known of, never connected to,
 * is known by its port and addresses.
 */
internal fun PairingCode.names(computer: ConnectionSettings): Boolean {
    if (!computer.isComplete || computer.user != user) return false
    computer.hostKeys[HostKeyStore.ED25519]?.let { return it == hostKey }
    if (computer.hostKeys.isNotEmpty()) return false
    val addresses = computer.hosts.map { it.trim().lowercase() }.toSet()
    return computer.port == port && hosts.any { it.trim().lowercase() in addresses }
}

/**
 * Trusts exactly the host key the code names, never one seen for the first
 * time, and offers only Ed25519 host keys so that its fingerprint applies.
 */
internal class CodeHostKey(private val code: PairingCode) : HostKeyCheck {
    override val ed25519Only get() = true

    override fun check(host: String, fingerprint: String, keyType: String): ConnectFailure? =
        if (keyType == HostKeyStore.ED25519 && fingerprint == code.hostKey) {
            null
        } else {
            // Not the computer that showed the code, perhaps another machine at that address.
            ConnectFailure.Refused(
                "The computer at $host isn't the one showing this code: its identity doesn't match. " +
                    "Check that this phone is on the computer's network or on Tailscale.",
            )
        }

    override fun preferred(host: String) = listOf(HostKeyStore.ED25519)
}
