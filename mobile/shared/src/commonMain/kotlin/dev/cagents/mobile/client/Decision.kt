package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestDetail
import dev.cagents.mobile.protocol.RequestField
import dev.cagents.mobile.protocol.RequestKind

// A pending request read as the decision the person makes, apart from any
// screen: the conversation's sheet, the Attention list and a notification's
// actions all read a request the same way, so they agree on which action is
// the safe one and what an answer sends.

/**
 * How much an action commits the person to, read from the words providers
 * use, as the desktop's `stake` reads them. Reading one wrong costs an action
 * its place, never its meaning: every action is still offered and still sends
 * exactly the decision it names.
 */
enum class Stake {
    /** Refusing, which can't cost the person anything. */
    Refuse,

    /** Agreeing to this one thing. */
    Once,

    /** Agreeing to everything like it for the rest of the session, or for good. */
    Session,
}

private val REFUSALS = listOf("deny", "decline", "reject", "cancel", "abort")
private val BREADTH = listOf("session", "always", "every", "remember", "in this chat")

// How a label starts for an answer that keeps a rule past its request
// (`action_label` in the bridge's translate.rs, which writes them for the phone). What follows names the rule, and a
// command or a host can hold any of the words above.
private const val ALLOW_AND_REMEMBER = "Allow and remember"
private const val DENY_AND_REMEMBER = "Deny and remember"

/** Whether this is a decision Codex offers with terms, so it does more than answer (`decides_with_terms` in src/chat.rs). */
private val Choice.decidesWithTerms: Boolean
    get() = id.startsWith("decision-") && description.isNotEmpty()

/** Whether the ID or the label mentions [word]: a provider can leave the meaning in either. */
private fun Choice.mentions(word: String) = id.contains(word, ignoreCase = true) || label.contains(word, ignoreCase = true)

val Choice.stake: Stake
    get() = when {
        label.startsWith(DENY_AND_REMEMBER) -> Stake.Refuse
        label.startsWith(ALLOW_AND_REMEMBER) -> Stake.Session
        REFUSALS.any { mentions(it) } -> Stake.Refuse
        decidesWithTerms || BREADTH.any { mentions(it) } -> Stake.Session
        else -> Stake.Once
    }

/** The action before a command or host. Its button must show the entire rule. */
val Choice.ruleAction: String?
    get() = when {
        label.startsWith("$ALLOW_AND_REMEMBER ") -> ALLOW_AND_REMEMBER
        label.startsWith("$DENY_AND_REMEMBER ") -> DENY_AND_REMEMBER
        else -> null
    }

/** Name the answer beside its terms, without printing the same host or command twice in a row. */
val Choice.termsLabel: String
    get() {
        val action = ruleAction ?: return label.ifBlank { id }
        val rule = label.removePrefix("$action ").removeSurrounding("“", "”")
        return if (rule.isNotBlank() && rule in description) action else label
    }

/**
 * The rows [actions] are shown in, in their order: two to a row, except that
 * one naming the rule it keeps has a row to itself, so its label fits.
 */
fun buttonRows(actions: List<Choice>): List<List<Choice>> =
    actions.fold(emptyList()) { rows, action ->
        val open = rows.lastOrNull()?.singleOrNull()?.takeUnless { it.ruleAction != null || action.ruleAction != null }
        if (open == null) rows + listOf(listOf(action)) else rows.dropLast(1) + listOf(listOf(open, action))
    }

// What an ACP agent's kinds of answer say, and the words on a button that
// already say it (`says_more` in src/chat/subject.rs).
private val SAID_BY = mapOf(
    "allowthistime" to listOf("allowonce"),
    "refusethistime" to listOf("deny"),
    "rememberedafterthisrequest" to listOf("always", "never", "session"),
)

/** Whether the description tells the person something the label doesn't, as the desktop decides it. */
internal val Choice.saysMore: Boolean
    get() {
        fun plain(text: String) = text.filter { it.isLetterOrDigit() }.lowercase()
        val terms = plain(description)
        val name = plain(label)
        return terms.isNotEmpty() && terms != name && SAID_BY[terms].orEmpty().none { it in name }
    }

/** The prefix of a plan's approving actions, as `approve:acceptEdits` (`PLAN_APPROVAL` in src/chat.rs). */
private const val PLAN_APPROVAL = "approve:"

/** Approving a plan by going back to a mode that never asks. */
private const val NEVER_ASKS = "approve:bypassPermissions"

/** What the person is deciding. The API sends a plan as an approval; its actions tell it apart. */
enum class DecisionKind { Approval, Plan, Question, Consent }

/**
 * What an approval would do, as the literal text it is: a command to run, a
 * patch to apply, or a tool's arguments.
 */
data class Material(val text: String, val language: String) {
    val isDiff: Boolean get() = language == "diff"
    val isCommand: Boolean get() = language in COMMAND_LANGUAGES
}

private val COMMAND_LANGUAGES = setOf("sh", "bash", "shell", "zsh", "console")

/**
 * A [PendingRequest] as a decision.
 *
 * [directory] is where the session works, shown as the working directory
 * when the request doesn't name its own.
 */
class Decision(val request: PendingRequest, directory: String? = null) {
    val kind: DecisionKind = when {
        request.actions.any { it.id.startsWith(PLAN_APPROVAL) } -> DecisionKind.Plan
        request.kind == RequestKind.Question -> DecisionKind.Question
        request.kind == RequestKind.Consent -> DecisionKind.Consent
        else -> DecisionKind.Approval
    }

    /**
     * What an approval or a plan asks, as the computer took it apart; null
     * from one that doesn't. An approval's parts without a heading come from
     * a computer that doesn't send its command apart either.
     */
    private val asked = request.parts?.takeIf {
        (kind == DecisionKind.Approval && it.heading.isNotBlank()) || kind == DecisionKind.Plan
    }
    private val heading: String = asked?.heading?.trim().orEmpty().takeIf { kind == DecisionKind.Approval }.orEmpty()

    /** Whether a child agent asks, which a Codex title leads with, unless the headline says so itself. */
    val fromChildAgent: Boolean = heading.isEmpty() && request.title.startsWith(CHILD_PREFIX)
    private val title = request.title.removePrefix(CHILD_PREFIX).trim()

    /** The request read back out of its description, all that an older computer sends. */
    private val text: DescriptionParts = when (kind) {
        // A plan is Markdown to read whole, fences and all.
        DecisionKind.Plan -> DescriptionParts(request.description.trim(), null, null)
        else -> DescriptionParts.of(request.description, codexCommand = asked == null && title == CODEX_COMMAND)
    }

    /**
     * What the agent says about it, as Markdown. Providers put a reason, a
     * file and what else they need on lines of their own, which stay apart
     * rather than run together as one sentence. A plan is Markdown as written.
     */
    val prose: String = when {
        kind == DecisionKind.Plan -> text.prose
        asked != null -> asked.reason.trim()
        else -> text.prose.keepingLines()
    }

    /** Whether [prose] is Markdown; a reason sent apart is plain, and drawn as written so nothing in it is hidden. */
    val proseIsMarkdown: Boolean = kind == DecisionKind.Plan || asked == null

    /**
     * What a question says beyond its questions, such as that the agent can
     * carry on without an answer; nothing where it only says the agent waits,
     * which the sheet already shows.
     */
    val questionNote: String? = request.description.trim().takeIf { kind == DecisionKind.Question && it.isNotEmpty() && !WAITING.matches(it) }

    /** The command or a tool's arguments, when the request carries them. */
    val literal: Material? = when {
        asked == null -> text.material?.takeUnless { it.isDiff }
        asked.literal.isBlank() -> null
        else -> Material(asked.literal, if (title == CODEX_COMMAND || text.material?.isCommand == true || namesFolder) "sh" else "text")
    }

    /** The patch of every file it would change. */
    val patch: Material? = text.material?.takeIf { it.isDiff && (asked == null || asked.files.isNotEmpty()) }

    /** What it is about, first of all: the command or arguments, else the patch. */
    val material: Material? get() = literal ?: patch

    /** The files it would change, where the computer names them apart. */
    val files: List<String> = asked?.files.orEmpty()

    /** What else would happen that the command or the patch doesn't show. */
    val notes: List<String> = asked?.notes.orEmpty()

    /** Facts with a name, such as the folder a command runs in. */
    val details: List<RequestDetail> = asked?.details.orEmpty()
    private val namesFolder: Boolean get() = asked?.details.orEmpty().any { it.label == FOLDER }

    /** What of the request can't be shown here, as a sentence; empty when all of it is. */
    val unshown: String = asked?.unshown?.trim().orEmpty().ifEmpty { if (files.isNotEmpty() && patch == null) UNSEEN_PATCH else "" }

    /** Where a command would run: the request's own, else the session's (see [directoryIsSessions]). */
    val workingDirectory: String? = (
        text.directory.takeIf { asked == null }
            ?: directory?.takeIf { literal?.isCommand == true && !namesFolder }
        )?.takeIf { it.isNotBlank() }

    /**
     * Whether [workingDirectory] is only the session's, the request naming
     * none: Claude doesn't, and a command may run where an earlier one moved.
     */
    val directoryIsSessions: Boolean = workingDirectory != null && (asked != null || text.directory.isNullOrBlank())

    /** The question the sheet asks, in a few words. */
    val headline: String = when (kind) {
        DecisionKind.Plan -> "Approve the plan?"
        DecisionKind.Question -> title
        DecisionKind.Consent -> title.ifBlank { "Waiting for you" }
        DecisionKind.Approval -> when {
            heading.isNotEmpty() -> heading
            material?.isCommand == true || title == CODEX_COMMAND -> "Run this command?"
            material?.isDiff == true || title == CODEX_FILE_CHANGE -> "Make this change?"
            else -> PROVIDER_TOOL.matchEntire(title)?.let { "Allow ${it.groupValues[1]}?" }
                ?: title.ifBlank { "Allow this?" }
        }
    }

    /** Whether there is anything to answer with here at all. */
    val answerable: Boolean get() = request.actions.isNotEmpty()

    /**
     * The one safe affirmative action, given first: allowing this once,
     * approving the plan, or sending answers. Never a broader grant, and none
     * where no action is known to be that. The computer says which it is; its
     * words tell only for an older one.
     */
    val primary: Choice? = when {
        asked != null -> request.actions.firstOrNull { it.id == (asked.allows ?: asked.main) }
        // An older computer lists first the mode from before the plan. Where that never asks, no approval leads.
        kind == DecisionKind.Plan -> request.actions.firstOrNull { it.id.startsWith(PLAN_APPROVAL) }?.takeUnless { it.id == NEVER_ASKS }
        else -> request.actions.firstOrNull { it.stake == Stake.Once }
    }

    /** Going back to never asking, where only the action's name tells what it does: it comes last. */
    private val loosest: Choice? = request.actions.firstOrNull { kind == DecisionKind.Plan && asked == null && it.id == NEVER_ASKS }

    /**
     * Whether [primary] may be drawn as the answer to give: for an approval,
     * only when the computer vouches for it and all of the request can be
     * shown.
     */
    val recommendsPrimary: Boolean =
        primary != null && unshown.isEmpty() &&
            if (asked != null) primary.id == asked.main else kind != DecisionKind.Approval

    /** Whether the request has to be read to its end before allowing it is recommended. */
    val readFirst: Boolean get() = kind == DecisionKind.Approval || kind == DecisionKind.Plan

    /** The way to refuse this request and nothing more, where the computer says which it is. */
    private val refuses: Choice? = asked?.refuses?.let { id -> request.actions.firstOrNull { it.id == id && it != primary } }

    /**
     * The other affirmative actions, in the provider's order with the narrow
     * before the broad: other plan modes, and scoped "Always allow" grants
     * exactly as the provider offers them.
     */
    val alternatives: List<Choice> = request.actions
        .filter { it != primary && it != refuses && it.stake != Stake.Refuse }
        .sortedBy { if (kind == DecisionKind.Plan) 0 else it.stake.ordinal }

    /** The ways to refuse, in the provider's order. */
    val refusals: List<Choice> = request.actions.filter { it != primary && (it == refuses || it.stake == Stake.Refuse) }

    /**
     * The answers after [primary], in the order they are given: the plain
     * refusal beside it, where the computer says which that is, then what
     * covers more, then any other way to refuse, and [loosest] after them all.
     */
    val others: List<Choice> =
        listOfNotNull(refuses) + (alternatives - setOfNotNull(loosest)) + (refusals - setOfNotNull(refuses)) + listOfNotNull(loosest)

    /**
     * The answers whose descriptions say more than their labels, such as what
     * a scoped grant would allow or a remembered refusal would block, so that
     * none of them is a blind choice.
     */
    val described: List<Choice> = when (kind) {
        DecisionKind.Question -> emptyList()
        // An older computer's label says what approving allows.
        DecisionKind.Plan -> if (asked == null) alternatives else listOfNotNull(primary) + others
        else -> listOfNotNull(primary) + others
    }.filter { it.saysMore }

    /** The questions asked, for a question; a form's fields, for consent; a plan's feedback. */
    val fields: List<RequestField> get() = request.fields

    /**
     * Whether choosing an answer sends it: one question, one answer to choose,
     * nothing else to fill in. Typing an answer still takes a tap to send.
     */
    val answersOnTap: Boolean
        get() = kind == DecisionKind.Question && primary != null && fields.size == 1 &&
            fields[0].choices.isNotEmpty() && !fields[0].multiple

    /** Whether [field] takes typed text: one without choices always, else as [typedAnswers] says it says. */
    fun takesTyped(field: RequestField, typedAnswers: Boolean): Boolean =
        field.choices.isEmpty() || (typedAnswers && !field.choicesOnly)

    /** The answers [values] give, one per field the person filled. */
    fun answers(values: Answers): List<FieldAnswer> = fields.mapNotNull { field ->
        values[field.id].values().takeIf { it.isNotEmpty() }?.let { FieldAnswer(field.id, it) }
    }

    /**
     * Whether [values] answer every question, which a question needs before it
     * is sent (Claude refuses fewer). A form or a plan's feedback may be left empty.
     */
    fun complete(values: Answers): Boolean =
        kind != DecisionKind.Question || fields.all { values[it.id].values().isNotEmpty() }

    /**
     * What the button that sends a question's answers says: the answer it
     * sends, where there is one, so the person sees what they are about to
     * say. `Answer` while nothing is chosen.
     */
    fun submitLabel(values: Answers): String {
        if (fields.size != 1) {
            if (fields.isEmpty()) return "Send answers"
            // Until every question is answered, the button says what's left.
            val left = fields.count { values[it.id].values().isEmpty() }
            return when {
                kind != DecisionKind.Question || left == 0 -> "Send ${fields.size} answers"
                left == 1 -> "Answer 1 more question"
                else -> "Answer $left more questions"
            }
        }
        val field = fields[0]
        // A secret is never repeated where it can be seen or read aloud.
        if (field.secret) return "Answer"
        val said = values[field.id].values().map { value -> field.choices.firstOrNull { it.id == value }?.label?.ifBlank { null } ?: value }
        return when {
            said.isEmpty() -> "Answer"
            said.size == 1 -> "Answer: ${said[0].clipped()}"
            said.size == 2 && said.sumOf { it.length } <= SUBMIT_LABEL_LIMIT -> "Answer: ${said.joinToString(", ")}"
            else -> "Answer with ${said.size} choices"
        }
    }

    private companion object {
        const val CHILD_PREFIX = "Child agent · "
        const val CODEX_COMMAND = "Command approval"
        const val CODEX_FILE_CHANGE = "File change approval"

        /** The detail that says where a command runs. */
        const val FOLDER = "Folder"
        const val UNSEEN_PATCH = "This change can\u2019t be shown here. See it on the computer before you allow it."

        /** What a question says when it only says the agent waits for the answer. */
        val WAITING = Regex("""\S+ is waiting for your answers?\.""")

        /** Claude's title for a tool it asks to use, as `Claude: WebFetch`. */
        val PROVIDER_TOOL = Regex("""Claude: (\S.*)""")
    }
}

private const val SUBMIT_LABEL_LIMIT = 32

private fun String.clipped(): String =
    trim().replace(Regex("\\s+"), " ").let { if (it.length <= SUBMIT_LABEL_LIMIT) it else it.take(SUBMIT_LABEL_LIMIT - 1).trimEnd() + "…" }

/** What the person has chosen and typed for one field. */
data class FieldValue(val chosen: List<String> = emptyList(), val typed: String = "") {
    /** The values sent: the chosen, then what was typed. */
    fun values(): List<String> = chosen + listOfNotNull(typed.trim().takeIf { it.isNotEmpty() })
}

private fun FieldValue?.values(): List<String> = this?.values().orEmpty()

/** What the person has answered so far, by field ID. */
typealias Answers = Map<String, FieldValue>

/** The answers a request starts with: each field's initial value. */
fun initialAnswers(request: PendingRequest): Answers = request.fields
    .filter { it.initial.isNotEmpty() }
    .associate { field ->
        field.id to if (field.choices.any { it.id == field.initial }) FieldValue(chosen = listOf(field.initial)) else FieldValue(typed = field.initial)
    }

/**
 * [answers] with [choice] chosen for [field], as the desktop chooses: one of
 * several replaces what was chosen or typed, and choosing it again takes it
 * back; one of many toggles beside what was typed.
 */
fun choose(answers: Answers, field: RequestField, choice: String): Answers {
    val current = answers[field.id] ?: FieldValue()
    val next = when {
        field.multiple -> current.copy(chosen = if (choice in current.chosen) current.chosen - choice else current.chosen + choice)
        current.chosen == listOf(choice) -> FieldValue()
        else -> FieldValue(chosen = listOf(choice))
    }
    return answers + (field.id to next)
}

/** [answers] with [text] typed for [field]: for one answer, in place of a choice; for many, beside them. */
fun type(answers: Answers, field: RequestField, text: String): Answers {
    val current = answers[field.id] ?: FieldValue()
    val next = if (field.multiple || text.isEmpty()) current.copy(typed = text) else FieldValue(typed = text)
    return answers + (field.id to next)
}

/**
 * What the person typed towards [request] and hasn't sent: their own words
 * among [answers] and the [note] being written, in order. Never a secret, a
 * choice, or words the field came with. Null when there are none.
 */
fun typedFor(request: PendingRequest, answers: Answers, note: String): String? {
    val own = request.fields.filterNot { it.secret }.mapNotNull { field ->
        answers[field.id]?.typed?.trim()?.takeIf { it != field.initial.trim() }
    }
    return (own + note.trim()).filter { it.isNotEmpty() }.joinToString("\n\n").ifEmpty { null }
}

/**
 * A request's description split as the desktop splits it
 * (`question_and_context` in the desktop's chat view): what precedes the
 * first fence that opens a line is what the agent says; the fence holds the
 * material, running to the last fence. Codex sends a command approval
 * unfenced, as its reason, the command and `Working directory: …`.
 *
 * A computer that sends [dev.cagents.mobile.protocol.RequestParts] says all of
 * this apart, and only the patch is still read from here.
 */
internal data class DescriptionParts(val prose: String, val material: Material?, val directory: String?) {
    companion object {
        private const val FENCE = "```"

        /** What the computer writes after a fence: any other word is part of what is asked, such as ```` ```rm ````. */
        private val LANGUAGES = setOf("sh", "text", "diff")
        private const val WORKING_DIRECTORY = "Working directory: "

        fun of(description: String, codexCommand: Boolean): DescriptionParts {
            val text = description.trim()
            // Codex's command comes unfenced and may hold a fence of its own, as a heredoc writing Markdown.
            if (codexCommand) codex(text)?.let { return it }
            fenced(text)?.let { return it }
            return DescriptionParts(text, null, null)
        }

        private fun fenced(text: String): DescriptionParts? {
            val start = text.indexOf(FENCE)
            // Three backticks inside a sentence are talked about, not fencing anything.
            if (start < 0 || (start > 0 && text[start - 1] != '\n')) return null
            val opening = text.indexOf('\n', start)
            if (opening < 0) return null
            val language = text.substring(start + FENCE.length, opening).trim().lowercase()
            // More than a language is something said, which the material alone wouldn't show.
            if (language.isNotEmpty() && language !in LANGUAGES) return null
            val body = text.substring(opening + 1).trimEnd().removeSuffix(FENCE).trim('\n').trimEnd()
            if (body.isBlank()) return null
            return DescriptionParts(text.substring(0, start).trim(), Material(body, language.ifEmpty { "text" }), null)
        }

        private fun codex(text: String): DescriptionParts? {
            val lines = text.lines()
            // The last such line is Codex's own: the command may say it too.
            val at = lines.indexOfLast { it.startsWith(WORKING_DIRECTORY) }
            // The reason is one line, possibly empty, and the command follows it.
            if (at < 2) return null
            val command = lines.subList(1, at).joinToString("\n").trim()
            if (command.isEmpty() || command == "(command not supplied)") return null
            val directory = lines[at].removePrefix(WORKING_DIRECTORY).trim().takeUnless { it == "(not supplied)" }
            // What else Codex says it needs, such as network access, stays in view.
            val rest = lines.drop(at + 1).joinToString("\n").trim()
            val prose = listOf(lines[0].trim(), rest).filter { it.isNotEmpty() }.joinToString("\n\n")
            return DescriptionParts(prose, Material(command, "sh"), directory)
        }
    }
}

/**
 * Markdown in which each line of [this] stays a line of its own: a line
 * followed by another, as a reason followed by the file it is about, ends in
 * a hard break rather than reading as one sentence with the next.
 */
private fun String.keepingLines(): String {
    val lines = lines()
    return lines.mapIndexed { index, line ->
        val next = lines.getOrNull(index + 1)
        if (line.isNotBlank() && !next.isNullOrBlank() && !line.endsWith("  ")) "$line  " else line
    }.joinToString("\n")
}
