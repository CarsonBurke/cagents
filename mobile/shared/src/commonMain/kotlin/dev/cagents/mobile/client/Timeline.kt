package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.ChangeKind
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.StepTally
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
    data class Edits(val files: List<EditedFile>, val first: String) : TimelineRow {
        override val key: String get() = "edits/$first"
    }

    /** A request this phone answered, beneath the item it was answered after. */
    data class Settled(val request: SettledRequest) : TimelineRow {
        override val key: String get() = "settled/${request.request}/${request.after}/${request.at}"
    }

    /** What the running turn is doing, where no row above says it already. */
    data class Working(val label: String) : TimelineRow {
        override val key: String get() = "working"
    }

    /** Why the turn failed, or what went wrong that still stands. */
    data class Failure(val message: String) : TimelineRow {
        override val key: String get() = "failure"
    }

    /** How the last turn ended, and when. */
    data class Ended(val outcome: TurnOutcome, val at: Long) : TimelineRow {
        override val key: String get() = "ended"
    }
}

/**
 * [rows] grouped by [timeline], closed as the desktop closes a conversation:
 * while it works, what it is doing, unless a working row already says so;
 * an error that stands; and once at rest, how and when its turn ended.
 */
fun conversationTimeline(rows: List<TranscriptRow>, state: ConversationState): List<TimelineRow> {
    val out = timeline(rows, planShown = state.plan.isNotEmpty()).toMutableList()
    if (state.busy && state.requests.isEmpty()) {
        working(out, rows.lastOrNull())?.let { out += TimelineRow.Working(it) }
    }
    val error = state.error?.takeIf { it.isNotBlank() }
    error?.let { out += TimelineRow.Failure(it) }
    val finished = state.finished
    if (!state.busy && finished?.at != null) {
        // A turn that finished with an error standing says so, as the desktop's does.
        val outcome = if (error != null && finished.outcome == TurnOutcome.Finished) TurnOutcome.FinishedWithError else finished.outcome
        out += TimelineRow.Ended(outcome, finished.at)
    }
    return out
}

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
 * shows above the transcript, which the calls that keep it would repeat.
 */
fun timeline(rows: List<TranscriptRow>, planShown: Boolean = false): List<TimelineRow> {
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
    group.close()
    return out
}

/**
 * The open group: its steps, then its prose. A step after prose, or a
 * person's message, starts the next.
 */
private class GroupBuilder(private val out: MutableList<TimelineRow>) {
    private val steps = ArrayList<Item>()
    private val edits = ArrayList<Item>()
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
                close()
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
                if (isCardedEdit(body)) edits += item else steps += item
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

    fun close() {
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
        if (edits.isNotEmpty()) out += TimelineRow.Edits(editedFiles(edits), edits.first().id)
        out += prose
        steps.clear()
        edits.clear()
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

/** What [steps] did, by kind and count; null when none is a kind this can name. */
private fun tally(steps: List<Item>, countsSteps: Boolean, tried: Boolean): String? {
    fun said(done: String, triedTo: String) = if (tried) triedTo else done
    val edited = LinkedHashSet<String>()
    var edits = 0
    var preparing = 0
    var ran = 0
    var read = 0
    var searched = 0
    var listed = 0
    var web = 0
    var used = 0
    var viewed = 0
    var skills = 0
    var context = 0
    for (item in steps) {
        val count = item.step?.count ?: 1
        when (tallyOf(item)) {
            StepTally.Edit -> {
                edits++
                (item.body as? ItemBody.Changes)?.files?.forEach { edited += it.path }
            }
            StepTally.Preparing -> preparing++
            StepTally.Run -> ran++
            StepTally.Read -> read += count
            StepTally.Search -> searched++
            StepTally.List -> listed++
            StepTally.Web -> web++
            StepTally.Tool -> used++
            StepTally.Skill -> skills++
            StepTally.Context -> context++
            StepTally.Image -> viewed++
            StepTally.Unknown -> Unit
        }
    }
    fun counted(count: Int, one: String, many: String) = if (count == 1) "a $one" else "$count $many"
    val parts = ArrayList<String>()
    if (countsSteps && edits != edited.size) {
        // Where the line goes on to count failures, it counts edits, so "1
        // failed" is one of the edits it names: "Made 2 edits to a file · 1 failed".
        val made = said("made", "make")
        val count = if (edits == 1) "an edit" else "$edits edits"
        parts += if (edited.isEmpty()) "$made $count" else "$made $count to ${counted(edited.size, "file", "files")}"
    } else if (edited.isNotEmpty()) {
        parts += "${said("edited", "edit")} ${counted(edited.size, "file", "files")}"
    }
    if (preparing > 0) parts += if (preparing == 1) "preparing an edit" else "preparing $preparing edits"
    if (ran > 0) parts += "${said("ran", "run")} ${counted(ran, "command", "commands")}"
    when {
        read > 0 && skills > 0 -> parts += "read ${counted(read, "file", "files")} and ${counted(skills, "skill", "skills")}"
        read > 0 -> parts += "read ${counted(read, "file", "files")}"
        skills > 0 -> parts += "read ${counted(skills, "skill", "skills")}"
    }
    if (searched > 0) {
        val word = said("searched", "search")
        parts += if (searched == 1) word else "$word $searched times"
    }
    if (listed > 0) parts += "${said("listed", "list")} ${counted(listed, "directory", "directories")}"
    if (web > 0) {
        val word = said("searched", "search")
        parts += if (web == 1) "$word the web" else "$word the web $web times"
    }
    if (used > 0) parts += "${said("used", "use")} ${counted(used, "tool", "tools")}"
    if (viewed > 0) parts += "${said("viewed", "view")} ${counted(viewed, "image", "images")}"
    if (context > 0) {
        val word = said("added", "add")
        parts += if (context == 1) "$word context" else "$word context $context times"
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
 * How long something took, as the desktop's rows say it: "12s" or "1m 20s";
 * nothing under a second.
 */
fun elapsed(ms: Long): String? = when {
    ms < 1000 -> null
    ms < 60_000 -> "${ms / 1000}s"
    else -> "${ms / 60_000}m ${(ms % 60_000) / 1000}s"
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
