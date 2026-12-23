package dev.cagents.mobile.protocol

import kotlinx.serialization.KSerializer
import kotlinx.serialization.SerializationException
import kotlinx.serialization.descriptors.SerialDescriptor
import kotlinx.serialization.descriptors.buildClassSerialDescriptor
import kotlinx.serialization.encoding.Decoder
import kotlinx.serialization.encoding.Encoder
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonDecoder
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonObjectBuilder
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.decodeFromJsonElement
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonObject

/** The JSON settings docs/mobile-api.md#compatibility asks a client to use. */
val WireJson = Json {
    ignoreUnknownKeys = true
    explicitNulls = false
    encodeDefaults = true
}

// ---------------------------------------------------------------------------
// Server to client
// ---------------------------------------------------------------------------

/** One line from the bridge. */
sealed interface ServerLine {
    data class WelcomeLine(val welcome: Welcome) : ServerLine

    /**
     * An answer: [page] for a detail read, and for starting work what
     * `work.options` offers ([start]), the worktree, channel and agent
     * made, and the agent's [session] once the computer has one, or the
     * [history] of a terminal.
     */
    data class Ok(
        val id: Long,
        val page: DetailPage? = null,
        val start: WorkOptions? = null,
        val worktree: String? = null,
        val channel: String? = null,
        val agent: String? = null,
        val session: String? = null,
        val history: TerminalHistory? = null,
    ) : ServerLine

    /** [id] is null for an error that answers no request. */
    data class Error(val id: Long?, val error: RemoteError) : ServerLine
    data class EventLine(val event: Event) : ServerLine

    /** A message type this app doesn't know; ignored. */
    data class Unknown(val type: String?) : ServerLine
}

sealed interface Event {
    /** [projects] is null from a computer whose cagents predates them. */
    data class Sessions(val sessions: List<Session>, val projects: List<Project>? = null) : Event
    data class Notifications(val notices: List<Notice>) : Event
    data class TerminalScreenUpdated(val screen: TerminalScreen) : Event
    data class TerminalWatchEnded(val ending: TerminalEnded) : Event
    data class Conversation(val update: ConversationUpdate) : Event
    data class ConversationEnded(val session: String, val message: String) : Event
    data class Closing(val message: String) : Event

    /** An event this app doesn't know; ignored. */
    data class Unknown(val name: String?) : Event

    /**
     * Not from the server: a conversation line this app couldn't decode, with
     * the session it named and whether it was a reset.
     */
    data class Unreadable(val session: String, val reset: Boolean, val reason: String) : Event
}

/** Reads one line from the bridge. Throws [SerializationException] for malformed JSON. */
fun decodeServerLine(line: String): ServerLine {
    val obj = WireJson.parseToJsonElement(line).jsonObject
    return when (val type = obj.string("type")) {
        "welcome" -> ServerLine.WelcomeLine(WireJson.decodeFromJsonElement(obj))
        "ok" -> ServerLine.Ok(
            obj.requireLong("id"),
            obj["page"]?.let { WireJson.decodeFromJsonElement<DetailPage>(it) },
            start = obj["start"]?.let { WireJson.decodeFromJsonElement<WorkOptions>(it) },
            worktree = obj.string("worktree"),
            channel = obj.string("channel"),
            agent = obj.string("agent"),
            session = obj.string("session"),
            history = obj["history"]?.let { WireJson.decodeFromJsonElement<TerminalHistory>(it) },
        )
        "error" -> ServerLine.Error(
            id = obj.long("id"),
            error = obj["error"]?.let { WireJson.decodeFromJsonElement<RemoteError>(it) } ?: RemoteError(),
        )
        "event" -> ServerLine.EventLine(decodeEvent(obj.string("event"), obj["data"] ?: JsonObject(emptyMap())))
        else -> ServerLine.Unknown(type)
    }
}

private fun decodeEvent(name: String?, data: JsonElement): Event = when (name) {
    "sessions" -> WireJson.decodeFromJsonElement<SessionList>(data).let { Event.Sessions(it.sessions, it.projects) }
    "notifications" -> Event.Notifications(WireJson.decodeFromJsonElement<NoticeList>(data).notices)
    "conversation" -> Event.Conversation(WireJson.decodeFromJsonElement(data))
    "terminal_screen" -> Event.TerminalScreenUpdated(WireJson.decodeFromJsonElement(data))
    "terminal_ended" -> Event.TerminalWatchEnded(WireJson.decodeFromJsonElement(data))
    "conversation_ended" -> data.jsonObject.let {
        Event.ConversationEnded(it.string("session").orEmpty(), it.string("message").orEmpty())
    }
    "closing" -> Event.Closing(data.jsonObject.string("message").orEmpty())
    else -> Event.Unknown(name)
}

private fun JsonObject.string(key: String): String? = (this[key] as? JsonPrimitive)?.contentOrNull
private fun JsonObject.long(key: String): Long? = (this[key] as? JsonPrimitive)?.longOrNull
private fun JsonObject.requireLong(key: String): Long =
    long(key) ?: throw SerializationException("missing numeric '$key'")

/**
 * An item's `kind` and its fields sit beside `id`, `role` and the times in one
 * object. A kind this app doesn't know becomes [ItemBody.Unknown] rather than
 * failing the whole update.
 */
object ItemSerializer : KSerializer<Item> {
    override val descriptor: SerialDescriptor = buildClassSerialDescriptor("dev.cagents.mobile.Item")

    override fun deserialize(decoder: Decoder): Item {
        val json = (decoder as? JsonDecoder)?.json
            ?: throw SerializationException("Items decode only from JSON")
        val obj = decoder.decodeJsonElement().jsonObject
        val kind = obj.string("kind").orEmpty()
        val body: ItemBody = when (kind) {
            "text" -> json.decodeFromJsonElement<ItemBody.Text>(obj)
            "command" -> json.decodeFromJsonElement<ItemBody.Command>(obj)
            "changes" -> json.decodeFromJsonElement<ItemBody.Changes>(obj)
            "web_search" -> json.decodeFromJsonElement<ItemBody.WebSearch>(obj)
            "tool" -> json.decodeFromJsonElement<ItemBody.Tool>(obj)
            "image" -> json.decodeFromJsonElement<ItemBody.Image>(obj)
            "delivery" -> json.decodeFromJsonElement<ItemBody.Delivery>(obj)
            else -> ItemBody.Unknown(kind)
        }
        return Item(
            id = obj.string("id") ?: throw SerializationException("item without an id"),
            role = obj["role"]?.let { json.decodeFromJsonElement<Role>(it) } ?: Role.Unknown,
            body = body,
            startedAt = obj.long("started_at"),
            at = obj.long("at"),
            // A step the app can't read leaves the item without one rather than failing the update.
            step = (obj["step"] as? JsonObject)?.let { runCatching { json.decodeFromJsonElement<StepTitle>(it) }.getOrNull() },
        )
    }

    override fun serialize(encoder: Encoder, value: Item) =
        throw SerializationException("The app never sends transcript items")
}

// ---------------------------------------------------------------------------
// Client to server
// ---------------------------------------------------------------------------

enum class SendMode(val wire: String) {
    /** Start a turn, or follow the provider's own default while one runs. */
    Send("send"),

    /** Steer the running turn at its next step. */
    Steer("steer"),

    /** Hold the message until the running turn ends. */
    Queue("queue"),
}

data class FieldAnswer(val field: String, val values: List<String>)

private fun JsonObjectBuilder.putAnswers(answers: List<FieldAnswer>) {
    if (answers.isEmpty()) return
    put("answers", buildJsonArray {
        answers.forEach { answer ->
            add(buildJsonObject {
                put("field", answer.field)
                put("values", buildJsonArray { answer.values.forEach { add(JsonPrimitive(it)) } })
            })
        }
    })
}

/** What the app asks of the bridge: an `op` and its parameters. */
sealed class Call(val op: String) {
    open fun params(): JsonObject? = null

    data object Ping : Call("ping")
    data object WatchSessions : Call("sessions.watch")
    data object UnwatchSessions : Call("sessions.unwatch")
    data object WatchNotifications : Call("notifications.watch")
    data object UnwatchNotifications : Call("notifications.unwatch")

    data class AcknowledgeNotification(val id: String) : Call("notification.acknowledge") {
        override fun params() = buildJsonObject { put("id", id) }
    }

    /**
     * Asks the computer to wake this phone at [endpoint], encrypting each
     * wake to [p256dh] and [auth]. [fingerprint], sent as `phone`, is the
     * phone's SSH key, as the computer's authorized_keys shows it, which the
     * registration belongs to; [signature] is that key's over
     * [PushProof.register] with this connection's challenge.
     */
    data class RegisterPush(
        val fingerprint: String,
        val endpoint: String,
        val p256dh: String,
        val auth: String,
        val signature: String,
    ) : Call("notifications.register") {
        override fun params() = buildJsonObject {
            put("phone", fingerprint)
            put("endpoint", endpoint)
            put("p256dh", p256dh)
            put("auth", auth)
            put("signature", signature)
        }

        // The endpoint and keys address this phone; they stay out of logs.
        override fun toString() = "RegisterPush($fingerprint)"
    }

    /**
     * Asks the computer to stop waking the phone whose SSH key is
     * [fingerprint]; [signature] is that key's over [PushProof.unregister].
     */
    data class UnregisterPush(val fingerprint: String, val signature: String) : Call("notifications.unregister") {
        override fun params() = buildJsonObject {
            put("phone", fingerprint)
            put("signature", signature)
        }

        override fun toString() = "UnregisterPush($fingerprint)"
    }

    sealed class OnSession(op: String) : Call(op) {
        abstract val session: String
        override fun params(): JsonObject = buildJsonObject { put("session", session) }
    }

    data class WatchConversation(override val session: String) : OnSession("conversation.watch")
    data class UnwatchConversation(override val session: String) : OnSession("conversation.unwatch")
    data class WatchTerminal(override val session: String) : OnSession("terminal.watch")
    data class UnwatchTerminal(override val session: String) : OnSession("terminal.unwatch")

    /** Reads the newest rows of the terminal the phone watches, its screen's included, or those [above] a page read before, as [TerminalHistory.above] names it. */
    data class ReadTerminalHistory(override val session: String, val above: String? = null) : OnSession("terminal.history") {
        override fun params() = buildJsonObject {
            put("session", session)
            above?.let { put("above", it) }
        }
    }


    /**
     * What the person types into the terminal the phone watches, under
     * [Feature.TerminalInput]. It may be a password, so what was typed stays
     * out of logs.
     *
     * A key and a text name the `screen` they were typed on by its
     * [TerminalScreen.number]. The computer refuses one that would answer a
     * question which wasn't on that screen.
     */
    sealed class TypeInTerminal(op: String) : OnSession(op) {
        override fun toString() = "$op($session)"
    }

    /** Presses [key], held with the modifiers given. */
    class PressTerminalKey(
        override val session: String,
        val screen: Long,
        val key: TerminalKey,
        val ctrl: Boolean = false,
        val alt: Boolean = false,
        val shift: Boolean = false,
    ) : TypeInTerminal("terminal.key") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("screen", screen)
            put("key", key.json)
            if (ctrl) put("ctrl", true)
            if (alt) put("alt", true)
            if (shift) put("shift", true)
        }
    }

    /** Pastes [text] as the desktop does; [submit] presses Enter after it, unless the paste is refused. */
    class PasteTerminal(override val session: String, val screen: Long, val text: String, val submit: Boolean = false) :
        TypeInTerminal("terminal.paste") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("screen", screen)
            put("text", text)
            if (submit) put("submit", true)
        }
    }

    /**
     * Answers the [TerminalPrompt] whose ID is [prompt] with its choice
     * [number]. The computer refuses it once the terminal asks something else.
     */
    class ChooseInTerminal(override val session: String, val prompt: String, val number: Int) :
        TypeInTerminal("terminal.choose") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("prompt", prompt)
            put("number", number)
        }
    }

    data class RefreshReadCheckpoint(override val session: String) : OnSession("conversation.read_checkpoint")
    data class ReadConversation(override val session: String, val checkpoint: String) : OnSession("conversation.read") {
        override fun params(): JsonObject = buildJsonObject {
            put("session", session)
            put("checkpoint", checkpoint)
        }
    }
    data class LoadEarlier(override val session: String) : OnSession("conversation.load_earlier")
    data class Interrupt(override val session: String) : OnSession("conversation.interrupt")
    data class SendQueuedNow(override val session: String) : OnSession("conversation.send_queued_now")
    data class Compact(override val session: String) : OnSession("conversation.compact")

    data class RemoveQueued(override val session: String, val id: String) : OnSession("conversation.remove_queued") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("id", id)
        }
    }

    data class SetModel(override val session: String, val model: String, val reasoning: String? = null) :
        OnSession("conversation.set_model") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("model", model)
            reasoning?.let { put("reasoning", it) }
        }
    }

    data class SetPermissionMode(override val session: String, val mode: String) :
        OnSession("conversation.set_permission_mode") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("mode", mode)
        }
    }

    data class SetFastMode(override val session: String, val enabled: Boolean) :
        OnSession("conversation.set_fast_mode") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("enabled", enabled)
        }
    }

    data class ReadDetail(
        override val session: String,
        val item: String,
        val kind: DetailKind,
        val path: String? = null,
        val cursor: String? = null,
    ) : OnSession("conversation.${kind.wire}") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("item", item)
            path?.let { put("path", it) }
            cursor?.let { put("cursor", it) }
        }
    }

    data class SendImage(
        override val session: String,
        val text: String,
        val mode: SendMode,
        val image: ImageAttachment,
    ) : OnSession("conversation.send_image") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
            put("name", image.name)
            put("png_base64", image.pngBase64)
        }
    }

    /**
     * A message with 1 to [MAX_UPLOAD_IMAGES] PNGs, under [Feature.MultipleImages].
     * [dev.cagents.mobile.client.RemoteController.send] sends a single one as
     * [SendImage], which every computer serving [Feature.ConversationDetails] takes.
     */
    data class SendImages(
        override val session: String,
        val text: String,
        val mode: SendMode,
        val images: List<ImageAttachment>,
    ) : OnSession("conversation.send_images") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
            put("images", buildJsonArray {
                images.forEach { image ->
                    add(buildJsonObject {
                        put("name", image.name)
                        put("png_base64", image.pngBase64)
                    })
                }
            })
        }
    }

    data class Send(override val session: String, val text: String, val mode: SendMode) :
        OnSession("conversation.send") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
        }
    }

    data class Answer(
        override val session: String,
        val request: String,
        val action: String,
        val answers: List<FieldAnswer>,
        /** A note to the agent, for an action whose [Choice.note] is set. */
        val note: String = "",
    ) : OnSession("conversation.answer") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("request", request)
            put("action", action)
            putAnswers(answers)
            if (note.isNotEmpty()) put("note", note)
        }
    }

    /**
     * Answers the request [token] names, and no other, without watching its
     * conversation. Under [Feature.AnswerUnwatched].
     */
    data class AnswerRequest(
        val session: String,
        /** The request's [RequestSummary.token]. */
        val token: String,
        val action: String,
        val answers: List<FieldAnswer> = emptyList(),
        val note: String = "",
    ) : Call("request.answer") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("token", token)
            put("action", action)
            putAnswers(answers)
            if (note.isNotEmpty()) put("note", note)
        }
    }

    /** What a new agent in [project], or in its worktree [worktree], can start on, and the project's worktrees. */
    data class ReadWorkOptions(val project: String, val worktree: String? = null) : Call("work.options") {
        override fun params() = buildJsonObject {
            put("project", project)
            worktree?.let { put("worktree", it) }
        }
    }

    /** Makes a worktree of [project] on the new [branch]; answered with its name. */
    data class CreateWorktree(val project: String, val branch: String) : Call("worktree.create") {
        override fun params() = buildJsonObject {
            put("project", project)
            put("branch", branch)
        }
    }

    /**
     * Adds the channel [channel], a UUID the phone chose, to [project],
     * working in its worktree [worktree] or else its main checkout. An empty
     * [title] leaves it to be named by its first conversation.
     */
    data class CreateChannel(
        val project: String,
        val channel: String,
        val title: String = "",
        val worktree: String? = null,
    ) : Call("channel.create") {
        override fun params() = buildJsonObject {
            put("project", project)
            put("channel", channel)
            if (title.isNotEmpty()) put("title", title)
            worktree?.let { put("worktree", it) }
        }
    }

    /**
     * Starts an agent in [channel] with its first message, [prompt].
     * [idempotencyKey], a UUID the phone chose for this start, makes a
     * repeat answer with the agent already started.
     */
    data class StartSession(
        val channel: String,
        val surface: Surface,
        val provider: String,
        val permissionMode: String?,
        val prompt: String,
        val idempotencyKey: String,
        /** The model shown for the provider; absent is the provider's own default. */
        val model: String? = null,
        /** The reasoning effort shown with [model]; absent is the provider's own default. */
        val reasoning: String? = null,
    ) : Call("session.start") {
        override fun params() = buildJsonObject {
            put("channel", channel)
            put("surface", surface.wire)
            put("provider", provider)
            permissionMode?.let { put("permission_mode", it) }
            model?.let { put("model", it) }
            reasoning?.let { put("reasoning", it) }
            put("prompt", prompt)
            put("idempotency_key", idempotencyKey)
        }

        // The first message is the person's own words; it stays out of logs.
        override fun toString() = "StartSession($channel, ${surface.wire}, $provider, $idempotencyKey)"
    }
}

/** A key on a terminal's keyboard, as `terminal.key` names it. */
sealed interface TerminalKey {
    val json: JsonElement

    enum class Named(wire: String) : TerminalKey {
        Enter("enter"),
        Escape("escape"),
        Tab("tab"),
        Backspace("backspace"),
        Up("up"),
        Down("down"),
        Left("left"),
        Right("right"),
        PageUp("page_up"),
        PageDown("page_down");

        override val json = JsonPrimitive(wire)
    }

    /** A key by the character it types, without Ctrl or Alt: `c` for Ctrl+C. */
    data class Character(val character: Char) : TerminalKey {
        override val json get() = buildJsonObject { put("character", character.toString()) }
    }
}

fun encodeRequest(id: Long, call: Call): String = buildJsonObject {
    put("type", "request")
    put("id", id)
    put("op", call.op)
    call.params()?.let { put("params", it) }
}.toString()

fun encodeHello(clientName: String, clientVersion: String): String = buildJsonObject {
    put("type", "hello")
    put("api_min", MIN_API_VERSION)
    put("api_max", API_VERSION)
    putJsonObject("client") {
        put("name", clientName)
        put("version", clientVersion)
    }
}.toString()

