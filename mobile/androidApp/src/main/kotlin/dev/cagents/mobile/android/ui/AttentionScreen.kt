package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.DoneAll
import androidx.compose.material.icons.outlined.MarkChatUnread
import androidx.compose.material.icons.outlined.PauseCircle
import androidx.compose.material.icons.outlined.StopCircle
import androidx.compose.material.icons.outlined.Warning
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.positionInWindow
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionAside
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.limitDetail
import dev.cagents.mobile.client.limitHeadline
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.Surface as SessionSurface
import kotlin.time.TimeSource

/**
 * What needs the person: requests waiting on them first, then failures,
 * then what finished since they last looked. Each says what it asks.
 */
@Composable
fun AttentionScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    selected: String?,
    onOpen: (String) -> Unit,
    /** Opens a channel a chat was just started in, by its [ChannelPlace] key. */
    onOpenChannel: (place: String) -> Unit,
    onSettings: () -> Unit,
) {
    val shown by vm.attention.collectAsStateWithLifecycle()
    val inbox = shown.inbox
    val now = rememberNow()
    val answering by vm.answering.collectAsStateWithLifecycle()
    val deciding by vm.deciding.collectAsStateWithLifecycle()
    val link by vm.link.collectAsStateWithLifecycle()
    var newWork by rememberSaveable(stateSaver = NewWorkTarget.Saver) { mutableStateOf<NewWorkTarget?>(null) }
    newWork?.let { target ->
        NewWorkSheet(vm, target, onStarted = { onOpenChannel(ChannelPlace.channelKey(it.channel)) }, onDismiss = { newWork = null })
    }
    DestinationScaffold(
        "Attention", vm, snackbar, onSettings,
        onNewChat = ({ newWork = NewWorkTarget.of(vm.projectToStartIn()) }).takeIf { link.canStartChat },
    ) { remote, padding ->
        // Showing, the news in it is seen, and so is news that arrives while
        // it shows; but not while a conversation opened from it holds the
        // person's eye beside it, as on a tablet.
        LaunchedEffect(inbox, selected, remote.loaded) { if (selected == null) vm.attentionSeen() }
        val acts = remember(vm, onOpen) {
            CardActs(onOpen, onDecide = vm::decide, onAnswer = vm::answer, onClear = { vm.clear(listOf(it)) })
        }
        deciding?.let { session ->
            // In the list's place while it shows: a decision made is a card gone.
            DecisionOverList(
                vm, session, snackbar,
                onOpen = {
                    vm.endDeciding()
                    onOpen(session)
                },
                onClose = vm::endDeciding,
            )
        }
        val channels = remember(remote.projects) {
            remote.projects.orEmpty().flatMap { project -> project.channels.map { it.id to it.title } }.toMap()
        }
        if (inbox.isEmpty) {
            EmptyState(
                Icons.Outlined.DoneAll,
                "Nothing needs you",
                "Approvals, questions, failures and finished work from your agents appear here.",
                Modifier.padding(padding),
            )
        } else {
            val list = rememberLazyListState()
            LazyColumn(
                state = list,
                contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + if (link.canStartChat) NewChatRoom else 16.dp),
                modifier = Modifier.fillMaxSize(),
            ) {
                section(list, shown.computerChanges, vm::alertSeen, "Needs you", inbox.needsYou, channels, selected, now, live = remote.live, answering, acts, onClearAll = null)
                section(list, shown.computerChanges, vm::alertSeen, "Failed", inbox.failed, channels, selected, now, live = remote.live, answering, acts, onClearAll = vm::clear)
                section(list, shown.computerChanges, vm::alertSeen, "Finished", inbox.finished, channels, selected, now, live = remote.live, answering, acts, onClearAll = vm::clear)
            }
        }
    }
}

/** What a card does when it, or a button on it, is tapped. */
@Immutable
private class CardActs(
    val onOpen: (String) -> Unit,
    /** Opens the session's request over the list, to read in full and answer. */
    val onDecide: (String) -> Unit,
    val onAnswer: (AttentionEntry, QuickAnswer) -> Unit,
    val onClear: (AttentionEntry) -> Unit,
)

private fun LazyListScope.section(
    list: LazyListState,
    changes: Int,
    onSeen: (String, Int) -> Unit,
    title: String,
    entries: List<AttentionEntry>,
    channels: Map<String, String>,
    selected: String?,
    now: Long,
    live: Boolean,
    answering: Map<Answering, String>,
    acts: CardActs,
    /** Clears the section's news at once; null where nothing can be cleared in bulk. */
    onClearAll: ((List<AttentionEntry>) -> Unit)?,
) {
    if (entries.isEmpty()) return
    item(key = "section/$title", contentType = "section") {
        val clearable = entries.count { it.clearable }
        Row(
            Modifier
                .fillMaxWidth()
                .clearOfSides()
                .padding(start = 16.dp, end = 8.dp, top = 12.dp)
                .defaultMinSize(minHeight = 48.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(
                Modifier.weight(1f).semantics(mergeDescendants = true) { heading() },
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(title, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
                Spacer(Modifier.width(8.dp))
                Text("${entries.size}", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            // Only with more than one: a single card has its own Clear.
            if (onClearAll != null && clearable > 1) {
                TextButton(
                    onClick = { onClearAll(entries) },
                    enabled = live || entries.none { it.clearable && it.notices.isNotEmpty() },
                    modifier = Modifier
                        .defaultMinSize(minHeight = 48.dp)
                        .semantics { contentDescription = "Clear all $clearable ${title.lowercase()}" },
                ) { Text("Clear all") }
            }
        }
    }
    items(entries, key = { it.key }, contentType = { "entry" }) { entry ->
        if (entry.ask.needsAnswer || entry.ask == Ask.Failed) {
            MarkAlertSeen(list, entry.key, AgentAlerts.seenKey(entry), changes, onSeen)
        }
        AttentionCard(entry, channels, selected == entry.session?.id, now, live, Answering.of(entry)?.let(answering::get), acts)
    }
}

/** What [ask] says, as the card's headline: what is asked, not that something is. */
fun askHeadline(ask: Ask): String = when (ask) {
    Ask.Approval -> "Wants your approval"
    Ask.Question -> "Asks you a question"
    Ask.Plan -> "Has a plan for you to review"
    Ask.Consent -> "Asks for your consent"
    Ask.Reply -> "Waiting for your reply"
    Ask.Messages -> "Sent messages for you"
    Ask.Automation -> "An automation needs you"
    Ask.Failed -> "Failed"
    Ask.Problem -> "Stopped by a problem"
    Ask.NotResumed -> "Didn't resume when the computer restarted"
    Ask.Interrupted -> "Stopped before saying how it went"
    Ask.Finished -> "Finished"
    Ask.Stopped -> "Stopped"
}

/**
 * What [aside] adds to a card that leads with a request, in a line: such
 * as "2 new messages: the newest one's opening".
 */
fun asideLine(aside: AttentionAside): String {
    val count = aside.notices.size
    val what = when (aside.ask) {
        Ask.Messages -> if (count == 1) "New message" else "$count new messages"
        Ask.Automation -> if (count == 1) askHeadline(aside.ask) else "$count automations need you"
        else -> askHeadline(aside.ask)
    }
    return aside.preview?.let { "$what: $it" } ?: what
}

/** What an Attention card asks, by the desktop's mark where it has one. */
@Composable
internal fun askIcon(ask: Ask): ImageVector = when (ask) {
    Ask.Approval, Ask.Consent -> DesktopMark.Permission
    Ask.Question -> DesktopMark.Question
    Ask.Plan -> DesktopMark.Plan
    Ask.Reply -> DesktopMark.Waiting
    Ask.Messages -> Icons.Outlined.MarkChatUnread
    Ask.Automation -> Icons.Outlined.PauseCircle
    Ask.Failed, Ask.NotResumed, Ask.Interrupted -> DesktopMark.Error
    Ask.Problem -> Icons.Outlined.Warning
    Ask.Finished -> Icons.Outlined.CheckCircle
    Ask.Stopped -> Icons.Outlined.StopCircle
}

@Composable
private fun AttentionCard(
    entry: AttentionEntry,
    channels: Map<String, String>,
    selected: Boolean,
    now: Long,
    live: Boolean,
    /** The answer given to its request that is under way, by its label. */
    answering: String?,
    acts: CardActs,
) {
    val status = LocalStatusColors.current
    val session = entry.session
    // A limit says until when, rather than only that something stopped it.
    val clock = LocalContext.current.let { context -> remember(context, now) { localClock(context, now) } }
    val limited = session?.takeIf { entry.ask == Ask.Problem || entry.ask == Ask.Failed }?.let { limitHeadline(it, clock) }
    val accent: Color = when {
        entry.ask.needsAnswer -> status.attention
        entry.ask == Ask.Finished -> status.success
        entry.ask == Ask.Stopped -> MaterialTheme.colorScheme.onSurfaceVariant
        else -> MaterialTheme.colorScheme.error
    }
    // Its channel opens on its tab: a conversation, or a terminal agent's screen.
    val target = session?.takeIf(::opensOnPhone)?.id
    val channel = session?.channel?.let(channels::get)?.ifBlank { "New channel" }
    val name = session?.let(::sessionName)
    val project = session?.project?.takeIf { it.isNotBlank() }
    val place = listOfNotNull(
        if (name != null) name.placeBesideIt(project) else project,
        channel,
    ).joinToString(" / ")
    val title = name?.text ?: "On the computer"
    val context = listOfNotNull(
        place.ifBlank { null },
        name?.besideIt(session.providerLabel),
        relativeAge(session?.activeAt, now),
    ).joinToString(" · ").ifBlank { null }
    val elsewhere = when {
        // The phone only shows a terminal.
        session?.surface == SessionSurface.Terminal -> "Answer it in its terminal on the computer.".takeIf { entry.ask.needsAnswer }
        target != null -> null
        session != null && entry.ask.needsAnswer -> "Answer it on the computer."
        else -> null
    }

    val content: @Composable () -> Unit = {
        Row(Modifier.padding(start = 16.dp, top = 12.dp, bottom = if (entry.clearable) 4.dp else 12.dp, end = 12.dp)) {
            Icon(askIcon(entry.ask), null, tint = accent, modifier = Modifier.padding(top = 2.dp).size(22.dp))
            Spacer(Modifier.width(14.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                // What is asked, then of which agent: the name is what tells
                // one card from another, so it gets the room.
                Text(
                    limited ?: askHeadline(entry.ask),
                    style = MaterialTheme.typography.labelLarge,
                    color = accent,
                )
                Text(
                    title,
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.Medium,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
                context?.let {
                    Text(
                        it,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                (session?.takeIf { limited != null }?.let(::limitDetail) ?: entry.detail)?.let {
                    // Answered from here, all of what is asked shows.
                    val lines = if (entry.answers.isEmpty()) 4 else Int.MAX_VALUE
                    Text(it, style = MaterialTheme.typography.bodyMedium, maxLines = lines, overflow = TextOverflow.Ellipsis)
                }
                // Beneath the request, what else came while it waited.
                entry.asides.forEach { aside ->
                    Row(Modifier.padding(top = 2.dp), verticalAlignment = Alignment.CenterVertically) {
                        Icon(
                            askIcon(aside.ask),
                            null,
                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.size(16.dp),
                        )
                        Spacer(Modifier.width(6.dp))
                        Text(
                            asideLine(aside),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                elsewhere?.let {
                    Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                if (entry.answers.isNotEmpty()) {
                    QuickAnswers(entry.answers, entry.request?.token, title, live, answering) { acts.onAnswer(entry, it) }
                } else if (target != null && session.surface == SessionSurface.Chat && entry.request != null) {
                    // What takes more than a tap, or more reading than fits here, opens over the list.
                    FilledTonalButton(
                        onClick = { acts.onDecide(target) },
                        enabled = live,
                        modifier = Modifier.align(Alignment.End).padding(top = 8.dp).heightIn(min = 48.dp),
                    ) { Text(decideLabel(entry.ask)) }
                }
                if (entry.clearable) {
                    // A notice is cleared on the computer, so here and on the
                    // desktop alike, and waits for the connection; a problem
                    // with none is only dismissed here.
                    TextButton(
                        onClick = { acts.onClear(entry) },
                        enabled = live || entry.notices.isEmpty(),
                        modifier = Modifier.align(Alignment.End).defaultMinSize(minHeight = 48.dp),
                    ) { Text("Clear") }
                }
            }
        }
    }
    val modifier = Modifier
        .fillMaxWidth()
        .clearOfSides()
        .padding(horizontal = 12.dp, vertical = 4.dp)
        .then(target?.let { returnFocusTo(it) } ?: Modifier)
        .semantics { this.selected = selected }
    // A card with nothing to open on the phone isn't a button.
    when {
        target != null && entry.ask.needsAnswer -> ElevatedCard(
            onClick = { acts.onOpen(target) },
            modifier = modifier.semantics { onClick(label = openLabel(channel)) { acts.onOpen(target); true } },
            colors = if (selected) CardDefaults.elevatedCardColors(containerColor = MaterialTheme.colorScheme.secondaryContainer) else CardDefaults.elevatedCardColors(),
        ) { content() }
        target != null -> OutlinedCard(
            onClick = { acts.onOpen(target) },
            modifier = modifier.semantics { onClick(label = openLabel(channel)) { acts.onOpen(target); true } },
            colors = if (selected) CardDefaults.outlinedCardColors(containerColor = MaterialTheme.colorScheme.secondaryContainer) else CardDefaults.outlinedCardColors(),
        ) { content() }
        else -> OutlinedCard(modifier = modifier) { content() }
    }
}

/** What opens a request over the list, by what it [ask]s for. */
private fun decideLabel(ask: Ask): String = if (ask == Ask.Question) "Answer" else "Review"

/**
 * The [answers] that [request], named by its token, takes in one tap, side by side where their
 * labels fit. None stands out as the one to give, and one given waits here
 * until the card goes.
 */
@Composable
internal fun QuickAnswers(
    answers: List<QuickAnswer>,
    request: String?,
    /** The agent it answers. */
    title: String,
    live: Boolean,
    answering: String?,
    onAnswer: (QuickAnswer) -> Unit,
) {
    // Buttons that appear, or move, under a finger already on its way down
    // mustn't take that tap as an answer, whatever moved them: a card above
    // going, coming or growing, the connection's banner, or a scroll.
    val place = remember(request) { SettledPlace() }
    FlowRow(
        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
        verticalArrangement = Arrangement.spacedBy(8.dp),
        modifier = Modifier.fillMaxWidth().padding(top = 8.dp).onGloballyPositioned { place.at(it.positionInWindow()) },
    ) {
        answers.forEach { answer ->
            OutlinedButton(
                onClick = { if (place.settled()) onAnswer(answer) },
                enabled = live && answering == null,
                // Heard on its own, each says which agent it answers.
                modifier = Modifier.heightIn(min = 48.dp).semantics {
                    contentDescription = "${answer.label.ifBlank { answer.action }}: $title"
                    if (answering == answer.label) stateDescription = "Sending"
                },
            ) {
                if (answering == answer.label) {
                    CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = LocalContentColor.current)
                    Spacer(Modifier.width(8.dp))
                }
                Text(answer.label.ifBlank { answer.action })
            }
        }
    }
}

/** Where buttons are, and whether they have been there long enough to be what a tap is for. */
private class SettledPlace {
    private var position: Offset? = null
    private var since = TimeSource.Monotonic.markNow()

    fun at(now: Offset) {
        if (now == position) return
        position = now
        since = TimeSource.Monotonic.markNow()
    }

    fun settled(): Boolean = since.elapsedNow() >= ARM_DELAY
}
