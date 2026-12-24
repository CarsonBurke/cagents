package dev.cagents.mobile.android.ssh

import android.system.ErrnoException
import android.system.OsConstants
import com.hierynomus.sshj.key.KeyAlgorithms
import com.hierynomus.sshj.userauth.certificate.Certificate
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.client.AllFailed
import dev.cagents.mobile.client.BridgeTransport
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.LineChannel
import dev.cagents.mobile.client.firstToSucceed
import dev.cagents.mobile.client.mostTelling
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import net.schmizz.sshj.DefaultConfig
import net.schmizz.sshj.SSHClient
import net.schmizz.sshj.common.KeyType
import net.schmizz.sshj.connection.channel.direct.Session
import net.schmizz.sshj.transport.TransportException
import net.schmizz.sshj.transport.compression.DelayedZlibCompression
import net.schmizz.sshj.transport.compression.NoneCompression
import net.schmizz.sshj.transport.verification.HostKeyVerifier
import net.schmizz.sshj.userauth.UserAuthException
import net.schmizz.sshj.userauth.keyprovider.KeyProvider
import java.io.BufferedReader
import java.io.FilterInputStream
import java.io.IOException
import java.io.InputStreamReader
import java.io.OutputStream
import java.net.ConnectException
import java.net.NoRouteToHostException
import java.net.SocketTimeoutException
import java.net.UnknownHostException
import java.security.PrivateKey
import java.security.PublicKey
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.TimeMark
import kotlin.time.TimeSource

/**
 * Loads the phone's key for each connection, failing in a way that tells the
 * person what to do. A key that can't be used stops connecting until they
 * make a new one. Any other failure may pass, such as the Keystore before the
 * phone is first unlocked, so connecting goes on trying; but after [patience]
 * of them in a row it stops too, pointing to Settings, which can try again or
 * make a new key.
 */
internal class KeyForConnecting<K>(private val load: () -> K, private val patience: Int = 3) {
    private val failures = AtomicInteger()

    fun get(): K = try {
        load().also { failures.set(0) }
    } catch (e: PhoneKeyUnusable) {
        throw ConnectFailure.Refused(e.message.orEmpty())
    } catch (e: Exception) {
        if (failures.incrementAndGet() >= patience) {
            throw ConnectFailure.Refused("This phone couldn't load its key. Try again in Settings.")
        }
        throw ConnectFailure.Network("This phone couldn't load its key just now.", e)
    }
}

/**
 * Reaches the bridge by SSH: authenticates with the [PhoneKey], checks the
 * computer's host key against the one pinned for it, and runs the bridge as
 * the remote command, its standard input and output carrying the API.
 */
class SshBridgeTransport(
    phoneKey: () -> PhoneKey,
    private val settings: () -> ConnectionSettings,
    private val hostKeys: HostKeyStore,
    /** The computer let the phone in at this one of its addresses. */
    private val onReached: (host: String) -> Unit,
) : BridgeTransport {
    private val phoneKey = KeyForConnecting(phoneKey)

    override suspend fun open(): LineChannel {
        val target = settings()
        if (!target.isComplete) throw ConnectFailure.Refused("Enter your computer's address in Settings.")
        return openSsh(
            SshTarget(
                name = target.label,
                hosts = target.hostsToTry,
                port = target.port,
                user = target.user,
                key = phoneKey.get(),
                hostKeys = StoredHostKeys(hostKeys, target),
                command = target.command,
                // A computer named by its pairing code was paired; one set up by hand has no name.
                paired = target.name.isNotBlank(),
                unauthorized = { host ->
                    ConnectFailure.Unauthorized(
                        "${target.user}@$host didn't accept this phone's key. " +
                            "Pair again from the computer, or add the key to ~/.ssh/authorized_keys there, as Settings shows.",
                    )
                },
                onReached = onReached,
            ),
        )
    }
}

/** How to recognize the computer. */
internal interface HostKeyCheck {
    /** Null to accept the key [host] presented; otherwise why it isn't accepted. */
    fun check(host: String, fingerprint: String, keyType: String): ConnectFailure?

    /** The host key algorithms to ask [host] for first. */
    fun preferred(host: String): List<String>

    /** Whether to offer only `ssh-ed25519` host keys, so that an Ed25519 fingerprint applies. */
    val ed25519Only: Boolean get() = false
}

/** The keys trusted in the [HostKeyStore]. */
private class StoredHostKeys(private val store: HostKeyStore, private val target: ConnectionSettings) : HostKeyCheck {
    override fun check(host: String, fingerprint: String, keyType: String): ConnectFailure? {
        val pinned = store.pinned(target.hostKeyId(host))
        return when {
            pinned == null -> ConnectFailure.UnknownHostKey(fingerprint, keyType, host)
            pinned != fingerprint -> ConnectFailure.HostKeyChanged(fingerprint, pinned, host)
            else -> null
        }
    }

    // At an address new to it, a computer is recognized by a key it is known by, if it is asked for that one.
    override fun preferred(host: String) =
        (store.pinnedType(target.hostKeyId(host))?.let(::listOf) ?: target.hostKeys.keys.sorted()).flatMap(::hostKeyAlgorithms)
}

/**
 * The host key algorithms that present a key of [keyType]. An RSA key's
 * type is `ssh-rsa`, but that algorithm signs with SHA-1, which OpenSSH
 * 8.8 and later no longer offers; asked for it alone, the computer would
 * present another of its keys instead.
 */
internal fun hostKeyAlgorithms(keyType: String): List<String> =
    if (keyType == "ssh-rsa") listOf("rsa-sha2-512", "rsa-sha2-256", "ssh-rsa") else listOf(keyType)

internal class SshTarget(
    /** What to call the computer in messages. */
    val name: String,
    /** Tried in order, each given a head start; see [firstToSucceed]. */
    val hosts: List<String>,
    val port: Int,
    val user: String,
    val key: SigningKey,
    val hostKeys: HostKeyCheck,
    val command: String,
    /** The failure when [host] refuses [key]. */
    val unauthorized: (host: String) -> ConnectFailure,
    /** Whether [hosts] came from a pairing code, local network addresses among them; see [mostTelling]. */
    val paired: Boolean = false,
    /** Told the host whose connection is used. */
    val onReached: (host: String) -> Unit = {},
)

/** How long a preferred address has before the next one is tried as well. */
private val ADDRESS_HEAD_START = 1_500.milliseconds
private const val KEEPALIVE_SECONDS = 20

/**
 * How much the phone holds of what it has yet to send; Linux doubles it for
 * its own accounting. Left to itself it takes in a whole photo at once, and
 * then nothing tells one still leaving over a slow link from one that is
 * stuck. This much leaves within a keepalive's deadline at 10 KB/s.
 */
private const val SEND_BUFFER_BYTES = 48 * 1024

/** How much of a line is written at a time, each showing that the network takes it. */
private const val WRITE_BYTES = 16 * 1024

/**
 * Connects to the first of the target's hosts to answer with an acceptable
 * host key, authenticates there, and runs its command.
 */
internal suspend fun openSsh(target: SshTarget): LineChannel {
    // Set once the channel exists, outside the IO context: a cancellation as
    // that context returns discards its result, and the channel with it, so
    // it is closed here rather than left connected.
    var made: SshLineChannel? = null
    try {
        return withContext(Dispatchers.IO) {
            // Everything here may touch the network, disconnecting included,
            // which Android refuses on the main thread.
            val client = try {
                firstToSucceed(target.hosts, ADDRESS_HEAD_START, discard = { it.disconnectQuietly() }) { host ->
                    connect(target, host)
                }
            } catch (e: AllFailed) {
                throw mostTelling(e.failures, target.name, target.hosts, target.paired)
            }
            try {
                blocking(client) {
                    val host = client.remoteHostname
                    try {
                        client.authPublickey(target.user, SigningKeyProvider(target.key))
                    } catch (e: UserAuthException) {
                        throw target.unauthorized(host)
                    }
                    client.connection.keepAlive.keepAliveInterval = KEEPALIVE_SECONDS
                    val session = client.startSession()
                    SshLineChannel(client, session.exec(target.command)).also {
                        made = it
                        target.onReached(host)
                    }
                }
            } catch (e: Throwable) {
                made?.close() ?: client.disconnectQuietly()
                made = null
                throw when (e) {
                    is CancellationException, is ConnectFailure -> e
                    is Exception -> ConnectFailure.Network(describeConnectFailure(e, client.remoteHostname, target.port), e)
                    else -> e
                }
            }
        }
    } catch (e: CancellationException) {
        made?.let { withContext(NonCancellable + Dispatchers.IO) { it.close() } }
        throw e
    }
}

/** A connected client whose host key [HostKeyCheck] accepted, not yet authenticated. */
private suspend fun connect(target: SshTarget, host: String): SSHClient {
    val verifier = CheckingVerifier(target.hostKeys)
    val client = SSHClient(configFor(target.key, target.hostKeys.ed25519Only))
    client.addHostKeyVerifier(verifier)
    client.connectTimeout = 10_000
    // Bounds every read, including waiting for the server's banner. sshj's
    // reader carries on past a read timeout once connected, so it doesn't
    // limit how long the connection stays idle.
    client.timeout = 15_000
    try {
        blocking(client) {
            client.connect(host, target.port)
            client.socket.sendBufferSize = SEND_BUFFER_BYTES
        }
    } catch (e: CancellationException) {
        // Cancelled even as it connected: nobody else will close it.
        client.disconnectQuietly()
        throw e
    } catch (e: TransportException) {
        client.disconnectQuietly()
        throw verifier.failure ?: ConnectFailure.Network(describeConnectFailure(e, host, target.port), e, host.takeIf { isRefusal(e) })
    } catch (e: Exception) {
        client.disconnectQuietly()
        throw ConnectFailure.Network(describeConnectFailure(e, host, target.port), e, host.takeIf { isRefusal(e) })
    }
    return client
}

/**
 * Runs blocking sshj [work] off the main thread. Socket I/O ignores
 * interrupts, so a cancellation disconnects [client] to end it.
 */
private suspend fun <T> blocking(client: SSHClient, work: () -> T): T = coroutineScope {
    val running = async(Dispatchers.IO) { work() }
    try {
        running.await()
    } catch (e: CancellationException) {
        client.disconnectQuietly()
        throw e
    }
}

private fun SSHClient.disconnectQuietly() {
    runCatching { disconnect() }
}

internal fun describeConnectFailure(e: Throwable, host: String, port: Int): String {
    val address = "$host:$port"
    // The first known kind in the chain: on Android a refused connection's
    // root cause is the system's ErrnoException, under a ConnectException.
    val known = generateSequence(e) { it.cause }.firstOrNull {
        it is UnknownHostException || it is ConnectException || it is NoRouteToHostException || it is SocketTimeoutException
    }
    return when {
        isRefusal(e) ->
            "$host refused the connection on port $port. Is its SSH server running on that port? " +
                "Check the port in Settings, or pair again."
        else -> describeKnown(known, e, host, address)
    }
}

/**
 * Whether the computer answered and turned the connection down, as it does
 * when nothing listens on the port, rather than not answering at all.
 */
internal fun isRefusal(e: Throwable): Boolean = generateSequence(e) { it.cause }.any { cause ->
    (cause is ErrnoException && cause.errno == OsConstants.ECONNREFUSED) ||
        // The JVM says so only in words.
        (cause is ConnectException && cause.message.orEmpty().let { "ECONNREFUSED" in it || "Connection refused" in it })
}

private fun describeKnown(known: Throwable?, e: Throwable, host: String, address: String): String {
    return when (known) {
        is UnknownHostException -> "Couldn't find $host. Check the address."
        is ConnectException, is NoRouteToHostException ->
            "Couldn't reach $address. Is the computer awake and on the same network?"
        is SocketTimeoutException -> "$address didn't answer in time."
        else -> e.message ?: "The connection to $address failed."
    }
}

private fun configFor(key: SigningKey, ed25519Only: Boolean) = DefaultConfig().apply {
    // Chats and the list of them are text that repeats itself, sent whole
    // when it changes: compressed, it gets through a poor connection sooner.
    compressionFactories = listOf(DelayedZlibCompression.Factory(), NoneCompression.Factory())
    keyAlgorithms = keyAlgorithms.mapNotNull { factory ->
        when {
            factory.name == KeyType.ED25519.toString() ->
                KeyAlgorithms.Factory(factory.name, Ed25519Signature.Factory(key), KeyType.ED25519)
            ed25519Only -> null
            else -> factory
        }
    }
}

/** Hands sshj a [SigningKey]. The private half is a handle; [Ed25519Signature] signs with the real one. */
private class SigningKeyProvider(private val key: SigningKey) : KeyProvider {
    override fun getPrivate(): PrivateKey = SigningKeyHandle
    override fun getPublic(): PublicKey = Ed25519PublicKey(key.publicKey)
    override fun getType(): KeyType = KeyType.ED25519
}

private object SigningKeyHandle : PrivateKey {
    private fun readResolve(): Any = SigningKeyHandle
    override fun getAlgorithm() = "Ed25519"
    override fun getFormat(): String? = null
    override fun getEncoded(): ByteArray? = null
}

/** An Ed25519 public key in its X.509 encoding, whose last 32 bytes are the key, as sshj reads it. */
internal class Ed25519PublicKey(private val raw: ByteArray) : PublicKey {
    override fun getAlgorithm() = "Ed25519"
    override fun getFormat() = "X.509"
    override fun getEncoded(): ByteArray = X509_PREFIX + raw

    companion object {
        val X509_PREFIX = byteArrayOf(0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00)
    }
}

/**
 * The host key a computer presented, as `ssh-keygen -lf` fingerprints it on
 * the computer: for a host certificate, the key it certifies. The key is
 * what's trusted, whoever signed the certificate.
 */
internal fun presentedKey(key: PublicKey): PublicKey = (key as? Certificate<*>)?.key ?: key

/** Asks the [HostKeyCheck] about the computer's host key, remembering why it refused one. */
private class CheckingVerifier(private val hostKeys: HostKeyCheck) : HostKeyVerifier {
    @Volatile
    var failure: ConnectFailure? = null

    override fun verify(hostname: String, port: Int, key: PublicKey): Boolean {
        val plain = presentedKey(key)
        failure = hostKeys.check(hostname, HostKeyStore.fingerprint(plain), KeyType.fromKey(plain).toString())
        return failure == null
    }

    override fun findExistingAlgorithms(hostname: String, port: Int): List<String> = hostKeys.preferred(hostname)
}

/**
 * The bridge's standard input and output as lines. What it writes to
 * standard error before its first line, such as why it refused to start, is
 * reported as the failure when it exits without speaking.
 */
private class SshLineChannel(
    private val client: SSHClient,
    private val command: Session.Command,
) : LineChannel {
    @Volatile
    override var lastActivity: TimeMark? = null
        private set

    @Volatile
    override var lastWritten: TimeMark? = null
        private set

    /** Each chunk that arrives, partway through a line too, is the computer being there. */
    private val reader = BufferedReader(
        InputStreamReader(
            object : FilterInputStream(command.inputStream) {
                override fun read(): Int = super.read().also { if (it >= 0) moved() }

                override fun read(b: ByteArray, off: Int, len: Int): Int = super.read(b, off, len).also { if (it > 0) moved() }
            },
            Charsets.UTF_8,
        ),
    )
    private val output: OutputStream = command.outputStream
    private val writeLock = Mutex()
    private val closed = AtomicBoolean()
    private val stderr = StringBuilder()
    private val stderrReader = thread(name = "cagents-bridge-stderr", isDaemon = true) {
        runCatching {
            command.errorStream.bufferedReader(Charsets.UTF_8).useLines { lines ->
                lines.forEach { line ->
                    synchronized(stderr) { if (stderr.length < 4096) stderr.appendLine(line) }
                }
            }
        }
    }

    @Volatile
    private var spoke = false

    override suspend fun readLine(): String? {
        val line = try {
            runInterruptible(Dispatchers.IO) { reader.readLine() }
        } catch (e: IOException) {
            if (!spoke) refusal()?.let { throw it }
            throw ConnectFailure.Network(e.message ?: "The connection was lost.", e)
        }
        if (line == null && !spoke) refusal()?.let { throw it }
        if (line != null) spoke = true
        return line
    }

    /** Waits up to a second for the rest of standard error, off the caller's thread, which may be the main one. */
    private suspend fun refusal(): ConnectFailure? = withContext(Dispatchers.IO) {
        stderrReader.join(1_000)
        val text = synchronized(stderr) { stderr.toString().trim() }
        if (text.isEmpty()) return@withContext null
        // Why it exited before speaking. Such as cagents not running there
        // yet, it may well have changed by the next attempt; but not a
        // command that can't run or was given wrongly, which needs Settings.
        runCatching { command.join(1, TimeUnit.SECONDS) }
        ConnectFailure.Refused(text, passing = command.exitStatus !in LASTING_EXITS)
    }

    override suspend fun writeLine(line: String) = writeLock.withLock {
        withContext(Dispatchers.IO) {
            // Not activity: a dead link still takes writes until its window fills.
            val bytes = (line + "\n").toByteArray(Charsets.UTF_8)
            for (start in bytes.indices step WRITE_BYTES) {
                output.write(bytes, start, minOf(WRITE_BYTES, bytes.size - start))
                output.flush()
                lastWritten = TimeSource.Monotonic.markNow()
            }
        }
    }

    private fun moved() {
        lastActivity = TimeSource.Monotonic.markNow()
    }

    /**
     * Close the socket first to release a reader or writer blocked on a dead
     * network. SSHJ's graceful disconnect sends a packet on the same socket.
     */
    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        runCatching { client.socket?.close() }
        client.disconnectQuietly()
    }
}

/** Exit statuses that say the bridge's command itself is wrong: a usage error, not runnable, not found. */
private val LASTING_EXITS = setOf(2, 126, 127)
