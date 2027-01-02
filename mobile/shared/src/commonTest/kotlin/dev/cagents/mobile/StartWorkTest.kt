package dev.cagents.mobile

import dev.cagents.mobile.client.AgentChoice
import dev.cagents.mobile.client.Checkout
import dev.cagents.mobile.client.CheckoutChoice
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.LastStart
import dev.cagents.mobile.client.ModePick
import dev.cagents.mobile.client.ModelPick
import dev.cagents.mobile.client.OutgoingFile
import dev.cagents.mobile.client.RemoteController
import dev.cagents.mobile.client.ResolvedStart
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.client.StartFailed
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.StartPlace
import dev.cagents.mobile.client.StartRequest
import dev.cagents.mobile.client.StartStep
import dev.cagents.mobile.client.Started
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.client.automaticAccountDetail
import dev.cagents.mobile.client.automaticAccountLabel
import dev.cagents.mobile.client.automaticAccountProblem
import dev.cagents.mobile.client.branchProblem
import dev.cagents.mobile.client.changes
import dev.cagents.mobile.client.defaultReasoningLabel
import dev.cagents.mobile.client.describe
import dev.cagents.mobile.client.fixedTo
import dev.cagents.mobile.client.modelLabel
import dev.cagents.mobile.client.modelRow
import dev.cagents.mobile.client.modelRows
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.client.reasoningLabel
import dev.cagents.mobile.client.savedModelLabel
import dev.cagents.mobile.client.standing
import dev.cagents.mobile.client.withoutRepeats
import dev.cagents.mobile.client.worktreeBranch
import dev.cagents.mobile.protocol.AccountUsageState
import dev.cagents.mobile.protocol.Allowance
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.PermissionMode
import dev.cagents.mobile.protocol.SlashCommand
import dev.cagents.mobile.protocol.StartAccount
import dev.cagents.mobile.protocol.StartOffer
import dev.cagents.mobile.protocol.StartProvider
import dev.cagents.mobile.protocol.Surface
import dev.cagents.mobile.protocol.WorkOptions
import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.hours
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonPrimitive

private const val PROJECT = "/home/person/shop/.git"

class StartWorkTest {
    private val bridge = FakeBridge()
    private var minted = 0
    private val newId = { "00000000-0000-4000-8000-${(++minted).toString().padStart(12, '0')}" }

    private suspend fun TestScope.connected(vararg features: String): Pair<RemoteController, FakeConnection> {
        val controller = RemoteController(backgroundScope, bridge, ControllerConfig(pingInterval = 10.hours), Random(1), testScheduler.timeSource)
        controller.start()
        val connection = bridge.acceptWelcomed(*features)
        controller.state.first { it.connection == ConnectionState.Connected }
        return controller to connection
    }

    private fun JsonObject.param(name: String): String? = this["params"]?.let { (it as JsonObject)[name]?.jsonPrimitive?.content }

    private val newChannel = StartRequest(
        StartPlace.NewChannel(PROJECT, "  Fix the totals ", Checkout.NewWorktree("fix/totals")),
        Surface.Chat, "claude", "acceptEdits", "Fix the invoice totals.",
    )

    @Test
    fun startWorkIsOfferedOnlyByAComputerThatServesIt() = runTest {
        val (without, _) = connected()
        assertFalse(without.state.value.supports(Feature.StartWork))
        assertTrue(without.state.value.lacks(Feature.StartWork))
        val (with, _) = connected("conversation_details", "start_work", "from_the_future")
        assertTrue(with.state.value.supports(Feature.StartWork))
    }

    @Test
    fun aNewChannelMakesItsWorktreeThenTheChannelThenTheAgent() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val start = async { starter.start(newChannel) }

        val worktree = connection.expect("worktree.create")
        assertEquals(PROJECT, worktree.param("project"))
        assertEquals("fix/totals", worktree.param("branch"))
        connection.send("""{"type":"ok","id":${worktree.id},"worktree":"fix/totals"}""")

        val channel = connection.expect("channel.create")
        val id = channel.param("channel")!!
        assertEquals("Fix the totals", channel.param("title"))
        assertEquals("fix/totals", channel.param("worktree"))
        connection.send("""{"type":"ok","id":${channel.id},"channel":"$id"}""")

        val session = connection.expect("session.start")
        assertEquals(id, session.param("channel"))
        assertEquals("chat", session.param("surface"))
        assertEquals("claude", session.param("provider"))
        assertEquals("acceptEdits", session.param("permission_mode"))
        assertEquals("Fix the invoice totals.", session.param("prompt"))
        assertNotEquals(id, session.param("idempotency_key"))
        connection.send("""{"type":"ok","id":${session.id},"agent":"a1"}""")

        assertEquals(Started(id, "a1", null), start.await())
        assertEquals(id, starter.madeChannel)
    }

    @Test
    fun aRetryCarriesOnWithTheSameIdsAndRepeatsNothingDone() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)

        // The worktree is made, and the channel's answer is lost.
        var start = async { runCatching { starter.start(newChannel) } }
        val worktree = connection.expect("worktree.create")
        connection.send("""{"type":"ok","id":${worktree.id},"worktree":"fix/totals"}""")
        val first = connection.expect("channel.create")
        connection.error(first, "outcome_unknown", "The computer may or may not have added the channel")
        val lost = start.await().exceptionOrNull() as StartFailed
        assertEquals(StartStep.Channel, lost.step)
        assertTrue(lost.uncertain)
        assertNull(starter.madeChannel)

        // Again: no second worktree, the same channel ID; the agent's answer is lost now.
        start = async { runCatching { starter.start(newChannel) } }
        val again = connection.expect("channel.create")
        assertEquals(first.param("channel"), again.param("channel"))
        connection.send("""{"type":"ok","id":${again.id},"channel":"${again.param("channel")}"}""")
        val session = connection.expect("session.start")
        connection.error(session, "outcome_unknown", "The computer may or may not have started the agent")
        val unknown = start.await().exceptionOrNull() as StartFailed
        assertEquals(StartStep.Agent, unknown.step)
        assertEquals(
            "workstation couldn't tell whether the agent started. Try again to find out; if it still can't, look in the channel, or start over for a new one.",
            unknown.describe("workstation"),
        )

        // Again: straight to the agent, with the same key.
        start = async { runCatching { starter.start(newChannel) } }
        val repeat = connection.expect("session.start")
        assertEquals(session.param("idempotency_key"), repeat.param("idempotency_key"))
        assertEquals(session.param("channel"), repeat.param("channel"))
        connection.send("""{"type":"ok","id":${repeat.id},"agent":"a1","session":"s1"}""")
        assertEquals(Started(again.param("channel")!!, "a1", "s1"), start.await().getOrThrow())

        // Started, it stays started: even a changed message asks nothing more.
        val done = Started(again.param("channel")!!, "a1", "s1")
        assertEquals(done, starter.start(newChannel.copy(prompt = "Fix the totals and the tax.")))
        testScheduler.runCurrent()
        assertTrue(connection.isQuiet())
        assertEquals(2, minted)

        // Starting over is another start, in a channel and with a key of its own.
        starter.startOver()
        start = async { runCatching { starter.start(newChannel.copy(prompt = "Fix the totals and the tax.")) } }
        val other = connection.expect("channel.create")
        assertNotEquals(again.param("channel"), other.param("channel"))
        connection.send("""{"type":"ok","id":${other.id},"channel":"${other.param("channel")}"}""")
        val changed = connection.expect("session.start")
        assertNotEquals(session.param("idempotency_key"), changed.param("idempotency_key"))
        connection.send("""{"type":"ok","id":${changed.id},"agent":"a2"}""")
        start.await().getOrThrow()
        assertEquals(4, minted)
    }

    @Test
    fun whatMayHaveBeenMadeIsAskedForAgainAsItWas() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val inWorktree = newChannel.copy(place = StartPlace.NewChannel(PROJECT, "", Checkout.Worktree("feature/invoices")))

        var start = async { runCatching { starter.start(inWorktree) } }
        val first = connection.expect("channel.create")
        connection.error(first, "outcome_unknown", "The computer may or may not have added the channel")
        assertTrue((start.await().exceptionOrNull() as StartFailed).uncertain)
        assertTrue(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)

        // Another checkout chosen meanwhile, and another agent: the channel is the one that may exist.
        start = async { runCatching { starter.start(newChannel.copy(place = StartPlace.NewChannel(PROJECT, "", Checkout.Main), provider = "codex")) } }
        val again = connection.expect("channel.create")
        assertEquals(first.param("channel"), again.param("channel"))
        assertEquals("feature/invoices", again.param("worktree"))
        connection.send("""{"type":"ok","id":${again.id},"channel":"${again.param("channel")}"}""")
        val session = connection.expect("session.start")
        assertEquals("codex", session.param("provider"))
        connection.hangUp()
        val dropped = start.await().exceptionOrNull() as StartFailed
        assertTrue(dropped.uncertain)
        assertEquals("The answer was lost, so the agent may have started. Try again to find out; it won't start a second one.", dropped.describe("desk"))
        assertTrue(starter.memory.agentFixed)

        // Kept with the sheet as the app is ended, and started again: the same agent, with the same key.
        val saved = StartMemory.decode(starter.memory.encode())!!
        assertEquals(starter.memory, saved)
        val reconnected = bridge.acceptWelcomed("start_work")
        controller.state.first { it.connection == ConnectionState.Connected }
        val restored = WorkStarter(controller, newId, saved)
        assertEquals(first.param("channel"), restored.madeChannel)
        start = async { runCatching { restored.start(newChannel.copy(place = StartPlace.InChannel("elsewhere"), provider = "claude")) } }
        val repeat = reconnected.expect("session.start")
        assertEquals(first.param("channel"), repeat.param("channel"))
        assertEquals("codex", repeat.param("provider"))
        assertEquals(session.param("idempotency_key"), repeat.param("idempotency_key"))
        reconnected.send("""{"type":"ok","id":${repeat.id},"agent":"a1"}""")
        start.await().getOrThrow()
        assertFalse(restored.memory.agentFixed)
        // The channel's ID and a key for each agent asked for, the first never sent.
        assertEquals(3, minted)
    }

    @Test
    fun aRefusedStartLeavesTheChoicesFree() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val main = newChannel.copy(place = StartPlace.NewChannel(PROJECT, "", Checkout.Main))
        var start = async { runCatching { starter.start(main) } }
        connection.error(connection.expect("channel.create"), "not_found", "The project has no main checkout")
        assertFalse((start.await().exceptionOrNull() as StartFailed).uncertain)
        assertFalse(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)

        start = async { runCatching { starter.start(newChannel.copy(place = StartPlace.NewChannel(PROJECT, "", Checkout.Worktree("feature/invoices")))) } }
        val channel = connection.expect("channel.create")
        assertEquals("feature/invoices", channel.param("worktree"))
        connection.send("""{"type":"ok","id":${channel.id},"channel":"${channel.param("channel")}"}""")
        connection.error(connection.expect("session.start"), "not_allowed", "Policy doesn't allow acceptEdits here")
        start.await()
        // The channel is made: it stays where it is, while the agent may change.
        assertTrue(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)
        start = async { runCatching { starter.start(newChannel.copy(permissionMode = "default")) } }
        val session = connection.expect("session.start")
        assertEquals(channel.param("channel"), session.param("channel"))
        assertEquals("default", session.param("permission_mode"))
    }

    @Test
    fun aRefusalAfterALostAnswerKeepsWhatMayHaveBeenMade() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val main = newChannel.copy(place = StartPlace.NewChannel(PROJECT, "", Checkout.Main))
        var start = async { runCatching { starter.start(main) } }
        val channel = connection.expect("channel.create")
        connection.send("""{"type":"ok","id":${channel.id},"channel":"${channel.param("channel")}"}""")
        val first = connection.expect("session.start")
        connection.error(first, "outcome_unknown", "The computer may or may not have started it")
        assertTrue((start.await().exceptionOrNull() as StartFailed).uncertain)

        // The retry finds the computer busy, which says nothing of the first answer.
        start = async { runCatching { starter.start(main.copy(permissionMode = "default", prompt = "Something else.")) } }
        val busy = connection.expect("session.start")
        assertEquals(first.param("idempotency_key"), busy.param("idempotency_key"))
        connection.error(busy, "unavailable", "Something else is still being started; try again shortly.")
        assertFalse((start.await().exceptionOrNull() as StartFailed).uncertain)
        assertTrue(starter.memory.placeFixed)
        assertTrue(starter.memory.agentFixed)

        // So the next press still asks for the same agent, under the same key.
        start = async { runCatching { starter.start(main.copy(permissionMode = "default")) } }
        val again = connection.expect("session.start")
        assertEquals(first.param("idempotency_key"), again.param("idempotency_key"))
        assertEquals("acceptEdits", again.param("permission_mode"))
        connection.send("""{"type":"ok","id":${again.id},"agent":"a1"}""")
        start.await().getOrThrow()
        assertFalse(starter.memory.agentFixed)
    }

    @Test
    fun startingOverAsksForANewOneAndShowsWhereARetryWouldGo() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        var start = async { runCatching { starter.start(newChannel) } }
        val worktree = connection.expect("worktree.create")
        connection.send("""{"type":"ok","id":${worktree.id},"worktree":"fix-totals"}""")
        val channel = connection.expect("channel.create")
        connection.send("""{"type":"ok","id":${channel.id},"channel":"${channel.param("channel")}"}""")
        val first = connection.expect("session.start")
        // The computer answers that it can't tell, as when the key was used for another start.
        connection.error(first, "outcome_unknown", "An earlier start with this idempotency key asked for something else")
        val failure = start.await().exceptionOrNull() as StartFailed
        assertTrue(failure.uncertain)
        assertTrue(failure.describe("desk").startsWith("desk couldn't tell whether the agent started."))

        // The sheet shows the place a retry asks for, whatever is chosen now.
        val options = WorkOptions(providers = listOf(StartProvider("claude", surfaces = listOf(Surface.Chat))), worktrees = listOf("other"))
        val shown = StartChoices(checkout = CheckoutChoice.Worktree("other")).resolve(options).fixedTo(starter.memory.place!!)
        assertEquals(CheckoutChoice.New, shown.checkout)
        assertEquals(CheckoutChoice.Worktree("w"), StartChoices().resolve(options).fixedTo(StartPlace.NewChannel(PROJECT, "", Checkout.Worktree("w"))).checkout)

        // The first message, lost as the app was ended, is needed again.
        assertFalse(starter.memory.lacksPrompt(newChannel.prompt))
        assertTrue(starter.memory.lacksPrompt(""))

        // Starting over forgets the channel and the agent's key, but reuses the worktree made.
        starter.startOver()
        assertFalse(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)
        assertFalse(starter.memory.lacksPrompt(""))
        start = async { runCatching { starter.start(newChannel) } }
        val again = connection.expect("channel.create")
        assertNotEquals(channel.param("channel"), again.param("channel"))
        assertEquals("fix-totals", again.param("worktree"))
        connection.send("""{"type":"ok","id":${again.id},"channel":"${again.param("channel")}"}""")
        val session = connection.expect("session.start")
        assertNotEquals(first.param("idempotency_key"), session.param("idempotency_key"))
        connection.send("""{"type":"ok","id":${session.id},"agent":"a2"}""")
        start.await().getOrThrow()
    }

    @Test
    fun aStartThatSucceededIsKeptSoTheAppEndedAfterItFollowsItRatherThanStartingAnother() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val saved = mutableListOf<String>()
        starter.onMemory = { saved += it.encode() }

        val first = async { starter.start(newChannel) }
        connection.send("""{"type":"ok","id":${connection.expect("worktree.create").id},"worktree":"fix-totals"}""")
        val channel = connection.expect("channel.create")
        connection.send("""{"type":"ok","id":${channel.id},"channel":"${channel.param("channel")}"}""")
        val session = connection.expect("session.start")
        connection.send("""{"type":"ok","id":${session.id},"agent":"a1","session":"s1"}""")
        val started = first.await()

        // Android ends the app before the sheet sees it: what was kept says it started.
        val kept = StartMemory.decode(saved.last())!!
        assertEquals(started, kept.started)
        assertFalse(kept.placeUnsure)
        assertFalse(kept.agentUnsure)

        // Restored, even a changed request asks nothing more and gives the same.
        val restored = WorkStarter(controller, newId, kept)
        assertEquals(started, restored.start(newChannel.copy(provider = "codex", prompt = "Something else.")))
        testScheduler.runCurrent()
        assertTrue(connection.isQuiet())
    }

    @Test
    fun anAppEndedMidRequestAsksAgainWithTheSameIdsThroughALaterRefusal() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val saved = mutableListOf<String>()
        starter.onMemory = { saved += it.encode() }

        // Ended while the worktree is being made: the channel's ID and the agent's key were kept before it was asked.
        val first = async { runCatching { starter.start(newChannel) } }
        val worktree = connection.expect("worktree.create")
        val keptBeforeWorktree = StartMemory.decode(saved.last())!!
        assertNotNull(keptBeforeWorktree.channel)
        assertNotNull(keptBeforeWorktree.agentKey)
        assertTrue(keptBeforeWorktree.placeUnsure)
        connection.send("""{"type":"ok","id":${worktree.id},"worktree":"fix-totals"}""")
        val channel = connection.expect("channel.create")
        assertEquals(keptBeforeWorktree.channel.id, channel.param("channel"))
        connection.send("""{"type":"ok","id":${channel.id},"channel":"${channel.param("channel")}"}""")
        val session = connection.expect("session.start")
        assertEquals(keptBeforeWorktree.agentKey.key, session.param("idempotency_key"))

        // Ended while the agent is being asked for: what was kept says it may have started.
        val keptMidRequest = StartMemory.decode(saved.last())!!
        assertTrue(keptMidRequest.agentUnsure)
        first.cancel()
        val restored = WorkStarter(controller, newId, keptMidRequest)
        assertTrue(restored.memory.agentFixed)

        // The retry finds the computer busy: a refusal that says nothing of the first request.
        var again = async { runCatching { restored.start(newChannel.copy(provider = "codex", prompt = "Something else.")) } }
        val busy = connection.expect("session.start")
        assertEquals(session.param("idempotency_key"), busy.param("idempotency_key"))
        assertEquals("claude", busy.param("provider"))
        connection.error(busy, "unavailable", "Something else is still being started; try again shortly.")
        assertFalse((again.await().exceptionOrNull() as StartFailed).uncertain)
        assertTrue(restored.memory.agentFixed)
        assertTrue(restored.memory.placeFixed)

        // So the next asks for the same agent, with the same key.
        again = async { runCatching { restored.start(newChannel.copy(provider = "codex")) } }
        val last = connection.expect("session.start")
        assertEquals(session.param("idempotency_key"), last.param("idempotency_key"))
        assertEquals(channel.param("channel"), last.param("channel"))
        connection.send("""{"type":"ok","id":${last.id},"agent":"a1"}""")
        again.await().getOrThrow()
    }

    private class Log(override val name: String, private val bytes: ByteArray) : OutgoingFile {
        override val id = "id of $name"
        override val size get() = bytes.size.toLong()
        override val sha256 = "0".repeat(64)
        override suspend fun read(offset: Long, count: Int) = bytes.copyOfRange(offset.toInt(), offset.toInt() + count)
    }

    private val serves = arrayOf("start_work", "attach_files", "resume_uploads", "start_attachments")
    private val screenshot = ImageAttachment("screen.png", "c2NyZWVu")
    private val log = Log("build.log", ByteArray(10))
    private val withFiles = StartRequest(
        StartPlace.NewChannel(PROJECT, "", Checkout.Main), Surface.Chat, "claude", null, "Why does it fail?",
        images = listOf(screenshot), files = listOf(log),
    )

    private suspend fun FakeConnection.takesTheLog(held: Int = 0) {
        val resume = expect("file.resume")
        assertEquals(log.id, resume.param("upload"))
        send("""{"type":"ok","id":${resume.id},"received":$held}""")
        if (held < log.size) ok(expect("file.stage"))
    }

    private suspend fun FakeConnection.makesTheChannel() {
        val channel = expect("channel.create")
        send("""{"type":"ok","id":${channel.id},"channel":"${channel.param("channel")}"}""")
    }

    @Test
    fun filesGoBeforeAnythingIsMadeAndWithTheAgent() = runTest {
        val (controller, connection) = connected(*serves)
        val starter = WorkStarter(controller, newId)
        val told = mutableListOf<Float?>()
        starter.onFiles = { told += it }
        val start = async { starter.start(withFiles) }
        connection.takesTheLog()
        connection.makesTheChannel()
        val session = connection.expect("session.start_attached")
        assertEquals("Why does it fail?", session.param("prompt"))
        val params = session["params"] as JsonObject
        assertEquals(listOf(log.id), params["files"]!!.jsonArray.map { it.jsonPrimitive.content })
        assertEquals(1, params["images"]!!.jsonArray.size)
        connection.send("""{"type":"ok","id":${session.id},"agent":"a1"}""")
        assertEquals("a1", start.await().agent)
        assertEquals(listOf(0f, 1f, null), told)
        assertTrue(starter.memory.sent("Why does it fail?", listOf(screenshot), listOf(log)))
        assertFalse(starter.memory.sent("Why does it fail?"))
        assertEquals(0, controller.uploads.value)
    }

    @Test
    fun photosAloneNeedNoUpload() = runTest {
        val (controller, connection) = connected(*serves)
        val start = async { WorkStarter(controller, newId).start(withFiles.copy(place = StartPlace.InChannel("c1"), files = emptyList())) }
        val session = connection.expect("session.start_attached")
        assertNull((session["params"] as JsonObject)["files"])
        connection.send("""{"type":"ok","id":${session.id},"agent":"a1"}""")
        start.await()
    }

    @Test
    fun aStartWhoseAnswerWasLostIsAskedAboutBeforeItsFilesGoAgain() = runTest {
        val (controller, connection) = connected(*serves)
        val starter = WorkStarter(controller, newId)
        var start = async { runCatching { starter.start(withFiles) } }
        connection.takesTheLog()
        connection.makesTheChannel()
        val first = connection.expect("session.start_attached")
        connection.error(first, "outcome_unknown", "The computer may or may not have started it")
        assertTrue((start.await().exceptionOrNull() as StartFailed).uncertain)
        connection.ok(connection.expect("file.discard"))
        assertTrue(starter.memory.lacksPrompt("Why does it fail?"))
        assertFalse(starter.memory.lacksPrompt("Why does it fail?", listOf(screenshot), listOf(log)))

        // Another life of the app, which has only what was kept.
        val kept = StartMemory.decode(starter.memory.encode())!!
        start = async { runCatching { WorkStarter(controller, newId, kept).start(withFiles) } }
        val again = connection.expect("session.start_attached")
        assertEquals(first["params"], again["params"])
        // None was started, and what it left is gone: the files go again, then the same start.
        connection.error(again, "not_found", "The files are no longer there")
        connection.takesTheLog()
        val last = connection.expect("session.start_attached")
        assertEquals(first["params"], last["params"])
        connection.send("""{"type":"ok","id":${last.id},"agent":"a1"}""")
        assertEquals("a1", start.await().getOrThrow().agent)
    }

    @Test
    fun stoppingWhileFilesGoMakesNothingAndFixesNothing() = runTest {
        val (controller, connection) = connected(*serves)
        val starter = WorkStarter(controller, newId)
        val start = async { starter.start(withFiles) }
        connection.expect("file.resume")
        start.cancel()
        assertEquals("file.discard", connection.nextRequest().op)
        assertFalse(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)
        assertEquals(0, controller.uploads.value)
    }

    @Test
    fun aRefusedFileMakesNothing() = runTest {
        val (controller, connection) = connected(*serves)
        val starter = WorkStarter(controller, newId)
        val start = async { runCatching { starter.start(withFiles) } }
        connection.error(connection.expect("file.resume"), "unavailable", "The computer's disk is full.")
        val failed = start.await().exceptionOrNull() as StartFailed
        assertEquals(StartStep.Files, failed.step)
        assertEquals("Couldn't send the files. The computer's disk is full.", failed.describe("desk"))
        assertFalse(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)
    }

    @Test
    fun aFileGoneFromThePhoneFreesTheStart() = runTest {
        val (controller, connection) = connected(*serves)
        val starter = WorkStarter(controller, newId)
        val gone = object : OutgoingFile by log {
            override suspend fun read(offset: Long, count: Int): ByteArray = error("build.log is no longer on this phone.")
        }
        val start = async { runCatching { starter.start(withFiles.copy(files = listOf(gone))) } }
        val resume = connection.expect("file.resume")
        connection.send("""{"type":"ok","id":${resume.id},"received":0}""")
        assertEquals("build.log is no longer on this phone.", start.await().exceptionOrNull()?.message)
        assertFalse(starter.memory.placeFixed)
        assertFalse(starter.memory.agentFixed)
    }

    @Test
    fun filesCarryOnOverTheNextConnectionBeforeTheAgentStarts() = runTest {
        val (controller, connection) = connected(*serves)
        val start = async { WorkStarter(controller, newId).start(withFiles.copy(place = StartPlace.InChannel("c1"))) }
        val resume = connection.expect("file.resume")
        connection.send("""{"type":"ok","id":${resume.id},"received":0}""")
        connection.expect("file.stage")
        connection.hangUp()
        val next = bridge.acceptWelcomed(*serves)
        next.takesTheLog(held = 10)
        val session = next.expect("session.start_attached")
        next.send("""{"type":"ok","id":${session.id},"agent":"a1"}""")
        assertEquals("a1", start.await().agent)
    }

    @Test
    fun filesLostWhileTheChannelWasMadeGoOnceMore() = runTest {
        val (controller, connection) = connected(*serves)
        val starter = WorkStarter(controller, newId)
        val start = async { runCatching { starter.start(withFiles) } }
        connection.takesTheLog()
        connection.makesTheChannel()
        val first = connection.expect("session.start_attached")
        connection.error(first, "not_found", "The files are no longer there")
        // Not dropped in between, which could take away what goes now.
        val resume = connection.nextRequest()
        assertEquals("file.resume", resume.op)
        connection.send("""{"type":"ok","id":${resume.id},"received":0}""")
        connection.ok(connection.expect("file.stage"))
        // The channel is there already, and the agent is the same one.
        val again = connection.expect("session.start_attached")
        assertEquals(first["params"], again["params"])
        // Not again and again: this may be about something else.
        connection.error(again, "not_found", "The channel is no longer there")
        connection.ok(connection.expect("file.discard"))
        val failed = start.await().exceptionOrNull() as StartFailed
        assertEquals(StartStep.Agent, failed.step)
        assertFalse(failed.uncertain)
    }

    @Test
    fun onlyAChatTakesPhotosAndFilesWithOrWithoutWords() {
        val options = WorkOptions(listOf(StartProvider("claude", surfaces = listOf(Surface.Chat, Surface.Terminal))))
        fun request(kind: Surface, text: String, images: List<ImageAttachment> = listOf(screenshot)) =
            StartChoices().resolve(options).copy(kind = kind).request(PROJECT, "c1", "", "", text, images, listOf(log))
        assertEquals("Fix it.", request(Surface.Chat, "Fix it.")?.prompt)
        assertEquals("screen.png, build.log", request(Surface.Chat, "  ")?.prompt)
        assertNull(request(Surface.Terminal, "Fix it."))
        assertNull(request(Surface.Chat, "a".repeat(64 * 1024 + 1)))
    }

    @Test
    fun aRefusalPutsBackWhatTheMemorySaidBeforeTheRequest() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val start = async { runCatching { starter.start(StartRequest(StartPlace.InChannel("c1"), Surface.Chat, "claude", null, "Go.")) } }
        val session = connection.expect("session.start")
        assertTrue(starter.memory.agentUnsure)
        connection.error(session, "not_allowed", "Policy doesn't allow it")
        start.await()
        assertFalse(starter.memory.agentUnsure)
        assertFalse(starter.memory.agentFixed)
        // Nothing was asked for with any message, so any will do.
        assertFalse(starter.memory.lacksPrompt(""))
    }

    @Test
    fun whatIsUnderWayIsToldBeforeItIsAskedFor() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val told = mutableListOf<StartMemory>()
        starter.onMemory = { told += it }
        val start = async { runCatching { starter.start(StartRequest(StartPlace.InChannel("c1"), Surface.Chat, "claude", null, "Go.")) } }
        val session = connection.expect("session.start")
        // Before the computer answers, the agent and its key are already told.
        assertTrue(told.last().agentFixed)
        assertEquals(session.param("idempotency_key"), told.last().agentKey?.key)
        connection.send("""{"type":"ok","id":${session.id},"agent":"a1"}""")
        start.await().getOrThrow()
        assertFalse(told.last().agentFixed)
    }

    @Test
    fun aStartWithoutAConnectionSaysNothingWasMade() = runTest {
        val controller = RemoteController(backgroundScope, bridge, ControllerConfig(pingInterval = 10.hours), Random(1), testScheduler.timeSource)
        val failed = runCatching { WorkStarter(controller, newId).start(newChannel) }.exceptionOrNull() as StartFailed
        assertFalse(failed.uncertain)
        assertEquals("Not connected to workstation. Try again once it reconnects.", failed.describe("workstation"))
    }

    @Test
    fun aNewTabStartsOnlyTheAgent() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val request = StartRequest(StartPlace.InChannel("c1"), Surface.Terminal, "omp", null, "Run the tests.")
        val start = async { runCatching { starter.start(request) } }
        val session = connection.expect("session.start")
        assertEquals("c1", session.param("channel"))
        assertEquals("terminal", session.param("surface"))
        assertNull(session.param("permission_mode"))
        connection.error(session, "not_allowed", "Policy on this computer doesn't allow omp to start in yolo.")
        val refused = start.await().exceptionOrNull() as StartFailed
        assertFalse(refused.uncertain)
        assertEquals("Couldn't start the agent. Policy on this computer doesn't allow omp to start in yolo.", refused.describe("workstation"))
        assertNull(starter.madeChannel)
    }

    @Test
    fun aDroppedConnectionLeavesTheOutcomeUnknown() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val request = newChannel.copy(place = StartPlace.NewChannel(PROJECT, "", Checkout.Worktree("feature/invoices")))
        val start = async { runCatching { starter.start(request) } }
        val channel = connection.expect("channel.create")
        assertNull(channel.param("title"))
        assertEquals("feature/invoices", channel.param("worktree"))
        connection.hangUp()
        val dropped = start.await().exceptionOrNull() as StartFailed
        assertEquals(StartStep.Channel, dropped.step)
        assertTrue(dropped.uncertain)
    }

    @Test
    fun theModelShownIsTheModelSentEvenOnARetry() = runTest {
        val (controller, connection) = connected("start_work")
        val starter = WorkStarter(controller, newId)
        val codex = StartProvider("codex", "Codex", listOf(Surface.Chat), listOf(PermissionMode("workspaceWrite")), "workspaceWrite", model = "gpt-5.5", reasoning = "high")
        val shown = StartChoices().resolve(WorkOptions(listOf(codex)))
        assertEquals("gpt-5.5 · High", modelLabel(shown))
        val request = assertNotNull(shown.request(PROJECT, "c1", "", "", "Fix the invoice totals."))

        var start = async { runCatching { starter.start(request) } }
        val first = connection.expect("session.start")
        assertEquals("workspaceWrite", first.param("permission_mode"))
        assertEquals("gpt-5.5", first.param("model"))
        assertEquals("high", first.param("reasoning"))
        connection.error(first, "outcome_unknown", "The computer may or may not have started the agent")
        assertTrue((start.await().exceptionOrNull() as StartFailed).uncertain)
        // Whatever the computer offers by then, the sheet shows the agent a retry asks for.
        val reloaded = StartChoices().resolve(WorkOptions(listOf(codex.copy(defaultPermissionMode = null, model = "gpt-6", reasoning = null))))
        val fixed = reloaded.fixedTo(assertNotNull(starter.memory.agent))
        assertEquals("gpt-5.5 · High", modelLabel(fixed))
        assertEquals("workspaceWrite", fixed.permissionMode?.id)
        assertEquals("workspaceWrite", StartChoices().resolve(WorkOptions()).fixedTo(starter.memory.agent!!).permissionMode?.id)

        // The options reloaded with another remembered model meanwhile: the retry is the start that may have happened.
        start = async { runCatching { starter.start(request.copy(model = "gpt-6", reasoning = null)) } }
        val again = connection.expect("session.start")
        assertEquals("gpt-5.5", again.param("model"))
        assertEquals("high", again.param("reasoning"))
        assertEquals(first.param("idempotency_key"), again.param("idempotency_key"))
        connection.send("""{"type":"ok","id":${again.id},"agent":"a1"}""")
        start.await().getOrThrow()

        // A provider that remembers nothing sends neither: the provider's own default.
        val plain = assertNotNull(StartChoices().resolve(options).request(PROJECT, "c1", "", "", "Fix it."))
        assertNull(plain.model)
        assertNull(plain.reasoning)
    }

    @Test
    fun aPairingThatDoesntAllowStartingWorkSaysToPairAgain() = runTest {
        val (controller, connection) = connected("start_work")
        val start = async { runCatching { WorkStarter(controller, newId).start(newChannel) } }
        connection.error(
            connection.expect("worktree.create"), "not_allowed",
            "This phone wasn't allowed to start work when it was paired. Pair it again on the computer to allow it.",
        )
        val refused = start.await().exceptionOrNull() as StartFailed
        assertEquals("To start agents from this phone, pair it again on workstation.", refused.describe("workstation", withheld = true))
        // A computer that allows it refuses by its policy, in its own words.
        assertEquals(
            "Couldn't make the worktree. This phone wasn't allowed to start work when it was paired. Pair it again on the computer to allow it.",
            refused.describe("workstation"),
        )
    }

    @Test
    fun anOlderComputerAsksForAnUpdate() = runTest {
        val (controller, connection) = connected()
        val start = async { runCatching { WorkStarter(controller, newId).start(newChannel) } }
        connection.error(connection.expect("worktree.create"), "unknown_op", "Unknown op")
        val failed = start.await().exceptionOrNull() as StartFailed
        assertEquals("Update cagents on workstation to do this.", failed.describe("workstation"))
    }

    @Test
    fun workOptionsAnswerWithWhatCanStart() = runTest {
        val (controller, connection) = connected("start_work")
        val options = async { controller.workOptions(PROJECT, "feature/invoices") }
        val request = connection.expect("work.options")
        assertEquals("feature/invoices", request.param("worktree"))
        connection.send("""{"type":"ok","id":${request.id},"start":{"providers":[{"id":"claude","label":"Claude Code","surfaces":["chat","hologram"]}],"default_provider":"claude"}}""")
        val start = options.await()
        assertEquals(listOf(Surface.Chat, Surface.Unknown), start.providers.single().surfaces)
        assertFalse(start.canCreateWorktrees)

        val missing = async { runCatching { controller.workOptions(PROJECT) } }
        connection.ok(connection.expect("work.options"))
        assertTrue(missing.await().isFailure)
    }

    @Test
    fun aNewChatsCommandsAreThoseOfItsPlace() = runTest {
        val (controller, connection) = connected("start_work", "start_commands")
        val commands = async { controller.workCommands(Call.ReadWorkCommands(PROJECT, "feature/invoices", "claude", "claude/work")) }
        val request = connection.expect("work.commands")
        assertEquals(listOf("feature/invoices", "claude", "claude/work"), listOf("worktree", "provider", "account").map { request.param(it) })
        connection.send("""{"type":"ok","id":${request.id},"catalog":{"commands":[{"name":"context","description":"Show current context usage"}]}}""")
        assertEquals(listOf(SlashCommand("context", "Show current context usage")), commands.await().commands)

        val missing = async { runCatching { controller.workCommands(Call.ReadWorkCommands(PROJECT, null, "claude")) } }
        connection.ok(connection.expect("work.commands"))
        assertTrue(missing.await().isFailure)
    }

    // -----------------------------------------------------------------------
    // The sheet's choices

    private val claude = StartProvider(
        "claude", "Claude Code", listOf(Surface.Chat, Surface.Terminal),
        listOf(PermissionMode("manual", "Ask before edits"), PermissionMode("acceptEdits", "Auto-accept edits")),
        defaultPermissionMode = "acceptEdits",
    )
    private val terminalOnly = StartProvider("codex", "Codex", listOf(Surface.Terminal))
    private val future = StartProvider("hal", "HAL", listOf(Surface.Unknown))
    private val options = WorkOptions(listOf(future, terminalOnly, claude), defaultProvider = "claude", canCreateWorktrees = true, worktrees = listOf("feature/invoices"))

    @Test
    fun theComputersDefaultsFillInWhatThePersonLeaves() {
        val resolved = StartChoices().resolve(options)
        // One that starts only in a terminal has no chat to offer.
        assertEquals(listOf(claude), resolved.providers)
        assertEquals(Surface.Chat, resolved.kind)
        assertEquals(claude, resolved.provider)
        assertEquals("acceptEdits", resolved.permissionMode?.id)
        assertEquals(CheckoutChoice.Main, resolved.checkout)

        // Without a default, the first that starts a chat.
        assertEquals(codex, StartChoices().resolve(twoAgents.copy(defaultProvider = null)).provider)
    }

    private val codex = StartProvider(
        "codex", "Codex", listOf(Surface.Chat, Surface.Terminal), listOf(PermissionMode("readOnly"), PermissionMode("yolo")),
        models = listOf(ModelChoice("gpt-5.5", "GPT-5.5", listOf("low", "high"), "low"), ModelChoice("gpt-5.5-mini", "GPT-5.5 mini")),
        defaultModel = "gpt-5.5",
    )
    private val twoAgents get() = WorkOptions(listOf(codex, twoAccounts, terminalOnly), defaultProvider = "claude")

    @Test
    fun choosingAModelDecidesTheAgent() {
        val start = StartChoices(permissionMode = ModePick("manual"), account = "claude/work", checkout = CheckoutChoice.New)
        val groups = StartChoices().modelGroups(twoAgents)
        assertEquals(listOf("Codex", "Claude Code"), groups.map { it.provider.label })
        assertEquals(listOf("Default (GPT-5.5)", "GPT-5.5 mini"), groups[0].rows.map { it.label })
        assertEquals(listOf(null, "Haiku 5"), groups.map { it.selectedRow?.label })

        val mini = start.modelGroups(twoAgents)[0].let { it.choose(it.rows[1]) }
        // Permissions and account are one agent's own; the worktree is the chat's.
        assertEquals(StartChoices("codex", checkout = CheckoutChoice.New, model = ModelPick("gpt-5.5-mini", null)), mini)
        val request = assertNotNull(mini.copy(checkout = CheckoutChoice.Main).resolve(twoAgents).request(PROJECT, null, "", "", "Fix it."))
        assertEquals(Triple("codex", "gpt-5.5-mini", Surface.Chat), Triple(request.provider, request.model, request.surface))

        // Another model of the same agent keeps the rest.
        val haiku = StartChoices(permissionMode = ModePick("manual")).modelGroups(twoAgents)[1].let { group -> group.choose(group.rows.first { it.id == "haiku" }) }
        assertEquals(StartChoices("claude", ModePick("manual"), model = ModelPick("haiku", "low")), haiku)
    }

    @Test
    fun anOlderComputerOffersEachAgentOnItsDefault() {
        val older = WorkOptions(listOf(claude, StartProvider("codex", "Codex", listOf(Surface.Chat))), defaultProvider = "claude")
        val groups = StartChoices().modelGroups(older)
        assertEquals(listOf("Default model", "Default model"), groups.map { it.shown.modelLabel })
        assertEquals(listOf(true, false), groups.map { it.selected })
        val shown = groups[1].choices.resolve(older)
        assertEquals("Codex", shown.provider?.label)
        val request = assertNotNull(shown.request(PROJECT, null, "", "", "Fix it."))
        assertEquals(listOf("codex", null, null), listOf(request.provider, request.model, request.reasoning))
    }

    @Test
    fun whatWasUsedLastIsTheStart() {
        val asked = AgentChoice(Surface.Chat, "codex", "yolo", "gpt-5.5", "high")
        val last = LastStart.decode(LastStart().then(AgentChoice(Surface.Chat, "claude", "manual", "opus", "high"), twoAgents).then(asked, twoAgents).encode())
        val shown = StartChoices().resolve(twoAgents, last)
        assertEquals("GPT-5.5 · High", shown.modelLabel)
        assertEquals(listOf("codex", "gpt-5.5", "high"), listOf(shown.provider?.id, shown.model, shown.reasoning))
        // Each agent keeps its own.
        val claude = StartChoices().modelGroups(twoAgents, last).first { it.provider.id == "claude" }.shown
        assertEquals(listOf("opus", "high"), listOf(claude.model, claude.reasoning))
    }

    @Test
    fun aPermissionSettingTheComputerNoLongerOffersIsNotShownByItsId() {
        val asked = AgentChoice(Surface.Chat, "codex", "retired_mode")
        val shown = StartChoices().resolve(twoAgents).fixedTo(asked)
        assertEquals("retired_mode", shown.permissionMode?.id)
        assertEquals("Permissions no longer offered", shown.permissionMode?.label)
    }

    @Test
    fun permissionsAreTheComputersEachTime() {
        val usual = StartChoices().resolve(twoAgents)
        val last = LastStart().then(AgentChoice(Surface.Chat, "claude", "yolo", "opus", "high"), twoAgents)
            .then(AgentChoice(Surface.Chat, "codex", "yolo", "gpt-5.5", "high"), twoAgents)
        StartChoices().modelGroups(twoAgents, last).forEach { group ->
            assertEquals(StartChoices(provider = group.provider.id).resolve(twoAgents).permissionMode, group.shown.permissionMode)
        }
        assertEquals(emptyList(), StartChoices().resolve(twoAgents, last).changes(twoAgents))
        assertEquals(usual.permissionMode, StartChoices(provider = usual.provider?.id).resolve(twoAgents, last).permissionMode)
    }

    @Test
    fun whatWasUsedLastGivesWayToTheComputer() {
        // Gone since: the computer's own.
        val gone = LastStart().then(AgentChoice(Surface.Chat, "claude", null, "gone", "high"), choosable)
        val shown = StartChoices().resolve(choosable, gone)
        assertEquals("haiku" to "low", shown.model to shown.reasoning)
        assertEquals(LastStart(), LastStart.decode("{"))

        // Another default made on the computer since comes first.
        val opus = LastStart().then(AgentChoice(Surface.Chat, "claude", null, "opus", "high"), choosable)
        assertEquals("opus", StartChoices().resolve(choosable, opus).model)
        val changed = choosable.copy(providers = choosable.providers.map { if (it.id == "claude") it.copy(reasoning = null) else it })
        assertEquals("haiku" to null, StartChoices().resolve(changed, opus).run { model to reasoning })
        val codex = LastStart().then(AgentChoice(Surface.Chat, "codex", null, null, null), twoAgents.copy(defaultProvider = "claude"))
        assertEquals("codex", StartChoices().resolve(twoAgents.copy(defaultProvider = "claude"), codex).provider?.id)
    }

    @Test
    fun whatTheComputerWouldStartIsNotKept() {
        // Such as a start made before the computer had listed its models.
        val unlisted = twoAgents.copy(defaultProvider = "claude", providers = listOf(claude))
        assertEquals(LastStart(), LastStart().then(AgentChoice(Surface.Chat, "claude", "acceptEdits", null, null), unlisted))
        // Going back to the computer's own forgets the choice before it.
        val picked = LastStart().then(AgentChoice(Surface.Chat, "claude", null, "opus", null), unlisted)
        assertEquals(setOf("claude"), picked.models.keys)
        assertEquals(LastStart(), picked.then(AgentChoice(Surface.Chat, "claude", null, null, null), unlisted))
    }

    @Test
    fun aWorktreesBranchSaysWhatItIsFor() {
        assertEquals("fix-the-invoice-totals-a1b2", worktreeBranch("Fix the invoice totals.", "a1b2"))
        assertEquals("dont-round-the-totals-please-a1b2", worktreeBranch("Don\u2019t round the totals, please: they add up", "a1b2"))
        // No keys or numbers, which would be pushed with it.
        assertEquals("use-a1b2", worktreeBranch("Use sk_live_abc123 4111", "a1b2"))
        assertEquals("chat-a1b2", worktreeBranch("\u00fcberpr\u00fcfen", "a1b2"))
        assertNull(branchProblem(worktreeBranch("x".repeat(12).plus(" ").repeat(9), "a1b2")))
    }

    @Test
    fun anUntouchedStartNamesTheModelClaudesSettingsChoose() {
        fun options(defaultModel: String?) = WorkOptions(
            listOf(claude.copy(models = twoAccounts.models, defaultModel = defaultModel)), defaultProvider = "claude",
        )
        fun shown(defaultModel: String?) = StartChoices().resolve(options(defaultModel))
        // Named, and still not sent as a choice.
        assertEquals("Haiku 5" to null, shown("haiku").let { modelLabel(it) to it.model })
        assertEquals("Default (Opus 5.5)", modelLabel(shown("default")))
        // The default stays a choice beside it.
        val rows = shown("haiku").offer.modelRows(null)
        assertEquals(listOf("default" to "Default (Opus 5.5)", "haiku" to "Haiku 5"), rows.map { it.id to it.label })
        val default = StartChoices().withModel(rows.first(), shown("haiku")).resolve(options("haiku"))
        assertEquals("Default (Opus 5.5)" to "default", modelLabel(default) to default.model)
        // One the list doesn't have isn't passed off as the default.
        assertEquals("Set in Claude's settings" to null, shown(null).let { modelLabel(it) to it.model })
    }

    @Test
    fun anEffortAloneLeavesTheModelToClaudesSettings() {
        val models = twoAccounts.models.map { it.copy(reasoning = listOf("low", "high")) }
        fun chosen(defaultModel: String?): Pair<String?, String?> {
            val options = WorkOptions(listOf(claude.copy(models = models, defaultModel = defaultModel)), defaultProvider = "claude")
            val own = StartChoices().resolve(options)
            return StartChoices().withReasoning("high", own).resolve(options).let { it.model to it.reasoning }
        }
        // One the settings name, listed or not.
        assertEquals(null to "high", chosen("haiku"))
        assertEquals(null to "high", chosen(null))
        assertEquals("default" to "high", chosen("default"))
        // One the default already names, which the list then leaves out.
        assertEquals(null to "high", chosen("opus"))
    }

    @Test
    fun choicesTheComputerNoLongerOffersFallBack() {
        val stale = StartChoices(permissionMode = ModePick("yolo"), checkout = CheckoutChoice.Worktree("gone"))
        val resolved = stale.resolve(options)
        assertEquals("acceptEdits", resolved.permissionMode?.id)
        assertEquals(CheckoutChoice.Main, resolved.checkout)
        assertEquals(CheckoutChoice.Main, StartChoices(checkout = CheckoutChoice.New).resolve(options.copy(canCreateWorktrees = false)).checkout)
        assertNull(StartChoices().resolve(WorkOptions()).provider)
    }

    private val opus = ModelChoice("opus", "Opus 5.5", listOf("low", "high"), "high")
    private val fast = ModelChoice("haiku", "Haiku 5", listOf("low"))
    private val twoAccounts = claude.copy(
        models = listOf(ModelChoice("default", "Default (Opus 5.5)", listOf("low", "high"), "high"), opus, fast),
        defaultModel = "default",
        model = "haiku",
        reasoning = "low",
        accounts = listOf(
            StartAccount("claude/system", "Personal"),
            StartAccount("claude/work", "Work", offer = StartOffer(listOf(PermissionMode("manual")), models = listOf(opus), defaultModel = "opus")),
        ),
        defaultAccount = "claude/system",
    )
    private val choosable = WorkOptions(listOf(twoAccounts, terminalOnly), defaultProvider = "claude")

    /** The model and effort [shown] starts with. */
    private fun modelLabel(shown: ResolvedStart) =
        listOfNotNull(shown.modelRow.label, shown.reasoning?.let(::reasoningLabel)).joinToString(" · ")

    @Test
    fun theModelAndEffortAreTheComputersUntilChosen() {
        val shown = StartChoices().resolve(choosable)
        assertEquals("Haiku 5 · Low", modelLabel(shown))
        // The effort stays where the new model has it, and goes where it doesn't.
        val high = StartChoices().withModel(shown.offer.modelRow("opus"), shown).let { it.withReasoning("high", it.resolve(choosable)) }
        assertEquals("Opus 5.5 · High", modelLabel(high.resolve(choosable)))
        val back = high.withModel(shown.offer.modelRow("haiku"), high.resolve(choosable)).resolve(choosable)
        assertEquals("haiku" to null, back.model to back.reasoning)
        // The provider's default is a choice of its own, over what the computer remembers.
        val default = StartChoices().withModel(shown.offer.modelRows(shown.model).first(), shown).resolve(choosable)
        assertEquals("Default (Opus 5.5) · Low", modelLabel(default))
        assertEquals("Opus 5.5 · Low", default.modelLabel)
        assertEquals("Default (High)", default.modelRow.defaultReasoningLabel)
        val request = assertNotNull(default.request(PROJECT, "c1", "", "", "Fix it."))
        assertEquals("default" to "low", request.model to request.reasoning)
        // A model gone since falls back to the computer's.
        assertEquals("haiku", StartChoices(model = ModelPick("gone", "high")).resolve(choosable).model)
    }

    @Test
    fun onlyWhatDiffersAndDoesNotShowIsNamed() {
        fun changes(choices: StartChoices) = choices.resolve(choosable).changes(choosable)
        assertEquals(emptyList(), changes(StartChoices()))
        // The model shows by itself.
        val shown = StartChoices().resolve(choosable)
        assertEquals(emptyList(), changes(StartChoices().withModel(shown.offer.modelRow("opus"), shown)))
        assertEquals(listOf("Ask before edits"), changes(StartChoices(permissionMode = ModePick("manual"))))
        // Choosing what it would be anyway changes nothing.
        assertEquals(emptyList(), changes(StartChoices(permissionMode = ModePick("acceptEdits"), account = "claude/system")))
        assertEquals(listOf("Work"), changes(StartChoices(account = "claude/work")))
        val new = StartChoices(checkout = CheckoutChoice.New).resolve(options)
        assertEquals(listOf("New worktree"), new.changes(options))
    }

    @Test
    fun whatStandsInForAChoiceIsSaidUntilThePersonChooses() {
        val replaced = WorkOptions(
            listOf(claude.copy(models = listOf(opus), modelReplaced = "No haiku.", permissionModeReplaced = "No bypass.")),
            defaultProvider = "claude",
            defaultProviderReplaced = "No Codex.",
        )
        val shown = StartChoices().resolve(replaced)
        assertEquals(listOf("No Codex.", "No haiku.", "No bypass."), shown.replaced)
        assertNotNull(shown.request(PROJECT, "c1", "", "", "Fix it."))
        // Each goes with its own choice, even of what stood in.
        val model = StartChoices().withModel(shown.offer.modelRow("opus"), shown)
        assertEquals(listOf("No Codex.", "No bypass."), model.resolve(replaced).replaced)
        val mode = model.copy(permissionMode = ModePick("acceptEdits"))
        assertEquals(listOf("No Codex."), mode.resolve(replaced).replaced)
        assertEquals(emptyList(), mode.copy(provider = "claude").resolve(replaced).replaced)
        // A choice the computer no longer offers is none.
        assertEquals(shown.replaced, StartChoices(permissionMode = ModePick("gone"), model = ModelPick("gone", null)).resolve(replaced).replaced)
    }

    @Test
    fun aChoiceThatIsGoneIsNeverSwappedInSilence() {
        val before = WorkOptions(listOf(claude.copy(models = listOf(opus))), defaultProvider = "claude")
        val chosen = StartChoices(model = ModelPick("opus", null))
        assertEquals(emptyList(), chosen.resolve(before).replaced)
        val renewed = WorkOptions(listOf(claude.copy(models = emptyList())), defaultProvider = "claude")
        assertEquals(listOf("The model you chose isn't offered here now."), chosen.resolve(renewed).replaced)
        assertEquals(
            listOf("The permissions you chose aren't offered here now.", "The account you chose isn't offered here now."),
            StartChoices(permissionMode = ModePick("gone"), account = "gone").resolve(before).replaced,
        )
        // Not even for the one used last, where the computer's own words are of another.
        val sonnet = ModelChoice("sonnet", "Sonnet 5.6")
        val said = WorkOptions(listOf(claude.copy(models = listOf(opus, sonnet), modelReplaced = "No haiku.")), defaultProvider = "claude")
        val last = LastStart().then(AgentChoice(Surface.Chat, "claude", null, "sonnet", null), said)
        val swapped = StartChoices(model = ModelPick("gone", null)).resolve(said, last)
        assertEquals("sonnet", swapped.model)
        assertEquals(listOf("The model you chose isn't offered here now."), swapped.replaced)
        // The default is what starts, whatever an account without a list calls it.
        val default = StartChoices(model = ModelPick("default", null)).resolve(said, last)
        assertNull(default.model)
        assertEquals(emptyList(), default.replaced)
        val gone = StartChoices("codex", ModePick("gone"), account = "gone", model = ModelPick(null, null))
        val shown = gone.resolve(before)
        assertEquals(listOf("The agent you chose isn't offered here now."), shown.replaced)
        // Choosing again settles it.
        val again = gone.withModel(shown.offer.modelRow("opus"), shown)
        assertEquals(StartChoices(provider = "claude", model = ModelPick("opus", null)), again)
        assertEquals(emptyList(), again.resolve(before).replaced)
    }

    @Test
    fun nothingStartsWhileOnlyFreerPermissionsAreLeft() {
        val freer = WorkOptions(listOf(claude.copy(defaultPermissionMode = null, permissionModeReplaced = "Choose.", mustChoosePermissionMode = true)))
        val shown = StartChoices().resolve(freer)
        assertTrue(shown.mustChoosePermissions)
        assertNull(shown.request(PROJECT, "c1", "", "", "Fix it."))
        val chosen = StartChoices(permissionMode = ModePick("acceptEdits")).resolve(freer)
        assertFalse(chosen.mustChoosePermissions)
        assertEquals("acceptEdits", chosen.request(PROJECT, "c1", "", "", "Fix it.")?.permissionMode)
    }

    @Test
    fun aRememberedModelTakesAnEffortWhileItsListIsUnknown() {
        val unlisted = WorkOptions(listOf(claude.copy(models = emptyList(), model = "opus", reasoning = "high")))
        val shown = StartChoices().resolve(unlisted)
        assertEquals("opus · High", modelLabel(shown))
        val own = StartChoices().withReasoning(null, shown)
        assertEquals("opus" to null, own.resolve(unlisted).let { it.model to it.reasoning })
        // And back: the effort the computer remembers stays listed.
        assertEquals(listOf("high"), own.resolve(unlisted).modelRow.reasoning)
        assertEquals("high", own.withReasoning("high", own.resolve(unlisted)).resolve(unlisted).reasoning)
        assertEquals(null to null, StartChoices().withModel(shown.offer.modelRows("opus").first(), shown).resolve(unlisted).let { it.model to it.reasoning })
    }

    @Test
    fun theModelListNamesTheDefaultOnce() {
        val offer = twoAccounts.offer
        assertEquals(listOf("Default (Opus 5.5)", "Haiku 5"), offer.modelRows("haiku").map { it.label })
        assertEquals(listOf("Default (Opus 5.5)", "Opus 5.5", "Haiku 5"), offer.modelRows("opus").map { it.label })
        // A provider that only marks one of its models, or says nothing.
        val marked = StartOffer(models = listOf(opus, fast), defaultModel = "opus")
        assertEquals(listOf(null to "Default (Opus 5.5)", "haiku" to "Haiku 5"), marked.modelRows(null).map { it.id to it.label })
        assertEquals(listOf("low", "high"), marked.modelRow(null).reasoning)
        assertEquals(listOf("Default model", "Opus 5.5", "Haiku 5"), StartOffer(models = listOf(opus, fast)).modelRows(null).map { it.label })
        // Its list unknown, the model the computer remembers is still shown.
        assertEquals(listOf("Default model", "gpt-5.5"), StartOffer(model = "gpt-5.5").modelRows("gpt-5.5").map { it.label })
    }

    @Test
    fun aDatedModelThatRepeatsAnAliasIsHiddenUnlessInUse() {
        val opusAlias = ModelChoice("anthropic/claude-opus-4-5", "Claude Opus 4.5", listOf("low", "high"))
        val opusDated = ModelChoice("anthropic/claude-opus-4-5-20251101", "Claude Opus 4.5", listOf("low", "high"), repeats = opusAlias.id)
        val opus41Alias = ModelChoice("anthropic/claude-opus-4-1", "Claude Opus 4.1")
        val opus41Dated = ModelChoice("anthropic/claude-opus-4-1-20250805", "Claude 4.1 Opus", repeats = opus41Alias.id)
        val sonnetAlias = ModelChoice("anthropic/claude-sonnet-4-0", "Claude Sonnet 4")
        val sonnetDated = ModelChoice("anthropic/claude-sonnet-4-20250514", "Claude Sonnet 4", repeats = sonnetAlias.id)
        val offer = StartOffer(
            models = listOf(opusAlias, opusDated, opus41Alias, opus41Dated, sonnetAlias, sonnetDated),
            defaultModel = opusAlias.id,
        )
        assertEquals(
            listOf(null, opus41Alias.id, sonnetAlias.id),
            offer.modelRows(null).map { it.id },
        )
        // When a dated model is chosen, it stands in place of its alias.
        assertEquals(
            listOf(null, opus41Alias.id, sonnetDated.id),
            offer.modelRows(sonnetDated.id).map { it.id },
        )
        // A dated default hides its alias too, even when their word orders differ.
        val datedDefault = offer.copy(defaultModel = opus41Dated.id)
        assertEquals(
            listOf(null, opusAlias.id, sonnetAlias.id),
            datedDefault.modelRows(null).map { it.id },
        )
        assertEquals("Default (Claude 4.1 Opus)", datedDefault.modelRows(null).first().label)
        // An alias stays when the dated version is not in the list, and a lone dated row stays when its alias is absent.
        assertEquals(listOf(opusAlias.id), listOf(opusAlias).withoutRepeats(opusDated.id).map { it.id })
        assertEquals(listOf(opusDated.id), listOf(opusDated).withoutRepeats(null).map { it.id })
    }

    @Test
    fun anAccountBringsItsOwnModelsAndModes() {
        val shown = StartChoices().resolve(choosable)
        assertEquals("claude/system", shown.account?.id)
        assertEquals("claude/system", shown.request(PROJECT, "c1", "", "", "Fix it.")?.account)
        val work = StartChoices(account = "claude/work", permissionMode = ModePick("acceptEdits"), model = ModelPick("haiku", "low")).resolve(choosable)
        assertEquals("Default (Opus 5.5)", modelLabel(work))
        assertNull(work.permissionMode)
        assertEquals("claude/work", work.request(PROJECT, "c1", "", "", "Fix it.")?.account)
        // Picked by the computer as it starts, none is named.
        val switching = StartChoices().resolve(WorkOptions(listOf(twoAccounts.copy(defaultAccount = null))))
        assertNull(switching.account)
        assertNull(switching.request(PROJECT, "c1", "", "", "Fix it.")?.account)
        assertEquals("Auto", switching.automaticAccountLabel)
        // Another provider starts from its own defaults.
        val other = StartChoices(account = "claude/work", permissionMode = ModePick("manual"), model = ModelPick(null, "low")).withProvider(codex, shown)
        assertEquals(StartChoices("codex"), other)
    }

    @Test
    fun anAccountLeftToTheComputerSaysWhichItPicks() {
        val (personal, work) = twoAccounts.accounts
        fun starting(personal: StartAccount, work: StartAccount, provider: String = "claude") = StartChoices().resolve(
            WorkOptions(listOf(twoAccounts.copy(id = provider, accounts = listOf(personal, work), defaultAccount = null, preferredAccount = personal.id))),
        )
        val shown = starting(personal, work)
        assertEquals("Auto (Personal)", shown.automaticAccountLabel)
        assertEquals("Moves to another account if Personal runs out", shown.automaticAccountDetail)
        // Naming it would keep the agent there.
        assertNull(shown.request(PROJECT, "c1", "", "", "Fix it.")?.account)
        assertNull(shown.automaticAccountProblem)
        // One that may have started may have done so on another.
        assertEquals("Auto", shown.fixedTo(AgentChoice(Surface.Chat, "claude")).automaticAccountLabel)
        assertEquals("Stays on the account it starts on", starting(personal, work, "antigravity").automaticAccountDetail)
        // Another is promised only where the computer knows one to have usage left.
        val spare = work.copy(allowance = Allowance("Weekly", 40))
        val out = personal.copy(limited = true)
        assertEquals("Auto", starting(out, spare).automaticAccountLabel)
        assertEquals("Personal has run out, so another account starts it", starting(out, spare).automaticAccountProblem)
        assertEquals("Personal is signed out, so another account starts it", starting(personal.copy(signedOut = true), spare).automaticAccountDetail)
        val stuck = "Personal has run out, and no other account is known to have usage left"
        assertEquals(stuck, starting(out, work).automaticAccountProblem)
        assertEquals(stuck, starting(out, spare.copy(limited = true)).automaticAccountProblem)
    }

    @Test
    fun aRetryShowsTheAccountItWasAskedForOn() {
        val asked = AgentChoice(Surface.Chat, "claude", "manual", "opus", "high", account = "claude/work")
        val fixed = StartChoices().resolve(choosable).fixedTo(asked)
        assertEquals("Work", fixed.account?.label)
        assertEquals("Opus 5.5 · High", modelLabel(fixed))
        val gone = StartChoices().resolve(options).fixedTo(asked)
        assertEquals("claude/work", gone.request(PROJECT, "c1", "", "", "Fix it.")?.account)
        assertEquals("opus · High", modelLabel(gone))
    }

    @Test
    fun anAccountSaysWhatItHasLeft() {
        val now = 1_700_000_000_000
        fun left(percent: Int, limited: Boolean = false) =
            StartAccount("a", plan = "Max 20x", allowance = Allowance("Weekly", percent, now + 90 * 60_000), limited = limited).standing(now)
        assertEquals("Max 20x · Weekly: 57% left", left(57))
        assertEquals("Max 20x · Weekly: 0% left · resets in 2 h", left(0, limited = true))
        assertEquals("Limited", StartAccount("a", limited = true).standing(now))
        assertEquals("Signed out", StartAccount("a", signedOut = true).standing(now))
        assertEquals("Usage not read yet", StartAccount("a", usageState = AccountUsageState.Unread).standing(now))
        assertEquals("Max 20x · Usage not read yet", StartAccount("a", plan = "Max 20x", usageState = AccountUsageState.Unread).standing(now))
        assertEquals("Usage unavailable", StartAccount("a", usageState = AccountUsageState.Unavailable).standing(now))
        assertEquals("Usage not reported", StartAccount("a", usageState = AccountUsageState.Unreported).standing(now))
        assertNull(StartAccount("a").standing(now))
    }

    @Test
    fun savedConversationModelsAreFormattedCleanlyAndPlaceholdersHidden() {
        assertEquals("Sonnet 4.5", savedModelLabel("claude-sonnet-4-5-20250929"))
        assertEquals("Opus 4.6", savedModelLabel("claude-opus-4-6"))
        assertEquals("Opus 4.6 1m", savedModelLabel("claude-opus-4-6-1m"))
        assertEquals("Haiku 4.5", savedModelLabel("claude-haiku-4-5-20251001"))
        assertEquals("3.5 Sonnet", savedModelLabel("claude-3-5-sonnet-20241022"))
        assertEquals("GPT-5.4", savedModelLabel("gpt-5.4"))
        assertEquals("GPT-4 32k", savedModelLabel("gpt-4-32k"))
        assertEquals("GPT-5.3 Codex", savedModelLabel("gpt-5.3-codex"))
        assertEquals("Gemini 2.5 Pro", savedModelLabel("gemini-2.5-pro"))
        assertEquals("Opus 5.6", savedModelLabel("Opus 5.6"))
        assertEquals("Opus 5.6", savedModelLabel("Default (Opus 5.6)"))
        assertEquals("Sonnet 4.5", savedModelLabel("Default (claude-sonnet-4-5-20250929)"))
        for (unknown in listOf(null, "", "   ", "default", "Default model", "Default (recommended)", "Default (   )", "Set in Claude's settings")) {
            assertNull(savedModelLabel(unknown), "expected null for $unknown")
        }
    }

    @Test
    fun startWaitsForWhatItNeeds() {
        val resolved = StartChoices(checkout = CheckoutChoice.New).resolve(options)
        assertNull(resolved.request(PROJECT, null, "", "fix/totals", "  "))
        assertNull(resolved.request(PROJECT, null, "", "", "Fix it."))
        assertNull(resolved.request(PROJECT, null, "", "-x", "Fix it."))
        assertEquals(
            StartRequest(StartPlace.NewChannel(PROJECT, "Totals", Checkout.NewWorktree("fix/totals")), Surface.Chat, "claude", "acceptEdits", "Fix it."),
            resolved.request(PROJECT, null, " Totals ", "fix/totals", "Fix it."),
        )
        // In a channel, the checkout and name are the channel's.
        assertEquals(
            StartRequest(StartPlace.InChannel("c1"), Surface.Chat, "claude", "acceptEdits", "Fix it."),
            resolved.request(PROJECT, "c1", "ignored", "", "Fix it."),
        )
        assertNull(StartChoices().resolve(WorkOptions()).request(PROJECT, null, "", "", "Fix it."))
    }

    @Test
    fun namesAndMessagesAreHeldToWhatTheComputerTakes() {
        assertNull(branchProblem(""))
        assertNull(branchProblem("fix/totals"))
        assertNull(branchProblem("release-1.2_rc"))
        assertEquals("A branch name can't start or end with a space.", branchProblem("fix "))
        listOf("-x", "fix totals", "fix/ümlaut", "a".repeat(81), "..").forEach { assertTrue(branchProblem(it) != null, it) }
        assertNull(promptProblem("Fix it."))
        assertTrue(promptProblem("é".repeat(128 * 1024 + 1)) != null)
        // Within the size, but six bytes each once escaped for the request's line.
        assertTrue(promptProblem("\u0001".repeat(200 * 1024)) != null)
        assertNull(promptProblem("\n".repeat(200 * 1024)))
    }
}
