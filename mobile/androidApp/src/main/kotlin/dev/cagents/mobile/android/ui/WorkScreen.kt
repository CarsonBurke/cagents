package dev.cagents.mobile.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ArrowUpward
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.FilterList
import androidx.compose.material.icons.outlined.Warning
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.InputChip
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.workHint
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import dev.cagents.mobile.protocol.WorkSize

/**
 * What every computer's agents made, by project and last touched first, each
 * by what it does for people, and what holds it up only when something does:
 * the pull requests, or one press away the branches without one, which are
 * many and seldom say whether they are finished. What nothing has touched for
 * a while folds into the last row.
 */
@Composable
fun WorkScreen(
    app: AppViewModel,
    snackbar: SnackbarHostState,
    /** The item open beside the list. */
    selected: WorkItemRoute?,
    /** Opens one of the items listed, the others a swipe away. */
    onOpenWork: (WorkPlace, listed: List<WorkPlace>) -> Unit,
    /** Opens a session on its tab. */
    onOpenSession: (MainViewModel, session: String) -> Unit,
    /** Shows what to know or change of a computer. */
    onComputer: (String) -> Unit,
) {
    val all = everyComputer(app)
    var project by rememberSaveable { mutableStateOf<String?>(null) }
    val listed = listedWork(all)
    val merged = remember(listed) { MergedWork.of(listed) }
    val outdated = all.filter { it.link.loaded && !it.link.work }.map { it.name }
    // Only older computers: they have no pull requests to list.
    val onlyBranches = all.all { it.link.loaded && !it.link.work }
    val chosen by app.showsBranches.collectAsStateWithLifecycle()
    val branches = chosen || onlyBranches
    val (withPullRequest, without) = remember(merged) { merged.items.partition { it.item.pullRequest != null } }
    val ofKind = if (branches) without else withPullRequest
    // Only projects with something in progress are worth telling apart.
    val busy = remember(ofKind) { ofKind.map { it.project }.filter { it.isNotBlank() }.distinctBy(::projectKey).sortedBy(::projectKey) }
    val only = project?.takeIf { chosen -> busy.size > 1 && busy.any { projectKey(it) == projectKey(chosen) } }
    DestinationScaffold(
        Destination.Work, all, snackbar, onComputer,
        actions = { if (busy.size > 1) ProjectFilter(busy, only) { project = it } },
    ) { padding ->
        when {
            onlyBranches && merged.items.isEmpty() ->
                EmptyState(DesktopMark.PullRequest, "No work to show yet", workHint(outdated.joinToString(" and ")), Modifier.padding(padding).clearOfSides())
            merged.items.isEmpty() && !merged.complete && notConnected(all) ->
                NotConnected("Your work is listed once connected again.", Modifier.padding(padding))
            all.size == 1 && listed.all { it.work == null && it.failure == null } ->
                Box(Modifier.fillMaxSize().padding(padding), Alignment.Center) { CircularProgressIndicator() }
            else -> WorkList(
                merged,
                counts = remember(merged, only) {
                    fun List<PlacedWork>.counted() = count { only == null || projectKey(it.project) == projectKey(only) }
                    withPullRequest.counted() to without.counted()
                },
                shown = remember(ofKind, only) { if (only == null) ofKind else ofKind.filter { projectKey(it.project) == projectKey(only) } },
                only, { project = null },
                branches, app::showBranches.takeIf { !onlyBranches }, selected,
                onOpen = { placed, order ->
                    val vm = all.firstOrNull { it.id == placed.computer }?.vm
                    if (placed.session != null && vm != null) onOpenSession(vm, placed.session)
                    else onOpenWork(placed.place, order.filter { it.session == null }.map { it.place })
                },
                all, padding,
            ) {
                if (outdated.isNotEmpty()) item(key = "outdated", contentType = "note") { FindNote(workHint(outdated.joinToString(" and "))) }
                unreached(all, onComputer)
            }
        }
    }
}

/** Narrows the list to one of [projects], [only] when chosen. */
@Composable
private fun ProjectFilter(projects: List<String>, only: String?, onChoose: (String?) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box {
        IconButton(onClick = { open = true }) {
            Icon(Icons.Outlined.FilterList, "Show one project", tint = if (only != null) MaterialTheme.colorScheme.primary else LocalContentColor.current)
        }
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            (listOf<String?>(null) + projects).forEach { each ->
                DropdownMenuItem(
                    text = { Text(each ?: "All projects", maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    trailingIcon = if (each == only) ({ Icon(Icons.Outlined.Check, null) }) else null,
                    onClick = {
                        open = false
                        onChoose(each)
                    },
                    modifier = Modifier.semantics { selected = each == only },
                )
            }
        }
    }
}

/** Follows the computer's work in progress while it is on screen. */
@Composable
internal fun FollowWork(vm: MainViewModel) = DisposableEffect(vm) {
    vm.watchWork()
    onDispose { vm.unwatchWork() }
}

/** What each computer in [all] lists as its agents' work, followed while it is on screen. */
@Composable
internal fun listedWork(all: List<OnComputer>): List<ListedWork> = all.map { on ->
    key(on.id) {
        if (on.link.work) FollowWork(on.vm)
        val work by on.vm.work.collectAsStateWithLifecycle()
        val agents by on.vm.agents.collectAsStateWithLifecycle()
        val inbox by on.vm.inbox.collectAsStateWithLifecycle()
        val states = remember(agents) { agents?.let { states(it) }.orEmpty() }
        val finished = remember(inbox) { inbox.finished.filter { it.ask == Ask.Finished }.mapNotNullTo(HashSet()) { it.session?.id } }
        val outdated = on.link.loaded && !on.link.work
        remember(on.name, work, on.link.live, states, finished, outdated, agents?.tree) {
            // What an older computer's agents work on, short of what it can't list.
            val listed = if (outdated) agents?.tree?.let(::branchesOf) else work.work
            ListedWork(on.id, on.name, listed, outdated, work.failure.takeIf { !outdated }, on.link.live, states, finished)
        }
    }
}

/** What each session's row would mark, by its ID. */
private fun states(agents: MainViewModel.Agents): Map<String, RowState> = buildMap {
    agents.tree.sessions.forEach { session -> RowMark.stateOf(session, agents.dismissed)?.let { put(session.id, it) } }
}

@Composable
private fun WorkList(
    work: MergedWork,
    /** How many pull requests there are, and how many branches without one. */
    counts: Pair<Int, Int>,
    shown: List<PlacedWork>,
    only: String?,
    onEveryProject: () -> Unit,
    branches: Boolean,
    /** Null where there are only branches. */
    onShowBranches: ((Boolean) -> Unit)?,
    selected: WorkItemRoute?,
    /** Opens one, given all of them as listed. */
    onOpen: (PlacedWork, List<PlacedWork>) -> Unit,
    all: List<OnComputer>,
    padding: PaddingValues,
    /** What follows the work. */
    after: LazyListScope.() -> Unit,
) {
    val now = rememberNow()
    var older by rememberSaveable { mutableStateOf(false) }
    // What an agent just finished isn't folded away unread.
    val (stale, fresh) = remember(shown) { shown.partition { it.item.stale && !it.unread } }
    val projects = remember(fresh) { byProject(fresh) }
    val olderProjects = remember(stale) { byProject(stale) }
    val order = remember(projects, olderProjects) { (projects + olderProjects).flatMap { it.second } }
    fun LazyListScope.rows(items: List<PlacedWork>) = items(items, key = { it.key }, contentType = { "work" }) { placed ->
        val on = all.firstOrNull { it.id == placed.computer } ?: return@items
        // A pull request is the same one on every computer; whose a branch is, its project leaves open.
        val computer = on.vm.tellingApart(placed.project).takeIf { placed.item.pullRequest == null }
        Of(on) {
            WorkRow(
                placed.item,
                computer,
                state = placed.state,
                unread = placed.unread,
                selected = selected?.computer == placed.computer && selected.item == placed.item.id,
                now = now,
                onOpen = { onOpen(placed, order) },
                modifier = Modifier.animateItem().then(returnFocusTo(placed.session ?: placed.item.id, placed.computer)),
            )
        }
    }
    val nothing = work.items.isEmpty() && work.reading.isEmpty() && work.problems.isEmpty() && work.complete
    Column(Modifier.padding(top = padding.calculateTopPadding())) {
        if (onShowBranches != null && work.items.isNotEmpty()) {
            SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 4.dp)) {
                listOf("Pull requests" to counts.first, "Branches" to counts.second).forEachIndexed { index, (kind, count) ->
                    SegmentedButton(
                        selected = branches == (index == 1),
                        onClick = { onShowBranches(index == 1) },
                        shape = SegmentedButtonDefaults.itemShape(index, 2),
                        icon = {},
                        label = { ButtonLabel("$kind $count") },
                    )
                }
            }
        }
        if (only != null) {
            InputChip(
                selected = true,
                onClick = onEveryProject,
                label = { Text(only, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                trailingIcon = { Icon(Icons.Outlined.Close, "Show all projects", Modifier.size(18.dp)) },
                modifier = Modifier.clearOfSides().padding(horizontal = 16.dp),
            )
        }
        val list = rememberLazyListState()
        ScrollToTopWhenAsked(Destination.Work, list)
        LazyColumn(
            state = list,
            contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + 16.dp),
            modifier = Modifier.fillMaxSize(),
        ) {
            items(work.problems, key = { "problem/$it" }, contentType = { "problem" }) { Notice(it) }
            if (work.reading.isNotEmpty()) {
                item(key = "reading", contentType = "reading") {
                    Row(Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                        Spacer(Modifier.width(12.dp))
                        Text(
                            "Still reading ${work.reading.singleOrNull() ?: "${work.reading.size} projects"}",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            if (nothing) {
                item(key = "nothing", contentType = "nothing") {
                    EmptyState(
                        DesktopMark.PullRequest,
                        "Nothing in progress",
                        "Open pull requests, and branches with changes of their own, show here once your agents make some.",
                        Modifier.fillParentMaxHeight(0.8f).clearOfSides(),
                    )
                }
            } else if (shown.isEmpty() && work.reading.isEmpty() && work.complete) {
                item(key = "none", contentType = "none") {
                    Text(
                        if (branches) "No branches without a pull request" else "No open pull requests",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.clearOfSides().padding(16.dp),
                    )
                }
            }
            fun rows(projects: List<Pair<String, List<PlacedWork>>>, part: String) = projects.forEach { (project, items) ->
                if (project.isNotBlank() && only == null) {
                    item(key = "$part/${projectKey(project)}", contentType = "project") { ProjectHeading(project, items.size, Modifier.animateItem()) }
                }
                rows(items)
            }
            rows(projects, "project")
            if (stale.isNotEmpty()) {
                item(key = "older", contentType = "older") {
                    OlderRow(stale.size, all = fresh.isEmpty(), open = older) { older = !older }
                }
                if (older) rows(olderProjects, "older")
            }
            after()
        }
    }
}

/** [items] by project, by name, each project's in the order they came. */
internal fun byProject(items: List<PlacedWork>): List<Pair<String, List<PlacedWork>>> =
    items.groupBy { projectKey(it.project) }.toSortedMap().values.map { its -> its.first().project to its }

@Composable
private fun ProjectHeading(name: String, count: Int, modifier: Modifier = Modifier) {
    Row(modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp).padding(start = 32.dp).semantics(mergeDescendants = true) { heading() }) {
        Text(name, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(8.dp))
        Text("$count", style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/**
 * Why the item stands where it does, where its facts don't say so. A computer
 * that says no next step still says what became of the item's problems.
 */
internal fun WorkItem.stepText(): String? =
    (if (nextStep != null) nextStep?.reason else sentBack?.text)?.replace("`", "")?.ifBlank { null }

/** Whether [stepText] is about something the person has to do. */
internal val WorkItem.stepNeedsYou: Boolean
    get() = nextStep?.let { it.group == NextStepGroup.NeedsYou } ?: (sentBack?.needsYou == true)

/** Whether [stepText] already says that some of it is not pushed. */
internal val WorkItem.stepSaysUnpushed: Boolean
    get() = stepText()?.contains("pushed") == true

/** Where what nothing has touched for a while is folded. */
@Composable
private fun OlderRow(count: Int, all: Boolean, open: Boolean, onToggle: () -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .clickable(onClickLabel = if (open) "Fold" else "Show", onClick = onToggle)
            .heightIn(min = 48.dp)
            .clearOfSides()
            .padding(horizontal = 16.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            if (all) "$count, none touched lately" else "$count older",
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f),
        )
        Icon(if (open) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** What holds [WorkItem] up, in a short sentence, and how it is coloured and marked. */
internal data class HeldUp(val text: String, val tone: Tone, val mark: Mark) {
    /** Whether something went wrong, it waits for the person, or it only says how the work stands. */
    enum class Tone { Problem, NeedsYou, Quiet }

    enum class Mark { Agent, Conflicts, Failed, Review, Unpushed, Other }
}

@Composable
private fun HeldUp.Tone.color(): Color = when (this) {
    HeldUp.Tone.Problem -> MaterialTheme.colorScheme.error
    HeldUp.Tone.NeedsYou -> LocalStatusColors.current.attention
    HeldUp.Tone.Quiet -> MaterialTheme.colorScheme.onSurfaceVariant
}

/**
 * What [item] waits for or lacks, or null for neither: what an agent on it, in
 * [state], asks comes first, since nothing else moves until that is answered.
 * What an agent is putting right isn't held up.
 */
internal fun heldUp(item: WorkItem, state: RowState?): HeldUp? {
    val pullRequest = item.pullRequest
    if (pullRequest != null && pullRequest.state != PullRequestState.Open) return null
    // Not where its computer asks for the person.
    val waitsForUsage = (state == RowState.Limited || state == RowState.UsageWait) && !item.stepNeedsYou
    if (state?.needsYou == true || waitsForUsage) {
        val (text, tone) = when (state) {
            RowState.Failed -> "Its agent stopped on an error." to HeldUp.Tone.Problem
            // It goes on without the person once there is usage again.
            RowState.UsageWait -> "Its agent is waiting for usage." to HeldUp.Tone.Quiet
            RowState.Limited -> "Its agent is out of usage." to HeldUp.Tone.NeedsYou
            else -> "${rowStateLabel(state)}." to HeldUp.Tone.NeedsYou
        }
        return HeldUp(text, tone, HeldUp.Mark.Agent)
    }
    if (state == RowState.Working || item.nextStep?.group == NextStepGroup.UnderWay) return null
    // Said in full by the computer where it tried to put it right and couldn't.
    val said = item.stepText()?.takeIf { item.stepNeedsYou }?.let { if (it.last() in ".!?…") it else "$it." }
    if (pullRequest != null) {
        if (pullRequest.conflicts) return HeldUp(said ?: "Has merge conflicts.", HeldUp.Tone.Problem, HeldUp.Mark.Conflicts)
        val failed = pullRequest.checks?.failed ?: 0
        if (failed > 0) return HeldUp(said ?: if (failed == 1) "1 check fails." else "$failed checks fail.", HeldUp.Tone.Problem, HeldUp.Mark.Failed)
        if (pullRequest.review == ReviewState.ChangesRequested) return HeldUp(said ?: "A reviewer asked for changes.", HeldUp.Tone.Problem, HeldUp.Mark.Review)
    }
    // Nobody is about to merge a draft, so what it lacks can wait.
    val lacks = if (said == null && pullRequest?.draft == true) HeldUp.Tone.Quiet else HeldUp.Tone.NeedsYou
    if (item.unpushed) return HeldUp(said ?: "Has commits that aren’t pushed.", lacks, HeldUp.Mark.Unpushed)
    if (said != null) return HeldUp(said, HeldUp.Tone.NeedsYou, HeldUp.Mark.Other)
    val cancelled = pullRequest?.checks?.takeIf { it.pending == 0 }?.cancelled ?: 0
    if (cancelled > 0) return HeldUp(if (cancelled == 1) "1 check was cancelled." else "$cancelled checks were cancelled.", lacks, HeldUp.Mark.Other)
    if (item.uncommitted > 0) return HeldUp("Has changes that aren’t committed.", HeldUp.Tone.Quiet, HeldUp.Mark.Other)
    return null
}

/** Whether [item] can be merged as it is, as far as its computer knows. */
internal fun readyToMerge(item: WorkItem, held: HeldUp?): Boolean =
    (held == null || held.tone == HeldUp.Tone.Quiet) && item.pullRequest?.state == PullRequestState.Open && item.nextStep?.group == NextStepGroup.ReadyToMerge

/** What stands before an item: that an agent works on it, that it is ready to merge, how its agent stands otherwise, what holds it up, or what it is. */
@Composable
private fun WorkRowMark(item: WorkItem, held: HeldUp?, state: RowState?, modifier: Modifier) {
    val pullRequest = item.pullRequest
    val glyph = when (held?.mark) {
        HeldUp.Mark.Conflicts -> Icons.Outlined.Warning
        HeldUp.Mark.Failed -> Icons.Outlined.Close
        HeldUp.Mark.Review -> DesktopMark.Question
        HeldUp.Mark.Unpushed -> Icons.Outlined.ArrowUpward
        else -> null
    }
    when {
        // An agent at work may be changing it, which its computer notices a little later.
        readyToMerge(item, held) && state != RowState.Working -> Icon(Icons.Outlined.Check, null, modifier, tint = LocalStatusColors.current.success)
        state != null && (held == null || held.mark == HeldUp.Mark.Agent) -> RowStateMark(state, modifier)
        // What a draft lacks can wait because it is one, so its mark says that.
        held != null -> Icon(glyph?.takeIf { held.tone != HeldUp.Tone.Quiet } ?: workMark(pullRequest), null, modifier, tint = held.tone.color())
        // Green says that it is ready.
        pullRequest?.state == PullRequestState.Open -> Icon(workMark(pullRequest), null, modifier, tint = MaterialTheme.colorScheme.onSurfaceVariant)
        else -> Icon(workMark(pullRequest), null, modifier, tint = workTint(pullRequest))
    }
}

/** A branch or pull request by its title, then in a few lines what holds it up, if anything does, and what it does. */
@Composable
private fun WorkRow(
    item: WorkItem,
    /** The computer it is on, where that isn't plain. */
    computer: String?,
    /** The most pressing state of the agents on it. */
    state: RowState?,
    /** Whether an agent finished on it since the person last read it. */
    unread: Boolean,
    selected: Boolean,
    now: Long,
    onOpen: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val colors = MaterialTheme.colorScheme
    val held = remember(item, state) { heldUp(item, state) }
    val summary = item.summary?.takeIf { it.isNotBlank() && it != item.title }
    val spoken = remember(item, computer, state, held, unread, now) {
        listOfNotNull(
            item.title,
            "Unread".takeIf { unread },
            workKind(item.pullRequest),
            computer?.let { "on $it" },
            held?.text?.removeSuffix("."),
            "Ready to merge".takeIf { readyToMerge(item, held) },
            state?.takeIf { held?.mark != HeldUp.Mark.Agent }?.let { "agent: ${rowStateLabel(it)}" },
            summary?.removeSuffix("."),
            spokenAge(item.touchedAt, now)?.let { "last changed $it" },
        ).joinToString(". ")
    }
    Row(
        modifier
            .fillMaxWidth()
            .clickable(onClickLabel = "Read", onClick = onOpen)
            .clearAndSetSemantics {
                contentDescription = spoken
                this.selected = selected
            }
            .background(if (selected) colors.secondaryContainer else colors.surface)
            .clearOfSides()
            .padding(horizontal = 16.dp, vertical = 10.dp),
    ) {
        WorkRowMark(item, held, state, Modifier.padding(top = 2.dp).size(20.dp))
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Row {
                Text(
                    item.title,
                    style = MaterialTheme.typography.bodyLarge,
                    fontWeight = if (unread) FontWeight.SemiBold else null,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                Spacer(Modifier.width(8.dp))
                Text(relativeAge(item.touchedAt, now).orEmpty(), style = MaterialTheme.typography.labelMedium, color = colors.onSurfaceVariant, modifier = Modifier.padding(top = 4.dp))
            }
            if (held != null || summary != null) {
                val tint = held?.tone?.color() ?: Color.Unspecified
                Text(
                    buildAnnotatedString {
                        held?.let { withStyle(SpanStyle(color = tint)) { append(it.text) } }
                        if (held != null && summary != null) append(' ')
                        summary?.let(::append)
                    },
                    style = MaterialTheme.typography.bodyMedium,
                    color = colors.onSurfaceVariant,
                    maxLines = 3,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.padding(top = 2.dp),
                )
            }
            computer?.let {
                Text(it, style = MaterialTheme.typography.labelMedium, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 2.dp))
            }
        }
    }
}

/** What a page says of [pullRequest] in passing, once nothing holds it up: its checks, and [ready] to merge, which assurances it lacks. */
internal fun checkFacts(pullRequest: WorkPullRequest, ready: Boolean): List<String> = buildList {
    if (pullRequest.state != PullRequestState.Open) return@buildList
    val checks = pullRequest.checks
    if (checks != null && checks.failed == 0) {
        if (checks.pending > 0) add("${count(checks.pending.toLong(), "check")} running")
        else if (checks.cancelled > 0) add("${count(checks.cancelled.toLong(), "check")} cancelled")
        else if (checks.passed > 0) add("checks passed")
    }
    if (ready) {
        if (pullRequest.review == null) add("not reviewed")
        if (checks == null) add("no checks") else if (checks.passed == 0) add("checks skipped")
    }
}

/** "+14 −3", leaving out what is none; null when it changes no line. */
internal fun lineCounts(size: WorkSize): String? = listOfNotNull(
    "+${size.addedLines}".takeIf { size.addedLines > 0 },
    "−${size.removedLines}".takeIf { size.removedLines > 0 },
).joinToString(" ").ifEmpty { null }

internal fun count(n: Long, what: String) = "$n $what${if (n == 1L) "" else "s"}"

/** What an item is, by the desktop's mark for it. */
@Composable
internal fun workMark(pullRequest: WorkPullRequest?): ImageVector = when {
    pullRequest == null -> DesktopMark.Branch
    pullRequest.state == PullRequestState.Merged -> DesktopMark.MergedPullRequest
    pullRequest.state == PullRequestState.Closed -> DesktopMark.ClosedPullRequest
    pullRequest.draft -> DesktopMark.DraftPullRequest
    else -> DesktopMark.PullRequest
}

@Composable
internal fun workTint(pullRequest: WorkPullRequest?): Color = when {
    pullRequest?.state == PullRequestState.Merged -> LocalStatusColors.current.merged
    pullRequest?.state == PullRequestState.Closed -> MaterialTheme.colorScheme.error
    pullRequest?.state == PullRequestState.Open && !pullRequest.draft -> LocalStatusColors.current.success
    else -> MaterialTheme.colorScheme.onSurfaceVariant
}

/** What an item is, in words: "Draft pull request 12", or "Branch". */
internal fun workKind(pullRequest: WorkPullRequest?): String = when {
    pullRequest == null -> "Branch"
    pullRequest.state == PullRequestState.Merged -> "Merged pull request ${pullRequest.number}"
    pullRequest.state == PullRequestState.Closed -> "Closed pull request ${pullRequest.number}"
    pullRequest.draft -> "Draft pull request ${pullRequest.number}"
    else -> "Pull request ${pullRequest.number}"
}
