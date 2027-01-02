package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.ChangeKind
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.NEWER_ITEMS
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.StepTally
import dev.cagents.mobile.protocol.Subagent
import dev.cagents.mobile.protocol.ToolStatus
import dev.cagents.mobile.protocol.TurnOutcome

// ---------------------------------------------------------------------------
// A conversation read the way the desktop's chat reads it
// (crates/cagents-ui/src/app/chat_ui/turn.rs): a turn's tool steps fold into
// one line that says what they did ("Edited 2 files, ran 3 commands · 1
// failed"), narration and answers stay full prose between them, and the
// files an edit changed show as cards beneath its steps.
// ---------------------------------------------------------------------------

/** One row of the timeline, in display order. */
sealed interface TimelineRow {
    val key: String

    /** The person's message. */
    data class Prompt(val item: Item) : TimelineRow {
        override val key: String get() = "item/${item.id}"
    }

    /** Anything read in full: an answer, narration, a thought, a system line, a delivery, an image. */
    data class Prose(val item: Item) : TimelineRow {
        override val key: String get() = "item/${item.id}"
    }

    /**
     * A group's one step, shown as its own row. Keyed as the strip it
     * becomes once a second step joins it, so an open row stays open.
     */
    data class Step(val item: Item) : TimelineRow {
        override val key: String get() = "steps/${item.id}"
    }

    /**
     * Several steps under the one line that tells them, opened on demand.
     * Its key is its first step's, so it stays open as steps join it.
     */
    data class Steps(
        val steps: List<Item>,
        val summary: String,
        val glyph: StepGlyph,
        /** When its first step started and its last one was heard of, in Unix milliseconds. */
        val startedAt: Long?,
        val endedAt: Long?,
    ) : TimelineRow {
        override val key: String get() = "steps/${steps.first().id}"
        val running: Boolean get() = glyph == StepGlyph.Running
    }

    /** The files a group's edits changed, a card each. */
    data class Edits(val files: List<EditedFile>, val edits: List<Item>) : TimelineRow {
        override val key: String get() = "edits/${edits.first().id}"
    }

    /**
     * The work between one of the person's messages, [prompt], and the
     * agent's answer to it, under the one line that counts it. While [open],
     * the rows it stands for follow it.
     */
    data class Worked(
        val prompt: String,
        /** What was done, as a group's line tells it; empty when no step was taken. */
        val summary: String,
        val glyph: StepGlyph,
        /** How long the agent worked, in milliseconds, as [timeWorked] has it. */
        val tookMs: Long?,
        val open: Boolean,
    ) : TimelineRow {
        override val key: String get() = workedKey(prompt)
    }

    /** A request this phone answered, beneath the item it was answered after. */
    data class Settled(val request: SettledRequest) : TimelineRow {
        override val key: String get() = "settled/${request.request}/${request.after}/${request.at}"
    }

    /** Stands for the newer messages the computer left out, and leads to them. */
    data object Newer : TimelineRow {
        override val key: String get() = "newer"
    }

    /** What the running turn is doing, where no row above says it already. */
    data class Working(val label: String) : TimelineRow {
        override val key: String get() = "working"
    }

    /** Why the turn failed, or what went wrong that still stands. */
    data class Failure(val message: String) : TimelineRow {
        override val key: String get() = "failure"
    }

    /** How the last turn ended, and when; [stop] is the computer's own words where it was stopped. */
    data class Ended(val outcome: TurnOutcome, val at: Long, val stop: String? = null) : TimelineRow {
        override val key: String get() = "ended"
    }

    /** When a reopened conversation at rest was last active, where no finish was seen. */
    data class LastActive(val at: Long) : TimelineRow {
        override val key: String get() = "last_active"
    }
}

/**
 * [rows] grouped by [timeline], with [TimelineRow.Newer] where newer ones are
 * left out, closed as the desktop closes a conversation:
 * while it works, what it is doing, unless a working row already says so;
 * an error that stands; and once at rest, how and when its turn ended.
 * What led to an earlier answer goes under one line, as [folds] has it. A
 * step whose helper failed reads as failed itself, whatever its call said.
 */
fun conversationTimeline(
    rows: List<TranscriptRow>,
    state: ConversationState,
    folds: Folds = Folds.Closed,
    sending: Boolean = false,
): List<TimelineRow> {
    val helpers = state.subagents.associateBy { it.id }
    val atRest = !state.busy && state.requests.isEmpty() && !state.hasLater
    val out = timeline(rows.withFailuresOf(helpers), planShown = state.plan.isNotEmpty(), over = atRest).toMutableList()
    if (state.hasLater) {
        val left = out.indexOfLast { it is TimelineRow.Prose && it.item.id == NEWER_ITEMS }
        if (left >= 0) out[left] = TimelineRow.Newer
    }
    if (state.busy && state.requests.isEmpty()) {
        val label = when {
            state.standing == AgentStanding.Stopping -> "Stopping"
            // Its own work waits for that: no step of its is at work.
            inBackground(state.activity, state.standing, state.background) -> standingText(state.standing, state.background)
            else -> working(out, rows.lastOrNull())
        }
        label?.let { out += TimelineRow.Working(it) }
    }
    val finished = state.finished
    val lastTurn = out.indexOfLast { it is TimelineRow.Prompt } + 1
    // The computer marks a stop where it happened, which other notices can follow; the closing row says it, with its
    // time, instead.
    val stop = if (!state.busy && finished?.at != null && finished.outcome == TurnOutcome.Stopped) {
        (lastTurn..out.lastIndex).lastOrNull { (out[it] as? TimelineRow.Prose)?.item?.stopNotice != null }
            ?.let { (out.removeAt(it) as TimelineRow.Prose).item.stopNotice }
    } else {
        null
    }
    state.error?.takeIf { it.isNotBlank() }?.let { error ->
        // A provider's failure is also an item of the turn it ended, which can arrive before or after the error. The
        // error says it whole, with what to do about it, so while it stands the item gives way.
        (lastTurn..out.lastIndex).lastOrNull { at -> (out[at] as? TimelineRow.Prose)?.item?.failure?.let { said -> error.trimStart().startsWith(said) } == true }
            ?.let { out.removeAt(it) }
        out += TimelineRow.Failure(error)
    }
    // The computer has already told a failure from a notice, such as a
    // message that wasn't sent, in the outcome; an error standing beside it
    // doesn't change how the turn ended.
    if (!state.busy && finished?.at != null) {
        out += TimelineRow.Ended(finished.outcome, finished.at, stop)
    } else if (
        !state.busy &&
        !sending &&
        finished == null &&
        state.lastActive != null &&
        !state.hasLater &&
        !state.loadingEarlier &&
        state.requests.isEmpty() &&
        state.queued.isEmpty() &&
        state.sendNow == null &&
        state.error.isNullOrBlank() &&
        state.activity != Activity.Working &&
        state.activity != Activity.Waiting
    ) {
        out += TimelineRow.LastActive(state.lastActive)
    }
    return foldWork(out, working = state.busy, helpers = helpers, folds = folds)
}

private fun workedKey(prompt: String) = "worked/$prompt"

/** How the [TimelineRow.Worked] lines of a conversation stand, each by its key. */
interface Folds {
    /** Whether the line shows the work it stands for, whose rows it would otherwise [hide]. */
    fun open(key: String, hide: List<TimelineRow>): Boolean

    /** Whether the line was already there, so its work is known to have ended. */
    fun settled(key: String): Boolean

    data object Closed : Folds {
        override fun open(key: String, hide: List<TimelineRow>) = false
        override fun settled(key: String) = false
    }
}

/**
 * [rows] with each exchange a later message follows folded, as the desktop's
 * `fold_exchanges` does: the work between the person's message and the
 * agent's answer goes under one [TimelineRow.Worked].
 *
 * The answer is the agent's last words, and what came after them stays in
 * view. So does what it had answered before another agent's message or
 * report set it to work again, as its last words may only say that nothing
 * changed since. Work still going on doesn't fold, one of the [helpers] it
 * launched included, which are listed by the step that did; nor a single
 * row, whose own line says as much; nor, while the agent is [working], the exchange
 * before its work when that has no answer: the messages after it may have
 * joined the same work, unless it had stopped or failed, or had folded
 * before. Without an answer, the thought the work ended on stays in view.
 */
internal fun foldWork(rows: List<TimelineRow>, working: Boolean, helpers: Map<String, Subagent>, folds: Folds): List<TimelineRow> {
    val heads = rows.indices.filter { rows[it].opensExchange }
    if (heads.size < 2) return rows
    val out = ArrayList<TimelineRow>(rows.size)
    out += rows.subList(0, heads.first())
    for ((at, head) in heads.withIndex()) {
        val next = heads.getOrNull(at + 1)
        val prompt = rows[head] as TimelineRow.Prompt
        val exchange = rows.subList(head + 1, next ?: rows.size)
        out += prompt
        // Only the person's own messages, sent one after another, may stand between it and the newest.
        val mayGoOn = working && next != null && rows.subList(next, heads.last()).all { it.opensExchange }
        val fold = if (next == null) null else fold(prompt.item, exchange, mayGoOn, helpers, folds)
        out += fold ?: exchange
    }
    return out
}

/** [exchange], the rows after [prompt], folded; null where it stays as it is. */
private fun fold(prompt: Item, exchange: List<TimelineRow>, mayGoOn: Boolean, helpers: Map<String, Subagent>, folds: Folds): List<TimelineRow>? {
    if (exchange.any { row -> row.steps.any { stepStatus(it.body).isAtWork || helpers[it.id]?.status.isAtWork } }) return null
    val last = exchange.indexOfLast { it.isAnswer }
    val key = workedKey(prompt.id)
    if (last < 0 && mayGoOn && !exchange.ended && !folds.settled(key)) return null
    val answer = if (last >= 0) wordsFrom(exchange, last) else exchange.indexOfLast { !it.isNotice && !(it is TimelineRow.Prose && isThought(it.item)) } + 1
    val folded = exchange.subList(0, answer)
    // What it answered before something else set it to work again.
    val resumed = folded.indexOfFirst { it.isDelivery }
    val first = if (resumed > 0 && folded[resumed - 1].isAnswer) wordsFrom(folded, resumed - 1) until resumed else IntRange.EMPTY
    val work = folded.filterIndexed { at, _ -> at !in first }
    // A group's edit cards are part of the group.
    val lines = work.withIndex().count { (at, row) -> row !is TimelineRow.Edits || work.getOrNull(at - 1).let { it !is TimelineRow.Steps && it !is TimelineRow.Step } }
    if (lines < 2) return null
    val steps = work.flatMap { it.steps }.filter { isStep(it.body) }
    val glyph = glyph(steps)
    val answered = (exchange.getOrNull(answer) as? TimelineRow.Prose)?.takeIf { last >= 0 }?.item
    val shown = folds.open(key, hide = work)
    val line = TimelineRow.Worked(
        prompt = prompt.id,
        summary = if (steps.isEmpty()) "" else summary(steps, glyph),
        glyph = glyph,
        tookMs = timeWorked(prompt, folded, answered),
        open = shown,
    )
    return listOf(line) + (if (shown) folded else folded.slice(first)) + exchange.subList(answer, exchange.size)
}

/**
 * How long the agent worked on [folded], the rows between [prompt] and its [answer], as the desktop's `time_worked`
 * has it: from the message to the answer, or to the last of the work where there is none, less each wait between an
 * answer and what set the agent to work again. Null where a time that takes is missing.
 */
private fun timeWorked(prompt: Item, folded: List<TimelineRow>, answer: Item?): Long? {
    var began = prompt.at ?: prompt.startedAt ?: return null
    var worked = 0L
    var stretch = folded
    for (at in 1..folded.lastIndex) {
        if (!folded[at].isDelivery || !folded[at - 1].isAnswer) continue
        val ended = folded[at - 1].endedAt ?: return null
        worked += (ended - began).coerceAtLeast(0)
        // What was queued for the agent can be older than its last words.
        began = maxOf(folded[at].items.single().let { it.startedAt ?: it.at } ?: return null, ended)
        stretch = folded.subList(at, folded.size)
    }
    val ended = (if (answer != null) answer.startedAt ?: answer.at else stretch.mapNotNull { it.endedAt }.maxOrNull()) ?: return null
    return worked + (ended - began).coerceAtLeast(0)
}

/** Where the words of the group that ends with the answer at [last] start. */
private fun wordsFrom(rows: List<TimelineRow>, last: Int): Int {
    var from = last
    for (at in last downTo 0) {
        val row = rows[at]
        if (row !is TimelineRow.Prose || row.isDelivery) break
        if (row.isAnswer) from = at
    }
    return from
}

private val ToolStatus?.isAtWork: Boolean get() = this == ToolStatus.Running || this == ToolStatus.Waiting

/** These rows, each step that launched one of [helpers] that failed as one that failed itself, unless it goes on or was refused. */
private fun List<TranscriptRow>.withFailuresOf(helpers: Map<String, Subagent>): List<TranscriptRow> {
    if (helpers.values.none { it.status == ToolStatus.Failed }) return this
    return map { row ->
        val item = (row as? TranscriptRow.Of)?.item
        val tool = item?.body as? ItemBody.Tool
        if (tool == null || helpers[item.id]?.status != ToolStatus.Failed || tool.status.isAtWork || tool.status == ToolStatus.Denied) {
            row
        } else {
            TranscriptRow.Of(item.copy(body = tool.copy(status = ToolStatus.Failed)))
        }
    }
}

/** The person's own message, rather than what an agent or a background task sent. */
private val TimelineRow.opensExchange: Boolean get() = this is TimelineRow.Prompt && item.body !is ItemBody.Delivery

/** What something other than the person sent the agent, which sets it to work. */
private val TimelineRow.isDelivery: Boolean
    get() = when (this) {
        is TimelineRow.Prompt -> item.body is ItemBody.Delivery
        is TimelineRow.Prose -> (item.body as? ItemBody.Delivery)?.let { it.delivery == DeliveryKind.Message || it.delivery == DeliveryKind.Report } == true
        else -> false
    }

/** What the agent says or shows the person. */
private val TimelineRow.isAnswer: Boolean
    get() = this is TimelineRow.Prose && item.role == Role.Assistant && when (val body = item.body) {
        is ItemBody.Text -> !body.thinking
        is ItemBody.Image -> true
        else -> false
    }

/** What the computer or the provider says, such as that the turn was stopped. */
private val TimelineRow.isNotice: Boolean get() = this is TimelineRow.Prose && item.role == Role.System

/** Whether an exchange's closing notices say that its work stopped or failed. */
private val List<TimelineRow>.ended: Boolean
    get() = takeLastWhile { it.isNotice }.any { row -> (row as TimelineRow.Prose).item.let { it.stopNotice != null || it.failure != null } }

/** The items a row of work stands for. */
private val TimelineRow.steps: List<Item>
    get() = when (this) {
        is TimelineRow.Step -> listOf(item)
        is TimelineRow.Steps -> steps
        is TimelineRow.Edits -> edits
        else -> emptyList()
    }

/** The items a row draws. */
private val TimelineRow.items: List<Item>
    get() = when (this) {
        is TimelineRow.Prompt -> listOf(item)
        is TimelineRow.Prose -> listOf(item)
        else -> steps
    }

/** When a row was last heard of. */
private val TimelineRow.endedAt: Long?
    get() = when (this) {
        is TimelineRow.Prose -> item.at ?: item.startedAt
        is TimelineRow.Prompt -> item.at ?: item.startedAt
        else -> steps.mapNotNull { it.at ?: it.startedAt }.maxOrNull()
    }

/**
 * Whether to go on to the newest messages for someone [following] the end:
 * this is the first state to leave them out, as [leftOut] says of the one
 * before. Someone reading further up keeps their place.
 */
fun ConversationState.leavesBehind(leftOut: Boolean, following: Boolean) = hasLater && !leftOut && following

/**
 * The chat's first message, once it is held. Null as well where the
 * provider's own words come first: it may have left earlier messages out,
 * and says so there. As `first_message` in chat_ui/beginning.rs.
 */
val Conversation.firstMessage: Item?
    get() = items.firstOrNull()?.takeIf { loaded && !state.hasEarlier && !state.loadingEarlier && it.asks }

/** Whether [this] is something asked of the agent, by the person or another chat. */
private val Item.asks: Boolean
    get() = role == Role.User && body !is ItemBody.Delivery || (body as? ItemBody.Delivery)?.delivery == DeliveryKind.Message

/** How the computer marks where a turn stopped: the notices `is_stopped_notice` in src/chat.rs knows, but
 * for a reply cut short for the next message, which goes on rather than ends there. */
private val STOP_NOTICES = setOf("You stopped this turn", "cagents stopped this turn to update", "This turn was cut off")

/** What [this] says of a stop, when that is all it is. */
val Item.stopNotice: String?
    get() = (body as? ItemBody.Delivery)?.takeIf { it.delivery == DeliveryKind.Notice && it.body.isBlank() }?.summary?.takeIf { it in STOP_NOTICES }

/** What [this] says of a request that failed, when the provider itself reported it: `mark_provider_error` in src/chat/failure.rs. */
val Item.failure: String?
    get() = (body as? ItemBody.Delivery)
        ?.takeIf { role == Role.System && it.delivery == DeliveryKind.Notice && it.from.startsWith("provider-error:") }
        ?.body?.trim()?.ifEmpty { null }

/**
 * What the closing row says while a turn works, as the desktop's
 * `activity_label` does; null when a step of the newest group is at work,
 * which carries the indicator itself.
 */
private fun working(rows: List<TimelineRow>, last: TranscriptRow?): String? {
    for (row in rows.asReversed()) {
        when (row) {
            is TimelineRow.Steps -> if (row.running) return null
            is TimelineRow.Step -> if (stepStatus(row.item.body) == ToolStatus.Running) return null
            is TimelineRow.Prompt, is TimelineRow.Settled -> break
            else -> continue
        }
        break
    }
    val item = (last as? TranscriptRow.Of)?.item?.takeIf { it.role == Role.Assistant } ?: return "Working"
    val text = item.body as? ItemBody.Text
    return when {
        text != null && text.thinking -> "Thinking"
        text != null && item.role == Role.Assistant -> "Responding"
        else -> "Working"
    }
}

/**
 * One file a group's edits changed, with the [item] whose patch it opens: the
 * one that first changed it. [discarded] says the group added the file and
 * then deleted it.
 */
data class EditedFile(val item: String, val change: FileChange, val discarded: Boolean = false)

/** The mark a group of steps carries: how it stands, as the desktop's `glyph` says. */
enum class StepGlyph { Running, PartlyFailed, Failed, Denied, Stopped, Ended, Waiting, Succeeded, None }

/**
 * [rows] as the desktop groups them. [planShown] says the conversation's plan
 * shows above the transcript, which the calls that keep it would repeat, and
 * [over] that the last turn has ended.
 */
fun timeline(rows: List<TranscriptRow>, planShown: Boolean = false, over: Boolean = false): List<TimelineRow> {
    val out = ArrayList<TimelineRow>(rows.size)
    val group = GroupBuilder(out)
    for (row in rows) {
        when (row) {
            is TranscriptRow.Settled -> {
                // An answered request ends what came before it.
                group.close()
                out += TimelineRow.Settled(row.request)
            }
            is TranscriptRow.Of -> group.add(row.item, planShown)
        }
    }
    group.close(over)
    return out
}

/**
 * The open group: its steps, then its prose. A step after prose, or a
 * person's message, starts the next.
 */
private class GroupBuilder(private val out: MutableList<TimelineRow>) {
    private val steps = ArrayList<Item>()
    private val edits = ArrayList<Item>()
    /** How many of [steps] came before the last of [edits]. */
    private var beforeEdit = 0
    private val prose = ArrayList<TimelineRow>()
    /** Whether the group has said something: a step after that starts the next one. Thoughts and images don't count. */
    private var spoke = false
    private var startedAt: Long? = null
    private var endedAt: Long? = null

    fun add(item: Item, planShown: Boolean) {
        val body = item.body
        when {
            // Anything from the person that isn't a step is a new instruction.
            item.role == Role.User && !isStep(body) -> {
                close(over = body !is ItemBody.Delivery)
                out += TimelineRow.Prompt(item)
            }
            // Nothing to read: its time is the group's.
            item.isBlankThinking || (body is ItemBody.Text && body.text.isBlank()) -> span(item)
            isStep(body) -> {
                if (keepsPlan(body) && planShown) return
                // The thoughts that led to this step, after anything said,
                // go with it: into the next group when this step starts one,
                // else among this group's steps, ahead of it.
                val led = trailingThoughts()
                if (spoke) close()
                for (thought in led) steps += thought
                span(item)
                if (isCardedEdit(body)) {
                    edits += item
                    beforeEdit = steps.size
                } else {
                    steps += item
                }
            }
            // A thought among steps is one of them; after prose, it is prose.
            isThought(item) && (steps.isNotEmpty() || edits.isNotEmpty()) && prose.isEmpty() -> {
                span(item)
                steps += item
            }
            else -> {
                prose += TimelineRow.Prose(item)
                if (!(body is ItemBody.Text && body.thinking) && body !is ItemBody.Image) spoke = true
            }
        }
    }

    /** The thoughts drawn last, after anything else this group drew, taken out of its prose. */
    private fun trailingThoughts(): List<Item> {
        val from = prose.indexOfLast { !(it is TimelineRow.Prose && isThought(it.item)) } + 1
        if (from >= prose.size) return emptyList()
        val led = prose.subList(from, prose.size).map { (it as TimelineRow.Prose).item }
        prose.subList(from, prose.size).clear()
        return led
    }

    private fun span(item: Item) {
        val start = item.startedAt ?: item.at
        if (start != null) startedAt = startedAt?.let { minOf(it, start) } ?: start
        val end = item.at ?: item.startedAt
        if (end != null) endedAt = endedAt?.let { maxOf(it, end) } ?: end
    }

    /**
     * Ends the group. Where its turn is [over] or was stopped without an
     * answer, the thought it ended on follows its steps instead of folding
     * with them, as the desktop's `keep_last_thoughts` has it: it is the last
     * the agent made of its work.
     */
    fun close(over: Boolean = false) {
        val ended = over || prose.any { it is TimelineRow.Prose && it.item.stopNotice != null }
        if (ended && prose.all { it.isNotice } && steps.none { stepStatus(it.body).isAtWork }) {
            val last = steps.drop(beforeEdit).takeLastWhile(::isThought)
            repeat(last.size) { steps.removeAt(steps.lastIndex) }
            prose.addAll(0, last.map { TimelineRow.Prose(it) })
        }
        val work = steps.filter { isStep(it.body) }
        when {
            steps.isEmpty() -> Unit
            // Thoughts beside nothing but edit cards fold into no line; they read as prose.
            work.isEmpty() -> steps.forEach { out += TimelineRow.Prose(it) }
            // One step, and no thought beside it, is its own row.
            steps.size == 1 -> out += TimelineRow.Step(steps.single())
            else -> {
                val glyph = glyph(work)
                out += TimelineRow.Steps(
                    steps = steps.toList(),
                    summary = summary(work, glyph),
                    glyph = glyph,
                    startedAt = startedAt,
                    endedAt = endedAt,
                )
            }
        }
        if (edits.isNotEmpty()) out += TimelineRow.Edits(editedFiles(edits), edits.toList())
        out += prose
        steps.clear()
        edits.clear()
        beforeEdit = 0
        prose.clear()
        spoke = false
        startedAt = null
        endedAt = null
    }
}

private fun isThought(item: Item): Boolean =
    item.role != Role.System && (item.body as? ItemBody.Text)?.thinking == true

/** Whether [body] is a step of work: a command, an edit, a web search or a tool call. */
fun isStep(body: ItemBody): Boolean =
    body is ItemBody.Command || body is ItemBody.Changes || body is ItemBody.WebSearch || body is ItemBody.Tool

/** An edit that changed files and went through, which shows as cards rather than a step. */
private fun isCardedEdit(body: ItemBody): Boolean =
    body is ItemBody.Changes && body.files.isNotEmpty() && body.status == ToolStatus.Succeeded

/** Claude Code's calls that keep the plan, which the plan above says already. */
private fun keepsPlan(body: ItemBody): Boolean =
    body is ItemBody.Tool && body.name in PLAN_TOOLS && body.status != ToolStatus.Failed && body.status != ToolStatus.Denied

private val PLAN_TOOLS = setOf("TodoWrite", "TaskCreate", "TaskUpdate")

/**
 * Each file once, in the order first edited, as the desktop's edit cards
 * tally them: its lines summed, its first preview, the edit that first
 * changed it to open, and how it changed told from its first change and its
 * last: deleted if it ends deleted, added if it began added.
 */
private fun editedFiles(edits: List<Item>): List<EditedFile> {
    class Tally(val item: String, var change: FileChange, val first: ChangeKind, var last: ChangeKind)
    val byPath = LinkedHashMap<String, Tally>()
    for (item in edits) {
        val changes = item.body as? ItemBody.Changes ?: continue
        for (file in changes.files) {
            val held = byPath[file.path]
            if (held == null) {
                byPath[file.path] = Tally(item.id, file, file.change, file.change)
            } else {
                val change = held.change
                held.change = change.copy(
                    addedLines = change.addedLines + file.addedLines,
                    removedLines = change.removedLines + file.removedLines,
                    from = change.from ?: file.from,
                    preview = change.preview.ifEmpty { file.preview },
                )
                held.last = file.change
            }
        }
    }
    return byPath.values.map { tally ->
        val kind = when {
            tally.last == ChangeKind.Deleted -> ChangeKind.Deleted
            tally.first == ChangeKind.Added -> ChangeKind.Added
            else -> tally.change.change
        }
        EditedFile(
            tally.item,
            tally.change.copy(change = kind),
            discarded = tally.first == ChangeKind.Added && tally.last == ChangeKind.Deleted,
        )
    }
}

/** A step's status, or null for one that has none. */
fun stepStatus(body: ItemBody): ToolStatus? = when (body) {
    is ItemBody.Command -> body.status
    is ItemBody.Changes -> body.status
    is ItemBody.Tool -> body.status
    else -> null
}

/** What a group of [steps] shows as its mark, the first that holds of: working, partly failed, refused, how it ended. */
internal fun glyph(steps: List<Item>): StepGlyph {
    val statuses = statuses(steps)
    if (statuses.any { it == ToolStatus.Running }) return StepGlyph.Running
    val failed = statuses.count { it == ToolStatus.Failed }
    val denied = statuses.count { it == ToolStatus.Denied }
    val outcome = outcome(statuses)
    return when {
        failed > 0 && failed + denied < steps.size -> StepGlyph.PartlyFailed
        denied > 0 && failed == 0 && outcome != ToolStatus.Waiting -> StepGlyph.Denied
        else -> outcome?.glyph() ?: StepGlyph.None
    }
}

/** The statuses [steps] report; a web search reports none. */
private fun statuses(steps: List<Item>): List<ToolStatus> =
    steps.mapNotNull { stepStatus(it.body)?.takeIf { status -> status != ToolStatus.Unknown } }

/** How a group ended, as the desktop's `observe` follows it: a failure stays, else its last step's end. */
private fun outcome(statuses: List<ToolStatus>): ToolStatus? =
    if (ToolStatus.Failed in statuses) ToolStatus.Failed else statuses.lastOrNull { it != ToolStatus.Running }

private fun ToolStatus.glyph(): StepGlyph = when (this) {
    ToolStatus.Running -> StepGlyph.Running
    ToolStatus.Succeeded -> StepGlyph.Succeeded
    ToolStatus.Failed -> StepGlyph.Failed
    ToolStatus.Denied -> StepGlyph.Denied
    ToolStatus.Stopped -> StepGlyph.Stopped
    ToolStatus.Ended -> StepGlyph.Ended
    ToolStatus.Waiting -> StepGlyph.Waiting
    ToolStatus.Unknown -> StepGlyph.None
}

/**
 * The line that tells a group's [steps], as the desktop's `summarize_steps`
 * and `state_suffix` do: what changed first, then what ran, read, searched
 * and used, then how many failed or were refused.
 */
internal fun summary(steps: List<Item>, glyph: StepGlyph): String {
    val statuses = statuses(steps)
    val failed = statuses.count { it == ToolStatus.Failed }
    val denied = statuses.count { it == ToolStatus.Denied }
    // A single step names itself: "Ran cargo test", not "Ran a command".
    val line = steps.singleOrNull()?.let { stepLine(it).line.replaceFirstChar { c -> c.uppercaseChar() } }
        ?: tally(steps, countsSteps = failed + denied > 0, tried = denied >= steps.size && steps.isNotEmpty())
        ?: "${steps.size} steps"
    if (glyph == StepGlyph.Running) return line
    val outcome = outcome(statuses)
    val ending = when {
        outcome == null || outcome.glyph() == glyph -> ""
        outcome == ToolStatus.Stopped -> " · stopped"
        outcome == ToolStatus.Ended -> " · ended"
        outcome == ToolStatus.Waiting -> " · waiting on background work"
        else -> ""
    }
    if (steps.size > 1) {
        fun counted(count: Int, word: String) = when {
            count == 0 -> null
            count >= steps.size -> "all $word"
            else -> "$count $word"
        }
        val counts = listOfNotNull(counted(failed, "failed"), counted(denied, "denied"))
        if (counts.isNotEmpty()) return "$line · ${counts.joinToString(", ")}$ending"
    }
    return line + ending
}

/** What [steps] did or are doing, by kind and count; null when none is a kind this can name. */
private fun tally(steps: List<Item>, countsSteps: Boolean, tried: Boolean): String? {
    fun said(done: String, triedTo: String) = if (tried) triedTo else done
    val editedDone = LinkedHashSet<String>()
    val editedRunning = LinkedHashSet<String>()
    var editsDone = 0
    var editsRunning = 0
    var preparing = 0
    var ranDone = 0
    var ranRunning = 0
    var readDone = 0
    var readRunning = 0
    var searchedDone = 0
    var searchedRunning = 0
    var listedDone = 0
    var listedRunning = 0
    var webDone = 0
    var webRunning = 0
    var usedDone = 0
    var usedRunning = 0
    var viewedDone = 0
    var viewedRunning = 0
    var skillsDone = 0
    var skillsRunning = 0
    var contextDone = 0
    var contextRunning = 0
    for (item in steps) {
        val count = item.step?.count ?: 1
        val running = stepStatus(item.body) == ToolStatus.Running
        when (tallyOf(item)) {
            StepTally.Edit -> {
                if (running) {
                    editsRunning++
                    (item.body as? ItemBody.Changes)?.files?.forEach { editedRunning += it.path }
                } else {
                    editsDone++
                    (item.body as? ItemBody.Changes)?.files?.forEach { editedDone += it.path }
                }
            }
            StepTally.Preparing -> preparing++
            StepTally.Run -> if (running) ranRunning++ else ranDone++
            StepTally.Read -> if (running) readRunning += count else readDone += count
            StepTally.Search -> if (running) searchedRunning++ else searchedDone++
            StepTally.List -> if (running) listedRunning++ else listedDone++
            StepTally.Web -> if (running) webRunning++ else webDone++
            StepTally.Tool -> if (running) usedRunning++ else usedDone++
            StepTally.Skill -> if (running) skillsRunning++ else skillsDone++
            StepTally.Context -> if (running) contextRunning++ else contextDone++
            StepTally.Image -> if (running) viewedRunning++ else viewedDone++
            StepTally.Unknown -> Unit
        }
    }
    fun counted(count: Int, one: String, many: String) = if (count == 1) "a $one" else "$count $many"
    fun numbered(count: Int, one: String, many: String) = if (count == 1) "1 $one" else "$count $many"
    val parts = ArrayList<String>()
    fun pushPair(done: Int, running: Int, past: String, base: String, present: String, one: String, many: String) {
        when {
            done > 0 && running > 0 -> parts += "$past ${numbered(done, one, many)}, $present $running"
            done > 0 -> parts += "${said(past, base)} ${counted(done, one, many)}"
            running > 0 -> parts += "$present ${counted(running, one, many)}"
        }
    }
    fun pushEdits(edits: Int, edited: Set<String>, makeWord: String, editWord: String, forceNumbered: Boolean) {
        if (countsSteps && edits != edited.size) {
            val count = if (!forceNumbered && edits == 1) "an edit" else numbered(edits, "edit", "edits")
            parts += if (edited.isEmpty()) "$makeWord $count" else "$makeWord $count to ${counted(edited.size, "file", "files")}"
        } else if (edited.isNotEmpty()) {
            val files = if (forceNumbered) numbered(edited.size, "file", "files") else counted(edited.size, "file", "files")
            parts += "$editWord $files"
        }
    }
    when {
        editsDone > 0 && editsRunning > 0 -> {
            if (!countsSteps && editedDone.isNotEmpty() && editedRunning.isNotEmpty()) {
                parts += "edited ${numbered(editedDone.size, "file", "files")}, editing ${editedRunning.size}"
            } else {
                pushEdits(editsDone, editedDone, said("made", "make"), said("edited", "edit"), forceNumbered = true)
                pushEdits(editsRunning, editedRunning, "making", "editing", forceNumbered = false)
            }
        }
        editsDone > 0 -> pushEdits(editsDone, editedDone, said("made", "make"), said("edited", "edit"), forceNumbered = false)
        editsRunning > 0 -> pushEdits(editsRunning, editedRunning, "making", "editing", forceNumbered = false)
    }
    if (preparing > 0) parts += if (preparing == 1) "preparing an edit" else "preparing $preparing edits"
    pushPair(ranDone, ranRunning, "ran", "run", "running", "command", "commands")
    when {
        readDone > 0 && readRunning > 0 && skillsDone == 0 && skillsRunning == 0 ->
            parts += "read ${numbered(readDone, "file", "files")}, reading $readRunning"
        skillsDone > 0 && skillsRunning > 0 && readDone == 0 && readRunning == 0 ->
            parts += "read ${numbered(skillsDone, "skill", "skills")}, reading $skillsRunning"
        else -> {
            when {
                readDone > 0 && skillsDone > 0 -> parts += "read ${counted(readDone, "file", "files")} and ${counted(skillsDone, "skill", "skills")}"
                readDone > 0 -> parts += "read ${counted(readDone, "file", "files")}"
                skillsDone > 0 -> parts += "read ${counted(skillsDone, "skill", "skills")}"
            }
            when {
                readRunning > 0 && skillsRunning > 0 -> parts += "reading ${counted(readRunning, "file", "files")} and ${counted(skillsRunning, "skill", "skills")}"
                readRunning > 0 -> parts += "reading ${counted(readRunning, "file", "files")}"
                skillsRunning > 0 -> parts += "reading ${counted(skillsRunning, "skill", "skills")}"
            }
        }
    }
    when {
        searchedDone > 0 && searchedRunning > 0 -> {
            val donePart = if (searchedDone == 1) "searched once" else "searched $searchedDone times"
            val runPart = if (searchedRunning == 1) "searching" else "searching $searchedRunning"
            parts += "$donePart, $runPart"
        }
        searchedDone > 0 -> {
            val word = said("searched", "search")
            parts += if (searchedDone == 1) word else "$word $searchedDone times"
        }
        searchedRunning > 0 -> {
            parts += if (searchedRunning == 1) "searching" else "searching $searchedRunning times"
        }
    }
    pushPair(listedDone, listedRunning, "listed", "list", "listing", "directory", "directories")
    when {
        webDone > 0 && webRunning > 0 -> {
            val donePart = if (webDone == 1) "searched the web" else "searched the web $webDone times"
            val runPart = if (webRunning == 1) "searching" else "searching $webRunning"
            parts += "$donePart, $runPart"
        }
        webDone > 0 -> {
            val word = said("searched", "search")
            parts += if (webDone == 1) "$word the web" else "$word the web $webDone times"
        }
        webRunning > 0 -> {
            parts += if (webRunning == 1) "searching the web" else "searching the web $webRunning times"
        }
    }
    pushPair(usedDone, usedRunning, "used", "use", "using", "tool", "tools")
    pushPair(viewedDone, viewedRunning, "viewed", "view", "viewing", "image", "images")
    when {
        contextDone > 0 && contextRunning > 0 -> {
            val donePart = if (contextDone == 1) "added context" else "added context $contextDone times"
            val runPart = if (contextRunning == 1) "adding" else "adding $contextRunning"
            parts += "$donePart, $runPart"
        }
        contextDone > 0 -> {
            val word = said("added", "add")
            parts += if (contextDone == 1) "$word context" else "$word context $contextDone times"
        }
        contextRunning > 0 -> {
            parts += if (contextRunning == 1) "adding context" else "adding context $contextRunning times"
        }
    }
    if (parts.isEmpty()) return null
    val line = (if (tried) "tried to " else "") + parts.joinToString(", ")
    return line.replaceFirstChar { it.uppercaseChar() }
}

/** What [item] counts as in a summary: as the computer says, or else as its kind says. */
fun tallyOf(item: Item): StepTally {
    item.step?.tally?.takeIf { it != StepTally.Unknown }?.let { return it }
    return when (val body = item.body) {
        is ItemBody.Changes -> if (body.files.isEmpty() && body.status == ToolStatus.Running) StepTally.Preparing else StepTally.Edit
        is ItemBody.Command -> when (body.action) {
            CommandAction.Read -> StepTally.Read
            CommandAction.Search -> StepTally.Search
            CommandAction.List -> StepTally.List
            else -> StepTally.Run
        }
        is ItemBody.WebSearch -> StepTally.Web
        is ItemBody.Tool -> when (body.name) {
            "Skill" -> StepTally.Skill
            "Claude context", "Hook context" -> StepTally.Context
            else -> StepTally.Tool
        }
        is ItemBody.Image -> StepTally.Image
        else -> StepTally.Unknown
    }
}

/**
 * A step's row, verb and label, as the computer words it, or, from one that
 * predates that, as near as its kind and fields allow.
 */
fun stepLine(item: Item): StepLine {
    item.step?.let { step ->
        if (step.verb.isNotEmpty() || step.label.isNotEmpty()) return StepLine(step.verb, step.label, step.path)
    }
    return when (val body = item.body) {
        is ItemBody.Command -> {
            val status = body.status
            when (body.action) {
                CommandAction.Read -> StepLine(verb("Reading", "Read", "Tried to read", status), body.label.ifBlank { firstLine(body.command) }, body.label.isNotBlank())
                CommandAction.Search -> StepLine(verb("Searching", "Searched", "Tried to search", status), body.label.ifBlank { firstLine(body.command) })
                CommandAction.List -> StepLine(verb("Listing", "Listed", "Tried to list", status), body.label.ifBlank { firstLine(body.command) }, body.label.isNotBlank())
                else -> StepLine(
                    if (status == ToolStatus.Denied) "Tried to run" else verb("Running", "Ran", "Ran", status),
                    firstLine(body.command.ifBlank { body.label }),
                )
            }
        }
        is ItemBody.Changes -> {
            val status = body.status
            val files = body.files
            when {
                files.isEmpty() -> if (status == ToolStatus.Running) StepLine("", "Preparing an edit") else StepLine(verb("Editing", "Edited", "Tried to edit", status), "a file")
                else -> if (files.size == 1) {
                    val file = files.single()
                    val v = when (file.change) {
                        ChangeKind.Added -> verb("Adding", "Added", "Tried to add", status)
                        ChangeKind.Deleted -> verb("Deleting", "Deleted", "Tried to delete", status)
                        ChangeKind.Renamed -> verb("Renaming", "Renamed", "Tried to rename", status)
                        else -> verb("Editing", "Edited", "Tried to edit", status)
                    }
                    StepLine(v, file.path, path = true)
                } else StepLine(verb("Editing", "Edited", "Tried to edit", status), "${files.size} files")
            }
        }
        is ItemBody.WebSearch -> if (body.query.isBlank()) StepLine("Searched the web", "") else StepLine("Searched the web for", body.query)
        is ItemBody.Tool -> StepLine("", readableTool(body.name))
        is ItemBody.Image -> StepLine("Viewed", body.description.ifBlank { "an image" })
        is ItemBody.Text -> StepLine("", firstLine(body.text).ifEmpty { "Thinking" })
        else -> StepLine("", "")
    }
}

/** A step's verb and what follows it; [path] when that is a file's path, which a row cuts from its start. */
data class StepLine(val verb: String, val label: String, val path: Boolean = false) {
    val line: String get() = listOf(verb, label).filter { it.isNotEmpty() }.joinToString(" ")
}

private fun verb(doing: String, done: String, tried: String, status: ToolStatus): String = when (status) {
    ToolStatus.Running, ToolStatus.Waiting -> doing
    ToolStatus.Failed, ToolStatus.Denied, ToolStatus.Stopped, ToolStatus.Ended -> tried
    else -> done
}

/** A tool's name made readable, as `mcp__linear__get_issue` reads "linear · get_issue". */
fun readableTool(name: String): String =
    if (name.startsWith("mcp__")) name.removePrefix("mcp__").replace("__", " · ") else name

private fun firstLine(text: String): String = text.trim().lineSequence().firstOrNull()?.trimEnd().orEmpty()

/**
 * How long something took, as the desktop's rows say it: "12s", "1m 20s" or
 * "1h 5m"; nothing under a second.
 */
fun elapsed(ms: Long): String? = when {
    ms < 1000 -> null
    ms < 60_000 -> "${ms / 1000}s"
    ms < 3_600_000 -> "${ms / 60_000}m ${(ms % 60_000) / 1000}s"
    else -> "${ms / 3_600_000}h ${(ms % 3_600_000) / 60_000}m"
}

/**
 * When something happened, as the desktop's closing row says it: "just now",
 * "5 min ago", "1 hour ago", else [clock] of it.
 */
fun ago(at: Long, now: Long, clock: (Long) -> String): String {
    val seconds = (now - at).coerceAtLeast(0) / 1000
    return when {
        seconds < 60 -> "just now"
        seconds < 3600 -> "${seconds / 60} min ago"
        seconds < 2 * 3600 -> "1 hour ago"
        seconds < 12 * 3600 -> "${seconds / 3600} hours ago"
        else -> clock(at)
    }
}

/**
 * Which exchanges show their work: those the person opened or closed as they
 * chose. The rest are closed, but for one whose rows were in the conversation
 * when it folded while the person read further up, which stays open rather
 * than taking away what they read. [opened] are the keys kept open so before.
 */
class WorkShown(opened: Collection<String> = emptyList()) {
    /** Each line of the last timeline, and whether it is kept open. */
    private var kept: Map<String, Boolean> = opened.associateWith { true }
    private var shown: Set<String> = emptySet()

    /** The keys of the lines kept open, to make another of these from. */
    val opened: List<String> get() = kept.filterValues { it }.keys.toList()

    /** [conversationTimeline]'s rows, with the person's own choices in [chosen]; [reading] says they left the end. */
    fun timeline(
        rows: List<TranscriptRow>,
        state: ConversationState,
        chosen: Map<String, Boolean>,
        reading: Boolean,
        sending: Boolean = false,
    ): List<TimelineRow> {
        // Nothing is loaded yet, so what was kept still holds.
        if (rows.isEmpty()) return conversationTimeline(rows, state, sending = sending)
        val keeps = HashMap<String, Boolean>()
        val timeline = conversationTimeline(rows, state, object : Folds {
            override fun open(key: String, hide: List<TimelineRow>): Boolean {
                val keep = kept[key] ?: (reading && hide.any { row -> row.items.any { it.id in shown } })
                keeps[key] = keep
                return chosen[key] ?: keep
            }

            override fun settled(key: String) = key in kept
        }, sending = sending)
        kept = keeps
        shown = timeline.flatMapTo(HashSet()) { row -> row.items.map { it.id } }
        return timeline
    }
}

/**
 * Keeps the rows a regrouping left as they were, so a list drawing them
 * redraws only the rows that changed: while an answer streams, the timeline
 * is grouped again on every update, but only its newest rows differ.
 */
class TimelineMemo {
    private var held: Map<String, TimelineRow> = emptyMap()

    fun keep(rows: List<TimelineRow>): List<TimelineRow> {
        val previous = held
        val kept = rows.map { row -> previous[row.key]?.takeIf { it == row } ?: row }
        held = kept.associateBy { it.key }
        return kept
    }
}
