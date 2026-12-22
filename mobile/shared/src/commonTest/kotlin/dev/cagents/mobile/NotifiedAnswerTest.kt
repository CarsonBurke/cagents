package dev.cagents.mobile

import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.NotAnswered
import dev.cagents.mobile.client.NotifiedAnswer
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.giveAnswer
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.QuickFieldAnswer
import dev.cagents.mobile.protocol.RemoteError
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestSummary
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WaitingFor
import kotlinx.coroutines.async
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.milliseconds

class NotifiedAnswerTest {
    private val deny = QuickAnswer("Deny", "deny")
    private val allow = QuickAnswer("Allow once", "allow")
    private val given = NotifiedAnswer("SHA256:desk", "s1", "tok", allow, givenAt = 1_000_000)

    private fun offered(token: String?, quick: List<QuickAnswer>): List<NotifiedAnswer> {
        val session = Session(
            id = "s1", activity = Activity.Waiting, waitingFor = WaitingFor.Approval,
            request = RequestSummary(RequestKind.Approval, "Run make", "r1", token, quick),
        )
        return NotifiedAnswer.offered("SHA256:desk", AttentionInbox.of(listOf(session), emptyList()).needsYou.single())
    }

    @Test
    fun aNotificationTakesEveryAnswerItsRequestDoes() {
        assertEquals(listOf("Deny", "Allow once"), offered("tok", listOf(deny, allow)).map { it.answer.label })
        assertEquals(setOf("tok"), offered("tok", listOf(deny, allow)).map { it.token }.toSet())
        assertEquals(emptyList(), offered(null, listOf(deny, allow)))
    }

    @Test
    fun anAnswerLeftWaitingIsNoLongerMeant() {
        assertFalse(given.expired(now = 1_000_000))
        assertFalse(given.expired(now = 1_120_000))
        assertTrue(given.expired(now = 1_120_001))
        // The clock was set back: how long it waited can't be told.
        assertTrue(given.expired(now = 999_999))
    }

    @Test
    fun itOutlivesTheApp() {
        val chosen = given.copy(answer = QuickAnswer("Staging", "answer", listOf(QuickFieldAnswer("which", listOf("staging")))))
        assertEquals(chosen, NotifiedAnswer.decode(chosen.encode()))
        assertNull(NotifiedAnswer.decode("{}"))
        assertNull(NotifiedAnswer.decode("not one"))
    }

    @Test
    fun onlyAnAnswerThatCouldStillBeTakenIsOfferedAgain() {
        fun refused(code: ErrorCode) = NotAnswered.of(RequestFailed(RemoteError(code, "No.")), "desk")
        assertFalse(refused(ErrorCode.NotFound).again)
        assertFalse(refused(ErrorCode.NotAllowed).again)
        assertTrue(refused(ErrorCode.Unavailable).again)
        assertTrue(NotAnswered.of(ConnectFailure.Network("unreachable"), "desk").again)
    }

    @Test
    fun aFailureSaysFirstWhetherAnythingWasAnswered() {
        fun told(code: ErrorCode, rerun: Boolean = false) = NotAnswered.of(RequestFailed(RemoteError(code, "It restarts.")), "desk", rerun).why
        assertTrue(NotAnswered.of(ConnectionLost("gone"), "desk").why.startsWith("It may have been answered"))
        assertTrue(told(ErrorCode.OutcomeUnknown).startsWith("It may have been answered"))
        assertEquals("Nothing was answered. It restarts.", told(ErrorCode.Unavailable))
        // The run before this one may be what settled it.
        assertTrue(told(ErrorCode.NotFound, rerun = true).startsWith("It may have been answered"))
        assertTrue(told(ErrorCode.Unavailable, rerun = true).startsWith("It may have been answered"))
        assertTrue(NotAnswered.of(ConnectFailure.Network("unreachable"), "desk", rerun = true).why.startsWith("It may have been answered"))
        assertEquals("It restarts.", told(ErrorCode.NotFound))
    }

    @Test
    fun itIsGivenOnAConnectionOfItsOwn() = runTest {
        val bridge = FakeBridge()
        val giving = async { giveAnswer(bridge, given, "cagents-android", "1.0") }
        val connection = bridge.acceptWelcomed("answer_unwatched")
        val request = connection.expect("request.answer")
        val params = request.getValue("params").jsonObject
        assertEquals("s1", params.getValue("session").jsonPrimitive.content)
        assertEquals("tok", params.getValue("token").jsonPrimitive.content)
        assertEquals("allow", params.getValue("action").jsonPrimitive.content)
        connection.ok(request)
        giving.await()
        assertTrue(connection.isClosedByClient())
        assertEquals(1, bridge.opens)
    }

    @Test
    fun aRefusalSaysWhyAndHangsUp() = runTest {
        val bridge = FakeBridge()
        val giving = async { assertFailsWith<RequestFailed> { giveAnswer(bridge, given, "cagents-android", "1.0") } }
        val connection = bridge.acceptWelcomed()
        connection.error(connection.expect("request.answer"), "not_found", "Already answered.")
        assertEquals("Already answered.", giving.await().message)
        assertTrue(connection.isClosedByClient())
    }

    @Test
    fun onceSentItMayHaveBeenGiven() = runTest {
        val bridge = FakeBridge()
        val giving = async { assertFailsWith<ConnectionLost> { giveAnswer(bridge, given, "cagents-android", "1.0") } }
        val connection = bridge.acceptWelcomed()
        connection.expect("request.answer")
        connection.hangUp()
        assertFalse(giving.await().unsent)
    }

    @Test
    fun aSilentComputerIsGivenUpOn() = runTest {
        val unreached = FakeBridge().apply { hangs = 1 }
        assertTrue(assertFailsWith<ConnectionLost> { giveAnswer(unreached, given, "cagents-android", "1.0", 500.milliseconds) }.unsent)

        val silent = FakeBridge()
        val giving = async { assertFailsWith<ConnectionLost> { giveAnswer(silent, given, "cagents-android", "1.0", 500.milliseconds) } }
        silent.acceptWelcomed().expect("request.answer")
        assertFalse(giving.await().unsent)
    }
}
