package dev.cagents.mobile

import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.RemoteController
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.TerminalHistory
import dev.cagents.mobile.protocol.TerminalKey
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.jsonPrimitive
import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.hours

private const val T = "3b1f6c2e-9a4d-4e7b-8c55-0d2a6f1e7b90"
private const val U = "c0ffee00-1111-4222-8333-444455556666"

private fun screen(session: String, vararg lines: String) =
    """{"type":"event","event":"terminal_screen","data":{"session":"$session","activity":"working","columns":80,"rows":${lines.size},"lines":[${lines.joinToString(",") { "\"$it\"" }}],"clipped":false}}"""

/** Following a terminal agent's screen: one at a time, only while looking, and again after a reconnect. */
@OptIn(ExperimentalCoroutinesApi::class) // runCurrent
class RemoteTerminalTest {
    private val bridge = FakeBridge()

    private fun TestScope.controller() =
        RemoteController(backgroundScope, bridge, ControllerConfig(pingInterval = 10.hours), Random(1), testScheduler.timeSource)

    private suspend fun RemoteController.await(predicate: (RemoteState) -> Boolean): RemoteState = state.first(predicate)

    private suspend fun FakeConnection.expectTerminal(op: String, session: String) {
        val request = expect(op)
        assertEquals(session, request.params["session"]!!.jsonPrimitive.content)
        ok(request)
    }

    @Test
    fun followsTheScreenItAsksForAndIgnoresAReplacedOnes() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        controller.watchTerminal(T)
        connection.expectTerminal("terminal.watch", T)
        connection.send(screen(T, "$ cargo test", "running 12 tests"))
        val shown = controller.await { it.terminal?.screen != null }.terminal!!
        assertEquals(listOf("$ cargo test", "running 12 tests"), shown.screen!!.lines)

        // A watch replaces the last on the computer: no unwatch first.
        controller.watchTerminal(U)
        connection.expectTerminal("terminal.watch", U)
        assertEquals(U, controller.state.value.terminal?.session)
        assertNull(controller.state.value.terminal?.screen)
        connection.send(screen(T, "late"))
        connection.send(screen(U, "other"))
        assertEquals(listOf("other"), controller.await { it.terminal?.screen != null }.terminal!!.screen!!.lines)

        controller.unwatchTerminal(U)
        connection.expectTerminal("terminal.unwatch", U)
        assertNull(controller.state.value.terminal)
    }

    @Test
    fun letsItGoInTheBackgroundAndWatchesAgainOnReturn() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        controller.watchTerminal(T)
        connection.expectTerminal("terminal.watch", T)
        connection.send(screen(T, "before"))
        assertTrue(controller.await { it.terminal?.screen != null }.terminal!!.followed)

        controller.setForeground(false)
        connection.expectTerminal("terminal.unwatch", T)
        // The last screen stays to show on return.
        assertEquals(listOf("before"), controller.state.value.terminal?.screen?.lines)

        controller.setForeground(true)
        connection.expectTerminal("terminal.watch", T)
        // What is above it can't be read before the computer follows it again.
        assertFalse(controller.state.value.terminal!!.followed)
        connection.send(screen(T, "after"))
        assertTrue(controller.await { it.terminal?.screen?.lines == listOf("after") }.terminal!!.followed)
    }

    @Test
    fun watchesAgainOnANewConnection() = runTest {
        val controller = controller()
        controller.watchTerminal(T)
        controller.start()
        val first = bridge.acceptWelcomed()
        first.expectTerminal("terminal.watch", T)
        first.send(screen(T, "first"))
        controller.await { it.terminal?.followed == true }
        first.hangUp()

        val second = bridge.acceptWelcomed()
        second.expectTerminal("terminal.watch", T)
        assertFalse(controller.state.value.terminal!!.followed)
        second.send(screen(T, "again"))
        controller.await { it.terminal?.screen?.lines == listOf("again") }
    }

    @Test
    fun anEndedWatchSaysWhyKeepsItsLastScreenAndTriesAgainOnlyWhenAsked() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        controller.watchTerminal(T)
        connection.expectTerminal("terminal.watch", T)
        connection.send(screen(T, "last words"))
        connection.send("""{"type":"event","event":"terminal_ended","data":{"session":"$T","message":"The agent left the terminal."}}""")
        val ended = controller.await { it.terminal?.ended != null }.terminal!!
        assertEquals("The agent left the terminal.", ended.ended)
        assertEquals(listOf("last words"), ended.screen?.lines)

        // Going away and back doesn't watch an ended one again, or unwatch it.
        controller.setForeground(false)
        connection.ok(connection.expect("sessions.unwatch"))
        connection.ok(connection.expect("notifications.unwatch"))
        controller.setForeground(true)
        connection.ok(connection.expect("sessions.watch"))
        connection.ok(connection.expect("notifications.watch"))
        runCurrent()
        assertTrue(connection.isQuiet())

        controller.watchTerminal(T)
        connection.expectTerminal("terminal.watch", T)
        assertNull(controller.state.value.terminal?.ended)
    }

    @Test
    fun aRefusedWatchEndsIt() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        controller.watchTerminal(T)
        connection.error(connection.expect("terminal.watch"), "unavailable", "This terminal isn't running.")
        assertEquals("This terminal isn't running.", controller.await { it.terminal?.ended != null }.terminal!!.ended)
    }

    @Test
    fun readsWhatIsAboveTheScreenAPageAtATime() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        controller.watchTerminal(T)
        connection.expectTerminal("terminal.watch", T)

        val newest = async { controller.readTerminalHistory(T, above = null) }
        val asked = connection.expect("terminal.history")
        assertEquals(T, asked.params["session"]!!.jsonPrimitive.content)
        assertNull(asked.params["above"])
        connection.send("""{"type":"ok","id":${asked.id},"history":{"columns":80,"lines":["b","c"],"above":"b here"}}""")
        assertEquals(TerminalHistory(80, listOf("b", "c"), above = "b here"), newest.await())

        val above = async { controller.readTerminalHistory(T, above = "b here") }
        val further = connection.expect("terminal.history")
        assertEquals("b here", further.params["above"]!!.jsonPrimitive.content)
        connection.send("""{"type":"ok","id":${further.id},"history":{"columns":80,"lines":["a"]}}""")
        assertEquals(TerminalHistory(80, listOf("a")), above.await())
    }

    @Test
    fun typesInTheOrderPressedWithoutWaitingForEachAnswer() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        controller.watchTerminal(T)
        connection.expectTerminal("terminal.watch", T)

        val typing = listOf(
            Call.PressTerminalKey(T, 7, TerminalKey.Named.Down),
            Call.PressTerminalKey(T, 7, TerminalKey.Named.Tab, shift = true),
            Call.PressTerminalKey(T, 7, TerminalKey.Character('c'), ctrl = true),
        ).map { launch { controller.typeInTerminal(it) } }
        val pressed = List(3) { connection.expect("terminal.key") }
        assertEquals(
            listOf(
                """{"session":"$T","screen":7,"key":"down"}""",
                """{"session":"$T","screen":7,"key":"tab","shift":true}""",
                """{"session":"$T","screen":7,"key":{"character":"c"},"ctrl":true}""",
            ),
            pressed.map { it.params.toString() },
        )
        pressed.forEach { connection.ok(it) }
        typing.joinAll()
    }

    @Test
    fun aLateAnswerIsRefusedInTheComputersWords() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed()
        val answer = async { runCatching { controller.typeInTerminal(Call.ChooseInTerminal(T, "a1", 2)) } }
        val request = connection.expect("terminal.choose")
        assertEquals("""{"session":"$T","prompt":"a1","number":2}""", request.params.toString())
        connection.error(request, "bad_request", "The terminal asks something else now.")
        val refused = assertIs<RequestFailed>(answer.await().exceptionOrNull())
        assertEquals("The terminal asks something else now.", refused.message)
    }

    @Test
    fun whatIsTypedStaysOutOfLogs() {
        assertEquals("terminal.paste($T)", Call.PasteTerminal(T, 7, "hunter2", submit = true).toString())
        assertEquals("terminal.key($T)", Call.PressTerminalKey(T, 7, TerminalKey.Character('h')).toString())
    }
}
