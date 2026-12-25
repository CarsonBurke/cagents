package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.push.PushComputer
import dev.cagents.mobile.android.push.PushDistributor
import dev.cagents.mobile.android.push.PushRegistrar
import dev.cagents.mobile.android.push.PushRegistrar.Told
import dev.cagents.mobile.android.push.PushStatus
import dev.cagents.mobile.android.push.PushStore
import dev.cagents.mobile.android.ssh.OneTimeKey
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.PushOffer
import dev.cagents.mobile.protocol.PushProof
import dev.cagents.mobile.protocol.RemoteError
import dev.cagents.mobile.protocol.Welcome
import java.util.Base64
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.minutes
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.unifiedpush.android.connector.FailedReason

@OptIn(ExperimentalCoroutinesApi::class) // runCurrent
class PushRegistrarTest {
    /** The app's connection to a computer that answers with [answer]. */
    private class FakeComputer : PushComputer {
        override val welcome = MutableStateFlow<Welcome?>(null)
        val registered = mutableListOf<Pair<String, Call.RegisterPush>>()
        val unregistered = mutableListOf<Pair<String, Call.UnregisterPush>>()
        var answer: suspend () -> Unit = {}

        override suspend fun register(challenge: String, request: Call.RegisterPush) {
            registered += challenge to request
            answer()
        }

        override suspend fun unregister(challenge: String, request: Call.UnregisterPush) {
            unregistered += challenge to request
            answer()
        }
    }

    private class FakeDistributor : PushDistributor {
        val subscribed = mutableListOf<String>()
        val unsubscribed = mutableListOf<String>()
        var serves = true
        var failures = 0

        override suspend fun subscribe(instance: String, vapid: String): Boolean {
            subscribed += instance
            return serves
        }

        override suspend fun unsubscribe(instance: String) {
            if (failures > 0) {
                failures--
                throw IllegalStateException("The distributor didn't answer")
            }
            unsubscribed += instance
        }
    }

    /** One computer's registrar, as [dev.cagents.mobile.android.ComputerLink] makes it. */
    private class Phone(scope: TestScope, name: String = "desk") {
        val settings = ConnectionSettings(hosts = listOf("10.0.0.5"), user = "sam", name = name, key = name)
        val id = settings.computerId
        val store = PushStore(FakePreferences())
        val computer = FakeComputer()
        val distributor = FakeDistributor()
        var key = OneTimeKey(ByteArray(32) { it.toByte() })
        val registrar = PushRegistrar(
            scope.backgroundScope,
            store,
            MutableStateFlow(settings),
            computer,
            distributor,
            phoneKey = { key },
            mayNotify = { true },
            turnedOff = {},
            io = StandardTestDispatcher(scope.testScheduler),
        )

        fun endpoint(url: String, instance: String = id) = registrar.onNewEndpoint(url, "p256dh", "auth", instance)
    }

    private fun challenge(byte: Int): String =
        Base64.getUrlEncoder().withoutPadding().encodeToString(ByteArray(PushProof.CHALLENGE_BYTES) { byte.toByte() })

    private fun welcome(challenge: String?, vapid: String = "key") = Welcome(
        api = 1,
        serverVersion = "0.3.0",
        features = setOf(Feature.PushWake.wire),
        push = PushOffer(vapid, challenge),
    )

    /** The signature the computer checks: over [challenge] and all that is sent. */
    private fun Phone.signed(challenge: String, request: Call.RegisterPush): Boolean {
        val proof = PushProof.register(PushProof.challenge(challenge)!!, request.fingerprint, request.endpoint, request.p256dh, request.auth)
        return request.fingerprint == key.fingerprint && request.signature == PushProof.ed25519(key.sign(proof))
    }

    private fun refusal(code: ErrorCode) = RequestFailed(RemoteError(code, "No"))

    /** On, with the computer told of the first endpoint, and the app away since. */
    private fun TestScope.away(phone: Phone) {
        phone.registrar.start()
        phone.registrar.setEnabled(true)
        phone.computer.welcome.value = welcome(challenge(1))
        runCurrent()
        phone.endpoint("https://push.example/1")
        runCurrent()
        assertEquals(PushStatus.On, phone.registrar.status.value)
        phone.computer.welcome.value = null
        runCurrent()
    }

    @Test
    fun theComputerHearsOfTheEndpointSignedForItsConnection() = runTest {
        val phone = Phone(this)
        away(phone)
        assertEquals(listOf(phone.id), phone.distributor.subscribed)
        val (challenge, request) = phone.computer.registered.single()
        assertEquals(challenge(1), challenge)
        assertEquals("https://push.example/1", request.endpoint)
        assertTrue(phone.signed(challenge, request))
    }

    @Test
    fun aNewEndpointReachesTheComputerWithoutTheApp() = runTest {
        val phone = Phone(this)
        away(phone)
        assertFalse(phone.registrar.untold())
        assertTrue(phone.endpoint("https://push.example/2"))
        assertTrue(phone.registrar.untold())
        runCurrent()
        assertEquals(PushStatus.WaitingForComputer, phone.registrar.status.value)

        val sent = mutableListOf<Call.RegisterPush>()
        assertEquals(Told.Taken, phone.registrar.tellOn(welcome(challenge(2))) { sent += it })
        assertEquals("https://push.example/2", sent.single().endpoint)
        assertTrue(phone.signed(challenge(2), sent.single()))
        assertFalse(phone.registrar.untold())
        runCurrent()
        assertEquals(PushStatus.On, phone.registrar.status.value)
        // Nothing went over the app's own connection, which there wasn't.
        assertEquals(1, phone.computer.registered.size)
    }

    @Test
    fun anEndpointTheComputerDidntTakeIsStillToTell() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.endpoint("https://push.example/2")
        // The answer was lost, or it refused: neither is a computer that has it.
        assertFailsWith<ConnectionLost> { phone.registrar.tellOn(welcome(challenge(2))) { throw ConnectionLost("Gone") } }
        assertTrue(phone.registrar.untold())
        assertFailsWith<RequestFailed> { phone.registrar.tellOn(welcome(challenge(3))) { throw refusal(ErrorCode.Unavailable) } }
        assertTrue(phone.registrar.untold())
        assertEquals(Told.Taken, phone.registrar.tellOn(welcome(challenge(4))) {})
    }

    @Test
    fun noChallengeOrAnotherKeyRegistersNothing() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.endpoint("https://push.example/2")
        val never: suspend (Call.RegisterPush) -> Unit = { error("Sent") }
        assertEquals(Told.Nothing, phone.registrar.tellOn(welcome(null), never))
        assertEquals(Told.Nothing, phone.registrar.tellOn(welcome("short"), never))
        // The endpoint was made for the key the computer had before.
        assertEquals(Told.Nothing, phone.registrar.tellOn(welcome(challenge(2), vapid = "rotated"), never))
    }

    @Test
    fun turnedOffMeanwhileTheComputerIsNotTold() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.endpoint("https://push.example/2")
        phone.registrar.setEnabled(false)
        assertFalse(phone.registrar.untold())
        assertEquals(Told.Nothing, phone.registrar.tellOn(welcome(challenge(2))) { error("Sent") })
    }

    @Test
    fun anotherComputersEndpointIsNeverTakenForThisOnes() = runTest {
        val desk = Phone(this)
        val laptop = Phone(this, "laptop")
        away(desk)
        away(laptop)
        assertFalse(desk.endpoint("https://push.example/laptop", laptop.id))
        runCurrent()
        assertFalse(desk.registrar.untold())
        assertEquals("https://push.example/1", desk.store.subscription.value?.endpoint)
        assertEquals(listOf(laptop.id), desk.distributor.unsubscribed)
    }

    @Test
    fun oneComputerThatDoesntAnswerHoldsUpNoOther() = runTest {
        val desk = Phone(this)
        val laptop = Phone(this, "laptop")
        away(desk)
        away(laptop)
        desk.endpoint("https://push.example/2")
        laptop.endpoint("https://push.example/3")
        val answers = CompletableDeferred<Unit>()
        val waiting = async { desk.registrar.tellOn(welcome(challenge(2))) { answers.await() } }
        runCurrent()
        val sent = mutableListOf<Call.RegisterPush>()
        assertEquals(Told.Taken, laptop.registrar.tellOn(welcome(challenge(3))) { sent += it })
        assertEquals("https://push.example/3", sent.single().endpoint)
        answers.complete(Unit)
        assertEquals(Told.Taken, waiting.await())
    }

    @Test
    fun anEndpointReplacedWhileTheComputerIsToldIsToldToo() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.endpoint("https://push.example/2")
        assertEquals(Told.Taken, phone.registrar.tellOn(welcome(challenge(2))) { phone.endpoint("https://push.example/3") })
        assertTrue(phone.registrar.untold())
    }

    @Test
    fun aRefusalLastsOnlyAsLongAsItsConnection() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.computer.answer = { throw refusal(ErrorCode.NotAllowed) }
        phone.computer.welcome.value = welcome(challenge(2))
        runCurrent()
        assertEquals(PushStatus.Refused, phone.registrar.status.value)

        // This one's refusal comes only once the next connection is there.
        val refused = CompletableDeferred<Unit>()
        phone.computer.answer = {
            refused.await()
            throw refusal(ErrorCode.NotAllowed)
        }
        phone.computer.welcome.value = welcome(challenge(3))
        runCurrent()
        phone.computer.answer = {}
        phone.computer.welcome.value = welcome(challenge(4))
        refused.complete(Unit)
        runCurrent()
        assertEquals(PushStatus.On, phone.registrar.status.value)
        assertEquals(challenge(4), phone.computer.registered.last().first)
    }

    @Test
    fun aNewPhoneKeySignsTheNextRegistration() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.key = OneTimeKey(ByteArray(32) { 7 })
        phone.computer.welcome.value = welcome(challenge(2))
        runCurrent()
        val (challenge, request) = phone.computer.registered.last()
        assertEquals(challenge(2), challenge)
        assertTrue(phone.signed(challenge, request))
        assertEquals(PushStatus.On, phone.registrar.status.value)
    }

    @Test
    fun aNewComputerKeyMovesThePhoneToAnEndpointMadeForIt() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.computer.welcome.value = welcome(challenge(2), vapid = "rotated")
        runCurrent()
        assertEquals(listOf(phone.id), phone.distributor.unsubscribed)
        assertEquals(listOf(phone.id, phone.id), phone.distributor.subscribed)
        // The computer can't push to the old endpoint any more, so it isn't told of it again.
        assertEquals(1, phone.computer.registered.size)

        phone.endpoint("https://push.example/2")
        runCurrent()
        assertEquals("https://push.example/2", phone.computer.registered.last().second.endpoint)
        assertEquals(PushStatus.On, phone.registrar.status.value)
    }

    @Test
    fun aDistributorThatStillCantServeStaysUnavailable() = runTest {
        val phone = Phone(this)
        phone.distributor.serves = false
        phone.registrar.start()
        phone.registrar.setEnabled(true)
        phone.computer.welcome.value = welcome(challenge(1))
        runCurrent()
        assertEquals(PushStatus.Unavailable, phone.registrar.status.value)

        // Asked again, it says nothing else until there is an answer.
        phone.distributor.serves = true
        phone.registrar.recheck()
        runCurrent()
        assertEquals(PushStatus.Unavailable, phone.registrar.status.value)
        phone.registrar.onRegistrationFailed(FailedReason.INTERNAL_ERROR, phone.id)
        runCurrent()
        assertEquals(PushStatus.Unavailable, phone.registrar.status.value)

        phone.registrar.recheck()
        runCurrent()
        phone.endpoint("https://push.example/1")
        runCurrent()
        assertEquals(PushStatus.On, phone.registrar.status.value)
    }

    @Test
    fun aFailedUnsubscribeIsTriedAgain() = runTest {
        val phone = Phone(this)
        away(phone)
        phone.distributor.failures = 2
        phone.registrar.setEnabled(false)
        runCurrent()
        assertEquals(emptyList(), phone.distributor.unsubscribed)
        advanceTimeBy(5.minutes)
        assertEquals(listOf(phone.id), phone.distributor.unsubscribed)
        // The computer hears once it is there.
        phone.computer.welcome.value = welcome(challenge(2))
        runCurrent()
        assertEquals(challenge(2), phone.computer.unregistered.single().first)
    }
}
