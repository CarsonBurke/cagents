package dev.cagents.mobile.protocol

import kotlinx.serialization.KSerializer
import kotlinx.serialization.SerializationException
import kotlinx.serialization.descriptors.SerialDescriptor
import kotlinx.serialization.descriptors.buildClassSerialDescriptor
import kotlinx.serialization.encoding.Decoder
import kotlinx.serialization.encoding.Encoder
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonDecoder
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonObjectBuilder
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.decodeFromJsonElement
import kotlinx.serialization.json.encodeToJsonElement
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
     * An answer: [page] for a detail or a changed file, for starting work
     * what `work.options` offers ([start]) and the commands a new chat can
     * begin with ([catalog]), the worktree, channel and agent made, and the agent's [session] once the computer has one, the
     * [history] of a terminal, for work in progress its [pullRequest] or its
     * [changes], its [next] steps or what one of them [done], the [saved]
     * conversations found, the computer's [accounts], or the [limit] a
     * conversation waits out.
     */
    data class Ok(
        val id: Long,
        val page: DetailPage? = null,
        val start: WorkOptions? = null,
        val catalog: Catalog? = null,
        val worktree: String? = null,
        val channel: String? = null,
        val agent: String? = null,
        val session: String? = null,
        val history: TerminalHistory? = null,
        val pullRequest: PullRequestPage? = null,
        val changes: WorkChanges? = null,
        val saved: SavedConversations? = null,
        val next: WorkNext? = null,
        val merge: MergeOffer? = null,
        val done: WorkDone? = null,
        val stewarding: Stewarding? = null,
        val accounts: Accounts? = null,
        val limit: LimitWait? = null,
        val received: Long? = null,
        val message: MessageOutcome? = null,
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
    data class WorkUpdated(val work: Work) : Event

    /** [Welcome.computers] as they are now. */
    data class Computers(val computers: List<IntroducedComputer>) : Event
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
            catalog = obj["catalog"]?.let { WireJson.decodeFromJsonElement<Catalog>(it) },
            worktree = obj.string("worktree"),
            channel = obj.string("channel"),
            agent = obj.string("agent"),
            session = obj.string("session"),
            history = obj["history"]?.let { WireJson.decodeFromJsonElement<TerminalHistory>(it) },
            pullRequest = obj["pull_request"]?.let { WireJson.decodeFromJsonElement<PullRequestPage>(it) },
            changes = obj["changes"]?.let { WireJson.decodeFromJsonElement<WorkChanges>(it) },
            saved = obj["saved"]?.let { WireJson.decodeFromJsonElement<SavedConversations>(it) },
            next = obj["next"]?.let { WireJson.decodeFromJsonElement<WorkNext>(it) },
            merge = obj["merge"]?.let { WireJson.decodeFromJsonElement<MergeOffer>(it) },
            done = obj["done"]?.let { WireJson.decodeFromJsonElement<WorkDone>(it) },
            stewarding = obj["stewarding"]?.let { WireJson.decodeFromJsonElement<Stewarding>(it) },
            accounts = obj["accounts"]?.let { WireJson.decodeFromJsonElement<Accounts>(it) },
            limit = obj["limit"]?.let { WireJson.decodeFromJsonElement<LimitWait>(it) },
            received = obj.long("received"),
            message = obj["message"]?.let { WireJson.decodeFromJsonElement<MessageOutcome>(it) },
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
    "computers" -> Event.Computers(WireJson.decodeFromJsonElement<IntroducedComputerList>(data).computers)
    "work" -> Event.WorkUpdated(WireJson.decodeFromJsonElement(data))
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
            pictures = (obj["pictures"] as? JsonArray).orEmpty().mapNotNull {
                runCatching { json.decodeFromJsonElement<Picture>(it) }.getOrNull()
            },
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

private fun imageUploads(images: List<ImageAttachment>) = buildJsonArray {
    images.forEach { image ->
        add(buildJsonObject {
            put("name", image.name)
            put("png_base64", image.pngBase64)
        })
    }
}

/** What the app asks of the bridge: an `op` and its parameters. */
sealed class Call(val op: String) {
    open fun params(): JsonObject? = null

    data object Ping : Call("ping")
    data object WatchSessions : Call("sessions.watch")
    data object UnwatchSessions : Call("sessions.unwatch")
    data object WatchNotifications : Call("notifications.watch")
    data object UnwatchNotifications : Call("notifications.unwatch")

    data object WatchWork : Call("work.watch")
    data object UnwatchWork : Call("work.unwatch")

    /** Reads the pull request of the [WorkItem] [item] from GitHub. */
    data class ReadPullRequest(val item: String) : Call("work.pull_request") {
        override fun params() = buildJsonObject { put("item", item) }
    }

    /** Reads what the [WorkItem] [item] changes: the commits of [range], a [PullRequestPage.range], else what its branch has on the computer. */
    data class ReadWorkChanges(val item: String, val range: String? = null) : Call("work.changes") {
        override fun params() = buildJsonObject {
            put("item", item)
            range?.let { put("range", it) }
        }
    }

    /**
     * Reads one changed file's patch a page at a time: what the commits of
     * [range], a [WorkChanges.range], change in it, or without one what is
     * uncommitted. [path] and [from] are as the item's changes list the file.
     */
    data class ReadWorkFile(
        val item: String,
        val path: String,
        val from: String? = null,
        val range: String? = null,
        val cursor: String? = null,
    ) : Call("work.file") {
        override fun params() = buildJsonObject {
            put("item", item)
            put("path", path)
            from?.let { put("from", it) }
            range?.let { put("range", it) }
            cursor?.let { put("cursor", it) }
        }
    }

    /** Reads what can be done next with the [WorkItem] [item]. */
    data class ReadWorkNext(val item: String) : Call("work.next") {
        override fun params() = buildJsonObject { put("item", item) }
    }

    /** Commits what the [CommitOffer] named [seen] listed: everything, or with [stagedOnly] its [CommitOffer.stagedAlone]. */
    data class CommitWork(val item: String, val seen: String, val message: String, val stagedOnly: Boolean = false) : Call("work.commit") {
        override fun params() = buildJsonObject {
            put("item", item)
            put("seen", seen)
            put("message", message)
            if (stagedOnly) put("staged_only", true)
        }
    }

    /** Pushes what the [BranchPush] named [seen] listed, where it said. */
    data class PushWork(val item: String, val seen: String) : Call("work.push") {
        override fun params() = buildJsonObject {
            put("item", item)
            put("seen", seen)
        }
    }

    /** Opens the pull request the [PullRequestOffer] named [seen] described, in the person's words. */
    data class OpenPullRequest(
        val item: String,
        val seen: String,
        val title: String,
        val body: String = "",
        val draft: Boolean = false,
    ) : Call("work.open_pull_request") {
        override fun params() = buildJsonObject {
            put("item", item)
            put("seen", seen)
            put("title", title)
            if (body.isNotEmpty()) put("body", body)
            if (draft) put("draft", true)
        }
    }

    /** Reads what merging the pull request of [item] would do; [shown] is the commit of it the person was looking at. */
    data class AskMerge(val item: String, val shown: String? = null) : Call("work.merge_question") {
        override fun params() = buildJsonObject {
            put("item", item)
            shown?.let { put("shown", it) }
        }
    }

    /** Merges what the [MergeOffer] named [seen] described: with [anyway], despite all it said stands against it. */
    data class MergePullRequest(val item: String, val seen: String, val message: MergeWords? = null, val anyway: Boolean = false) : Call("work.merge") {
        override fun params() = buildJsonObject {
            put("item", item)
            put("seen", seen)
            message?.let { put("message", WireJson.encodeToJsonElement(it)) }
            if (anyway) put("anyway", true)
        }
    }

    /** Reads how [item] stands in the steward queue; it and the two below answer with a [Stewarding]. */
    data class ReadStewarding(val item: String) : Call("work.stewarding") {
        override fun params() = buildJsonObject { put("item", item) }
    }

    /** Queues [item] for an automation to steward, leaving its merge to the person. */
    data class StewardWork(val item: String) : Call("work.steward") {
        override fun params() = buildJsonObject { put("item", item) }
    }

    /** Takes [item] off the steward queue. */
    data class UnstewardWork(val item: String) : Call("work.unsteward") {
        override fun params() = buildJsonObject { put("item", item) }
    }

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

    /**
     * Follows a conversation. [returning] says whether the person comes back
     * to the one they had open, whose place the computer kept, or opens it.
     */
    data class WatchConversation(override val session: String, val returning: Boolean? = null) : OnSession("conversation.watch") {
        override fun params() = buildJsonObject {
            put("session", session)
            returning?.let { put("returning", it) }
        }
    }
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

    data class RefreshReadCheckpoint(override val session: String) : OnSession("conversation.read_checkpoint")
    data class ReadConversation(override val session: String, val checkpoint: String) : OnSession("conversation.read") {
        override fun params(): JsonObject = buildJsonObject {
            put("session", session)
            put("checkpoint", checkpoint)
        }
    }
    data class LoadEarlier(override val session: String) : OnSession("conversation.load_earlier")

    /**
     * Shows the newest items again where [ConversationState.hasLater] says
     * they are left out. [following] says the app asks by itself, which moves
     * no window that others read.
     */
    data class ShowLatest(override val session: String, val following: Boolean = false) : OnSession("conversation.latest") {
        override fun params() = buildJsonObject {
            put("session", session)
            if (following) put("following", true)
        }
    }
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
        /** The [Picture.id] of one of the item's [Item.pictures]; without it, the image the item is. */
        val picture: String? = null,
    ) : OnSession("conversation.${kind.wire}") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("item", item)
            path?.let { put("path", it) }
            picture?.let { put("picture", it) }
            cursor?.let { put("cursor", it) }
        }
    }

    data class SendImage(
        override val session: String,
        val text: String,
        val mode: SendMode,
        val image: ImageAttachment,
        /** As in [Send]. */
        val key: String? = null,
    ) : OnSession("conversation.send_image") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
            put("name", image.name)
            put("png_base64", image.pngBase64)
            key?.let { put("key", it) }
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
        /** As in [Send]. */
        val key: String? = null,
    ) : OnSession("conversation.send_images") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
            put("images", imageUploads(images))
            key?.let { put("key", it) }
        }
    }

    /**
     * One part of a file for a message, in order, each once the last was
     * answered. The computer holds the file under [upload] until
     * [SendFiles] or [DiscardFiles] names it, or the connection ends.
     */
    data class StageFile(
        /** A UUID the phone chose for this file. */
        val upload: String,
        val name: String,
        val total: Long,
        val sha256: String,
        val offset: Long,
        val base64: String,
    ) : Call("file.stage") {
        override fun params() = buildJsonObject {
            put("upload", upload)
            put("name", name)
            put("total", total)
            put("sha256", sha256)
            put("offset", offset)
            put("base64", base64)
        }
    }

    /**
     * Asks how much of a file the computer has from an earlier connection,
     * before its first part on this one, under [Feature.ResumeUploads]. The
     * answer is [ServerLine.Ok.received]: the offset of the next part.
     */
    data class ResumeFile(val upload: String, val name: String, val total: Long, val sha256: String) : Call("file.resume") {
        override fun params() = buildJsonObject {
            put("upload", upload)
            put("name", name)
            put("total", total)
            put("sha256", sha256)
        }
    }

    /** Has the computer drop files no message will carry. */
    data class DiscardFiles(val uploads: List<String>) : Call("file.discard") {
        override fun params() = buildJsonObject {
            put("uploads", buildJsonArray { uploads.forEach { add(JsonPrimitive(it)) } })
        }
    }

    /** A message with the [files] staged on this connection, after up to [MAX_UPLOAD_IMAGES] PNGs, under [Feature.AttachFiles]. */
    data class SendFiles(
        override val session: String,
        val text: String,
        val mode: SendMode,
        val images: List<ImageAttachment>,
        val files: List<String>,
        /** As in [Send]. */
        val key: String? = null,
    ) : OnSession("conversation.send_files") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
            put("images", imageUploads(images))
            put("files", buildJsonArray { files.forEach { add(JsonPrimitive(it)) } })
            key?.let { put("key", it) }
        }
    }

    data class Send(
        override val session: String,
        val text: String,
        val mode: SendMode,
        /** A UUID the computer delivers the message at most once under, for [MessageOutcome], under [Feature.MessageKeys]. */
        val key: String? = null,
    ) : OnSession("conversation.send") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("text", text)
            put("mode", mode.wire)
            key?.let { put("key", it) }
        }
    }

    /** Asks what became of the message sent under [key] on a connection to [service], its [Welcome.service]. */
    data class MessageOutcome(val key: String, val service: String) : Call("message.outcome") {
        override fun params() = buildJsonObject {
            put("key", key)
            put("service", service)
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

    /**
     * Finds conversations that ran in the computer's open projects, or in
     * [project], by every word of [query], or the newest without one, after
     * the first [from].
     */
    data class SearchHistory(val query: String = "", val project: String? = null, val from: Int = 0) : Call("history.search") {
        override fun params() = buildJsonObject {
            if (query.isNotEmpty()) put("query", query)
            project?.let { put("project", it) }
            if (from > 0) put("from", from)
        }

        override fun toString() = "SearchHistory(${query.length} characters, from $from)"
    }

    /** Reopens the conversation [session] has, once its provider stopped; answered with the session that runs it now. */
    data class ReopenConversation(val session: String) : Call("history.reopen") {
        override fun params() = buildJsonObject { put("session", session) }
    }

    /**
     * Starts an agent that goes on with [conversation], a
     * [SavedConversation.id], with [prompt] as its next message.
     * [idempotencyKey] is as for [StartSession].
     */
    data class ResumeConversation(val conversation: String, val prompt: String, val idempotencyKey: String) : Call("history.resume") {
        override fun params() = buildJsonObject {
            put("conversation", conversation)
            put("prompt", prompt)
            put("idempotency_key", idempotencyKey)
        }

        override fun toString() = "ResumeConversation($idempotencyKey)"
    }

    /** Reads the computer's accounts and what each had left when it last read them. */
    data object ReadAccounts : Call("accounts.read") {
        override fun params() = JsonObject(emptyMap())
    }

    /**
     * Has [provider]'s new agents start on [account], or, without one, on
     * whichever the computer picks. The person chose from the accounts of
     * [revision]; the computer refuses it when they have changed since, or
     * [account] is no longer signed in as [login], where that is known.
     */
    data class SetDefaultAccount(
        val provider: String,
        val account: String?,
        val revision: Long,
        val login: String? = null,
    ) : Call("accounts.set_default") {
        override fun params() = buildJsonObject {
            put("provider", provider)
            account?.let { put("account", it) }
            login?.let { put("login", it) }
            put("revision", revision)
        }
    }

    /** Reads how the conversation [session] has goes on after a usage limit; answered without one when none stops it. */
    data class ReadLimitWait(val session: String) : Call("limit.read") {
        override fun params() = buildJsonObject { put("session", session) }
    }

    /** Changes how it goes on, and answers with how it does since. */
    data class ChangeLimitWait(val session: String, val change: LimitWaitChange) : Call("limit.change") {
        override fun params() = buildJsonObject {
            put("session", session)
            put("change", change.wire)
        }
    }

    /**
     * What a new agent in [project], or in its worktree [worktree], can start on, and the project's worktrees.
     * [fresh] has the computer first read again the models its list is old of, which can take most of a minute.
     */
    data class ReadWorkOptions(val project: String, val worktree: String? = null, val fresh: Boolean = false) : Call("work.options") {
        override fun params() = buildJsonObject {
            put("project", project)
            worktree?.let { put("worktree", it) }
            if (fresh) put("fresh", true)
        }
    }

    /**
     * The slash commands and skills a new chat with [provider] can begin with in [project], or in its worktree
     * [worktree], on [account], or on the one it would start on. Needs [Feature.StartCommands].
     */
    data class ReadWorkCommands(val project: String, val worktree: String?, val provider: String, val account: String? = null) : Call("work.commands") {
        override fun params() = buildJsonObject {
            put("project", project)
            worktree?.let { put("worktree", it) }
            put("provider", provider)
            account?.let { put("account", it) }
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
        /** The account shown, by its ID; absent lets the computer pick it. */
        val account: String? = null,
    ) : Call("session.start") {
        override fun params() = buildJsonObject {
            put("channel", channel)
            put("surface", surface.wire)
            put("provider", provider)
            permissionMode?.let { put("permission_mode", it) }
            model?.let { put("model", it) }
            reasoning?.let { put("reasoning", it) }
            account?.let { put("account", it) }
            put("prompt", prompt)
            put("idempotency_key", idempotencyKey)
        }

        // The first message is the person's own words; it stays out of logs.
        override fun toString() = "StartSession($channel, ${surface.wire}, $provider, $idempotencyKey)"
    }

    /**
     * Starts a chat as [StartSession] does, whose first message carries
     * [images] and then the [files] staged on this connection, under
     * [Feature.StartAttachments]. [prompt] is never blank. A repeat with the
     * same key needs its files staged only when none was started.
     */
    data class StartAttached(
        val channel: String,
        val provider: String,
        val permissionMode: String?,
        val prompt: String,
        val idempotencyKey: String,
        val images: List<ImageAttachment>,
        val files: List<String>,
        val model: String? = null,
        val reasoning: String? = null,
        val account: String? = null,
    ) : Call("session.start_attached") {
        override fun params() = buildJsonObject {
            put("channel", channel)
            put("provider", provider)
            permissionMode?.let { put("permission_mode", it) }
            model?.let { put("model", it) }
            reasoning?.let { put("reasoning", it) }
            account?.let { put("account", it) }
            put("prompt", prompt)
            put("idempotency_key", idempotencyKey)
            if (images.isNotEmpty()) put("images", imageUploads(images))
            if (files.isNotEmpty()) put("files", buildJsonArray { files.forEach { add(JsonPrimitive(it)) } })
        }

        // As a start without them, it stays out of logs, and so does what goes with it.
        override fun toString() = "StartAttached($channel, $provider, $idempotencyKey)"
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

