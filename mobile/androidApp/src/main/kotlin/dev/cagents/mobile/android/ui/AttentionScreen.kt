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
import androidx.compose.material.icons.outlined.CloudOff
import androidx.compose.material.icons.outlined.Computer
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
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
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
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionAside
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.limitDetail
import dev.cagents.mobile.client.limitHeadline
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.Surface as SessionSurface
import kotlin.time.TimeSource

/** The card whose conversation is open beside the list, [session] on [computer]. */
data class Selected(val computer: String, val session: String)

/** One of the computers in the list, with what its cards need of it. */
private data class Listed(val vm: MainViewModel, val standing: Standing, val channels: Map<String, String>, val named: Boolean) {
    val live: Boolean get() = standing.link.live
}

/**
 * What needs the person on any computer: requests waiting on them first,
 * then failures, then what finished since they last looked. Each says what
 * it asks, and with several computers on which. What one asked that can't
 * be reached follows what can be answered, under a note that says so.
 */
@Composable
fun AttentionScreen(
    app: AppViewModel,
    snackbar: SnackbarHostState,
    selected: Selected?,
    onOpen: (MainViewModel, session: String) -> Unit,
    /** Opens a channel a chat was just started in, by its [ChannelPlace] key. */
    onOpenStarted: (computer: String, place: String) -> Unit,
    /** Shows what to know or change of a computer, such as why it can't be reached. */
    onComputer: (String) -> Unit,
) {
    val merged by app.attention.collectAsStateWithLifecycle()
    val standings by app.standings.collectAsStateWithLifecycle()
    val current by app.current.collectAsStateWithLifecycle()
    val computers by app.computers.collectAsStateWithLifecycle()
    val now = rememberNow()
    val deciding by app.deciding.collectAsStateWithLifecycle()
    val several = computers.size > 1
    val listed = remember(computers, standings) {
        standings.mapNotNull { standing ->
            val vm = computers.firstOrNull { it.id == standing.id } ?: return@mapNotNull null
            val channels = standing.link.projects.orEmpty().flatMap { project -> project.channels.map { it.id to it.title } }.toMap()
            Listed(vm, standing, channels, named = several)
        }.associateBy { it.vm.id }
    }
    var newWork by rememberSaveable(stateSaver = NewWorkTarget.Saver) { mutableStateOf<NewWorkTarget?>(null) }
    newWork?.let { target -> NewChatSheet(app, target, onChange = { newWork = it }, onOpenStarted, onDismiss = { newWork = null }) }
    // On the computer that shows, or else the first that can start one.
    val startOn = (listOfNotNull(current) + computers).firstOrNull { listed[it.id]?.standing?.link?.canStartChat == true }
    val onNewChat = startOn?.let { vm -> { newWork = NewWorkTarget.of(vm.projectToStartIn(), computer = vm.id) } }

    // Showing, the news in it is seen, and so is news that arrives while
    // it shows; but not while a conversation opened from it holds the
    // person's eye beside it, as on a tablet.
    listed.values.forEach { one ->
        key(one.vm.id) {
            LaunchedEffect(one.standing.attention.inbox, selected, one.standing.link.loaded) { if (selected == null) one.vm.attentionSeen() }
        }
    }
    deciding?.let { asked ->
        val vm = computers.firstOrNull { it.id == asked.computer }
        if (vm == null) {
            LaunchedEffect(asked) { app.endDeciding() }
        } else {
            // In the list's place while it shows: a decision made is a card gone.
            key(asked) {
                DecisionOverList(
                    vm, asked.session, snackbar,
                    onOpen = {
                        app.endDeciding()
                        onOpen(vm, asked.session)
                    },
                    onClose = app::endDeciding,
                )
            }
        }
    }
    val acts = remember(app, onOpen) {
        CardActs(
            onOpen,
            onDecide = { vm, session -> app.decide(vm.id, session) },
            onAnswer = { vm, entry, answer -> vm.answer(entry, answer) },
            onClear = { vm, entry -> vm.clear(listOf(entry)) },
        )
    }
    // As the merged list has them, so no card is in it twice while the two are a moment apart.
    val away = merged.away.mapNotNull { one -> listed[one.id]?.copy(standing = one) }
    // Of the ones that may still answer; the only computer's own page says how it stands.
    val connecting = if (several) listed.values.filter { !it.standing.away && !it.standing.link.loaded } else emptyList()
    val empty = merged.needsYou.isEmpty() && merged.failed.isEmpty() && merged.finished.isEmpty() && away.isEmpty() && connecting.isEmpty()
    val scroll = rememberLazyListState()
    // A card's answers are where the button is, so it gives them its words' room.
    val clear by remember { derivedStateOf { scroll.endIsClear } }
    // Emptied, there is no list, and its state stays as it last was.
    val inFull = { empty || clear }
    val list = @Composable { padding: PaddingValues ->
        AttentionList(scroll, merged, away, connecting, empty, listed, selected, now, acts, onComputer, room = if (onNewChat != null) NewChatRoom else 16.dp, padding)
    }
    if (several) {
        DestinationFrame("Attention", "On ${computers.size} computers", snackbar, onChooseComputer = null, onNewChat, inFull, content = list)
    } else {
        val vm = computers.firstOrNull() ?: return
        DestinationScaffold("Attention", vm, snackbar, onSettings = { onComputer(vm.id) }, onNewChat = onNewChat, newChatInFull = inFull) { _, padding -> list(padding) }
    }
}

@Composable
private fun AttentionList(
    list: LazyListState,
    merged: MergedAttention,
    /** The computers that can't be reached, and those not heard from yet. */
    away: List<Listed>,
    connecting: List<Listed>,
    empty: Boolean,
    listed: Map<String, Listed>,
    selected: Selected?,
    now: Long,
    acts: CardActs,
    onComputer: (String) -> Unit,
    /** Room beneath the last card. */
    room: Dp,
    padding: PaddingValues,
) {
    if (empty) {
        EmptyState(
            Icons.Outlined.DoneAll,
            "Nothing needs you",
            "Approvals, questions, failures and finished work from your agents appear here.",
            Modifier.padding(padding),
        )
        return
    }
    LazyColumn(
        state = list,
        contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + room),
        modifier = Modifier.fillMaxSize(),
    ) {
        if (merged.needsYou.isEmpty() && (away.isNotEmpty() || connecting.isNotEmpty())) {
            item(key = "none", contentType = "none") {
                Text(
                    if (away.any { it.standing.needsYou > 0 }) "Nothing else needs you" else "Nothing needs you",
                    style = MaterialTheme.typography.bodyLarge,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 16.dp),
                )
            }
        }
        section(list, "Needs you", merged.needsYou, listed, selected, now, acts, clears = false)
        connecting.forEach { one ->
            item(key = "connecting/${one.vm.id}", contentType = "connecting") { Connecting(one.standing.name) }
        }
        away.forEach { one ->
            item(key = "away/${one.vm.id}", contentType = "away") { Away(one, onComputer) }
            // Kept to read; it can be answered once the computer is back.
            cards(list, one.standing.attention.inbox.needsYou.map { PlacedEntry(one.vm.id, it) }, listed, selected, now, acts)
        }
        section(list, "Failed", merged.failed, listed, selected, now, acts, clears = true)
        section(list, "Finished", merged.finished, listed, selected, now, acts, clears = true)
    }
}

/** [name] is being reached for the first time since the app opened. */
@Composable
private fun Connecting(name: String) {
    Row(
        Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp).heightIn(min = 48.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
        Spacer(Modifier.width(12.dp))
        Text("Connecting to $name…", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** Says that a computer can't be reached, how old what it asked is, and what the person can do about it. */
@Composable
private fun Away(one: Listed, onComputer: (String) -> Unit) {
    val vm = one.vm
    val name = one.standing.name
    val link = one.standing.link
    val failure = (link.connection as? ConnectionState.NeedsAction)?.failure
    val (action, act) = when (failure) {
        is ConnectFailure.UnknownHostKey, is ConnectFailure.HostKeyChanged -> "Review" to vm::reviewHostKey
        is ConnectFailure.Unauthorized -> "Settings" to { onComputer(vm.id) }
        else -> "Try again" to vm::retryNow
    }
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        shape = MaterialTheme.shapes.medium,
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 12.dp, vertical = 8.dp),
    ) {
        Row(Modifier.padding(start = 16.dp, end = 4.dp, top = 8.dp, bottom = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Outlined.CloudOff, null, Modifier.size(22.dp), tint = MaterialTheme.colorScheme.error)
            Spacer(Modifier.width(14.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    when {
                        link.connection == ConnectionState.Offline -> "This phone is offline, so $name can’t be reached"
                        failure != null -> "Can’t connect to $name"
                        else -> "$name can’t be reached"
                    },
                    style = MaterialTheme.typography.titleSmall,
                )
                val age = link.lastHeard?.let { ageOf(it) }
                val asked = one.standing.needsYou > 0
                listOfNotNull(
                    failure?.message,
                    when {
                        age == null -> null
                        asked -> "What it asked is from $age."
                        else -> "Last heard from $age."
                    },
                ).joinToString(" ").ifEmpty { null }?.let {
                    Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            TextButton(onClick = act, modifier = Modifier.heightIn(min = 48.dp).semantics { contentDescription = "$action: $name" }) { Text(action) }
        }
    }
}

/** What a card does when it, or a button on it, is tapped, always on the computer it is from. */
@Immutable
private class CardActs(
    val onOpen: (MainViewModel, String) -> Unit,
    /** Opens the session's request over the list, to read in full and answer. */
    val onDecide: (MainViewModel, String) -> Unit,
    val onAnswer: (MainViewModel, AttentionEntry, QuickAnswer) -> Unit,
    val onClear: (MainViewModel, AttentionEntry) -> Unit,
)

private fun LazyListScope.section(
    list: LazyListState,
    title: String,
    entries: List<PlacedEntry>,
    listed: Map<String, Listed>,
    selected: Selected?,
    now: Long,
    acts: CardActs,
    /** Whether the section's news can be cleared at once. */
    clears: Boolean,
) {
    if (entries.isEmpty()) return
    item(key = "section/$title", contentType = "section") {
        // A notice is cleared on its computer, so only where that can be reached.
        val clearable = entries.filter { it.entry.clearable && (it.entry.notices.isEmpty() || listed[it.computer]?.live == true) }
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
            if (clears && entries.count { it.entry.clearable } > 1) {
                TextButton(
                    onClick = {
                        clearable.groupBy { it.computer }.forEach { (computer, its) -> listed[computer]?.vm?.clear(its.map { it.entry }) }
                    },
                    enabled = clearable.isNotEmpty(),
                    modifier = Modifier
                        .defaultMinSize(minHeight = 48.dp)
                        .semantics { contentDescription = "Clear all ${clearable.size} ${title.lowercase()}" },
                ) { Text("Clear all") }
            }
        }
    }
    cards(list, entries, listed, selected, now, acts)
}

private fun LazyListScope.cards(
    list: LazyListState,
    entries: List<PlacedEntry>,
    listed: Map<String, Listed>,
    selected: Selected?,
    now: Long,
    acts: CardActs,
) = items(entries, key = { it.key }, contentType = { "entry" }) { placed ->
    val on = listed[placed.computer] ?: return@items
    val entry = placed.entry
    if (entry.ask.needsAnswer || entry.ask == Ask.Failed) {
        MarkAlertSeen(list, placed.key, AgentAlerts.seenKey(entry), on.standing.attention.computerChanges, on.vm::alertSeen)
    }
    val answering by on.vm.answering.collectAsStateWithLifecycle()
    val isSelected = selected != null && selected.computer == placed.computer && selected.session == entry.session?.id
    AttentionCard(entry, on, isSelected, now, Answering.of(entry)?.let(answering::get), acts)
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
    /** The computer it is from. */
    on: Listed,
    selected: Boolean,
    now: Long,
    /** The answer given to its request that is under way, by its label. */
    answering: String?,
    acts: CardActs,
) {
    val status = LocalStatusColors.current
    val session = entry.session
    val vm = on.vm
    val live = on.live
    val computer = on.standing.name.takeIf { on.named }
    // A limit says until when, rather than only that something stopped it.
    val there = now + on.standing.link.clockAhead
    val clock = LocalContext.current.let { context -> remember(context, there) { localClock(context, there) } }
    val limited = session?.takeIf { entry.ask == Ask.Problem || entry.ask == Ask.Failed }?.let { limitHeadline(it, clock) }
    val accent: Color = when {
        entry.ask.needsAnswer -> status.attention
        entry.ask == Ask.Finished -> status.success
        entry.ask == Ask.Stopped -> MaterialTheme.colorScheme.onSurfaceVariant
        else -> MaterialTheme.colorScheme.error
    }
    // Its channel opens on its tab: a conversation, or a terminal agent's screen.
    val target = session?.takeIf(::opensOnPhone)?.id
    val channel = session?.channel?.let(on.channels::get)?.ifBlank { "New channel" }
    val name = session?.let(::sessionName)
    val project = session?.project?.takeIf { it.isNotBlank() }
    val place = listOfNotNull(
        if (name != null) name.placeBesideIt(project) else project,
        channel,
    ).joinToString(" / ")
    val title = name?.text ?: "On ${computer ?: "the computer"}"
    val context = listOfNotNull(
        place.ifBlank { null },
        name?.besideIt(session.providerLabel),
        relativeAge(session?.activeAt, now),
    ).joinToString(" · ").ifBlank { null }
    val elsewhere = when {
        // The phone only shows a terminal.
        session?.surface == SessionSurface.Terminal -> "Answer it in its terminal on ${computer ?: "the computer"}.".takeIf { entry.ask.needsAnswer }
        target != null -> null
        session != null && entry.ask.needsAnswer -> "Answer it on ${computer ?: "the computer"}."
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
                if (computer != null || context != null) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        if (computer != null) {
                            Icon(Icons.Outlined.Computer, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                            Spacer(Modifier.width(6.dp))
                        }
                        Text(
                            buildAnnotatedString {
                                computer?.let {
                                    withStyle(SpanStyle(fontWeight = FontWeight.Medium, color = MaterialTheme.colorScheme.onSurface)) { append(it) }
                                    if (context != null) append(" · ")
                                }
                                context?.let(::append)
                            },
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                (session?.takeIf { limited != null }?.let(::limitDetail) ?: entry.detail)?.let {
                    // Answered from here, all of what is asked shows.
                    val lines = if (entry.answers.isEmpty()) 4 else Int.MAX_VALUE
                    Text(
                        it,
                        style = MaterialTheme.typography.bodyMedium,
                        // What an approval would do is literal: a command, a path.
                        fontFamily = FontFamily.Monospace.takeIf { limited == null && entry.ask == Ask.Approval && entry.request != null },
                        maxLines = lines,
                        overflow = TextOverflow.Ellipsis,
                    )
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
                    QuickAnswers(entry.answers, entry.request?.token, listOfNotNull(title, computer).joinToString(", "), live, answering) { acts.onAnswer(vm, entry, it) }
                } else if (target != null && session.surface == SessionSurface.Chat && entry.request != null) {
                    // What takes more than a tap, or more reading than fits here, opens over the list.
                    FilledTonalButton(
                        onClick = { acts.onDecide(vm, target) },
                        enabled = live,
                        modifier = Modifier.align(Alignment.End).padding(top = 8.dp).heightIn(min = 48.dp),
                    ) { Text(decideLabel(entry.ask)) }
                }
                if (entry.clearable) {
                    // A notice is cleared on the computer, so here and on the
                    // desktop alike, and waits for the connection; a problem
                    // with none is only dismissed here.
                    TextButton(
                        onClick = { acts.onClear(vm, entry) },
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
        .then(target?.let { returnFocusTo(it, vm.id) } ?: Modifier)
        .semantics { this.selected = selected }
    // A card with nothing to open on the phone isn't a button.
    when {
        target != null && entry.ask.needsAnswer -> ElevatedCard(
            onClick = { acts.onOpen(vm, target) },
            modifier = modifier.semantics { onClick(label = openLabel(channel)) { acts.onOpen(vm, target); true } },
            colors = if (selected) CardDefaults.elevatedCardColors(containerColor = MaterialTheme.colorScheme.secondaryContainer) else CardDefaults.elevatedCardColors(),
        ) { content() }
        target != null -> OutlinedCard(
            onClick = { acts.onOpen(vm, target) },
            modifier = modifier.semantics { onClick(label = openLabel(channel)) { acts.onOpen(vm, target); true } },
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
