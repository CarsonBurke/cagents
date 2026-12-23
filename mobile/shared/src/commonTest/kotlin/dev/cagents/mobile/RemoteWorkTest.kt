package dev.cagents.mobile

import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.RemoteController
import dev.cagents.mobile.client.RemoteState
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.jsonPrimitive
import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.hours

private fun work(vararg titles: String) =
    """{"type":"event","event":"work","data":{"projects":[{"id":"p","name":"shop"}],"items":[${
        titles.joinToString(",") { """{"id":"$it","project":"p","title":"$it"}""" }
    }]}}"""

/** Following the computer's work in progress: only while a screen shows it and the person looks. */
@OptIn(ExperimentalCoroutinesApi::class) // runCurrent
class RemoteWorkTest {
    private val bridge = FakeBridge()

    private fun TestScope.controller() =
        RemoteController(backgroundScope, bridge, ControllerConfig(pingInterval = 10.hours), Random(1), testScheduler.timeSource)

    private suspend fun RemoteController.await(predicate: (RemoteState) -> Boolean): RemoteState = state.first(predicate)

    /** Every request the app has sent by now, each answered `ok`. */
    private suspend fun TestScope.settled(connection: FakeConnection, until: String): List<String> {
        runCurrent()
        val ops = mutableListOf<String>()
        while (ops.lastOrNull() != until) {
            val request = connection.nextRequest()
            ops += request.op
            connection.ok(request)
            runCurrent()
        }
        return ops
    }

    @Test
    fun followsTheWorkWhileAnyScreenShowsIt() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed("work")
        settled(connection, "notifications.watch")
        runCurrent()
        assertTrue(connection.isQuiet(), "nothing shows it yet")

        controller.watchWork()
        connection.ok(connection.expect("work.watch"))
        connection.send(work("a", "b"))
        assertEquals(listOf("a", "b"), controller.await { it.work != null }.work!!.items.map { it.title })

        // The page of one item over the list: still wanted once either closes.
        controller.watchWork()
        controller.unwatchWork()
        runCurrent()
        assertTrue(connection.isQuiet())

        controller.unwatchWork()
        connection.ok(connection.expect("work.unwatch"))
        assertEquals(2, controller.state.value.work!!.items.size, "what was listed stays to show at once")
    }

    @Test
    fun letsItGoInTheBackgroundAndFollowsItAgainOnReturnAndAfterAReconnect() = runTest {
        val controller = controller()
        controller.watchWork()
        controller.start()
        val connection = bridge.acceptWelcomed("work")
        connection.ok(connection.expect("work.watch"))
        controller.setForeground(false)
        connection.ok(connection.expect("work.unwatch"))
        controller.setForeground(true)
        connection.ok(connection.expect("work.watch"))

        connection.hangUp()
        bridge.acceptWelcomed("work").expect("work.watch")
    }

    @Test
    fun asksNothingOfAComputerThatDoesNotListIt() = runTest {
        val controller = controller()
        controller.watchWork()
        controller.start()
        val connection = bridge.acceptWelcomed("sidebar")
        assertTrue("work.watch" !in settled(connection, "notifications.watch"))
        runCurrent()
        assertTrue(connection.isQuiet())
    }

    @Test
    fun saysWhyTheComputerWillNotListItUntilItDoes() = runTest {
        val controller = controller()
        controller.watchWork()
        controller.start()
        val connection = bridge.acceptWelcomed("work")
        connection.error(connection.expect("work.watch"), "unavailable", "Work is off on this computer.")
        assertEquals("Work is off on this computer.", controller.await { it.workFailure != null }.workFailure)
        connection.send(work("a"))
        assertNull(controller.await { it.work != null }.workFailure)
    }

    @Test
    fun forgetsTheWorkOfAComputerItLeaves() = runTest {
        val controller = controller()
        controller.watchWork()
        controller.start()
        val connection = bridge.acceptWelcomed("work")
        connection.ok(connection.expect("work.watch"))
        connection.send(work("a"))
        controller.await { it.work != null }
        controller.restart(computerChanged = true)
        assertNull(controller.state.value.work)
        // The new one's is followed for the same screen.
        bridge.acceptWelcomed("work").expect("work.watch")
    }

    @Test
    fun readsWhatAnItemChanges() = runTest {
        val controller = controller()
        controller.start()
        val connection = bridge.acceptWelcomed("work")
        controller.await { it.welcome != null }
        val changes = async { controller.workChanges("i", "a..b") }
        val request = connection.expect("work.changes")
        assertEquals("a..b", request.params["range"]!!.jsonPrimitive.content)
        connection.send(
            """{"type":"ok","id":${request.id},"changes":{"range":"a..b","files":[{"path":"x","change":"added","added_lines":1,"removed_lines":0}]}}""",
        )
        assertEquals(listOf("x"), changes.await().files.map { it.path })
    }
}
