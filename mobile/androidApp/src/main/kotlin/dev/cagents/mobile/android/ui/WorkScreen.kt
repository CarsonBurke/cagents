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
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.FilterList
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
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.byNextStep
import dev.cagents.mobile.client.workHint
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import dev.cagents.mobile.protocol.WorkSize

/**
 * Work in progress in every computer's projects, last touched first, each by
 * what it does and its facts: the pull requests, by what comes next for them,
 * or one press away the branches without one, which are many and seldom say
 * whether they are finished. What nothing has touched for a while folds into
 * the last row.
 */
@Composable
fun WorkScreen(
    app: AppViewModel,
    snackbar: SnackbarHostState,
    /** The item open beside the list. */
    selected: WorkItemRoute?,
    onOpenWork: (computer: String, item: String) -> Unit,
    /** Opens a session on its tab. */
    onOpenSession: (MainViewModel, session: String) -> Unit,
    /** Shows what to know or change of a computer. */
    onComputer: (String) -> Unit,
) {
    val all = everyComputer(app)
    var project by rememberSaveable { mutableStateOf<String?>(null) }
    val listed = all.map { on ->
        key(on.id) {
            if (on.link.work) FollowWork(on.vm)
            val work by on.vm.work.collectAsStateWithLifecycle()
            val agents by on.vm.agents.collectAsStateWithLifecycle()
            val states = remember(agents) { agents?.let { states(it) }.orEmpty() }
            val outdated = on.link.loaded && !on.link.work
            remember(on.name, work, on.link.live, states, outdated, agents?.tree) {
                // What an older computer's agents work on, short of what it can't list.
                val listed = if (outdated) agents?.tree?.let(::branchesOf) else work.work
                ListedWork(on.id, on.name, listed, outdated, work.failure.takeIf { !outdated }, on.link.live, states)
            }
        }
    }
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
        "Work", all, snackbar, onComputer,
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
                named = only == null && busy.size > 1, only, { project = null },
                branches, app::showBranches.takeIf { !onlyBranches }, selected,
                onOpen = { placed ->
                    val vm = all.firstOrNull { it.id == placed.computer }?.vm
                    if (placed.session != null && vm != null) onOpenSession(vm, placed.session) else onOpenWork(placed.computer, placed.item.id)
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
    /** Whether rows say their project. */
    named: Boolean,
    only: String?,
    onEveryProject: () -> Unit,
    branches: Boolean,
    /** Null where there are only branches. */
    onShowBranches: ((Boolean) -> Unit)?,
    selected: WorkItemRoute?,
    onOpen: (PlacedWork) -> Unit,
    all: List<OnComputer>,
    padding: PaddingValues,
    /** What follows the work. */
    after: LazyListScope.() -> Unit,
) {
    val now = rememberNow()
    var older by rememberSaveable { mutableStateOf(false) }
    val (stale, fresh) = remember(shown) { shown.partition { it.item.stale } }
    val steps = remember(fresh) { byNextStep(fresh) { it.item } }
    fun LazyListScope.rows(items: List<PlacedWork>) = items(items, key = { it.key }, contentType = { "work" }) { placed ->
        val on = all.firstOrNull { it.id == placed.computer } ?: return@items
        val computer = on.vm.tellingApart(placed.project).takeIf { placed.item.pullRequest == null }
        Of(on) {
            WorkRow(
                placed.item,
                // Said only where the list mixes projects, and whose only where a branch leaves it open.
                projectName = listOfNotNull(placed.project.takeIf { named }, computer).joinToString(" on ").ifEmpty { null },
                state = placed.state,
                selected = selected?.computer == placed.computer && selected.item == placed.item.id,
                now = now,
                onOpen = { onOpen(placed) },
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
                        label = { Text("$kind $count", maxLines = 1, overflow = TextOverflow.Ellipsis) },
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
        LazyColumn(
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
            // One group of what the computer says nothing of tells nothing apart.
            if (branches || steps.keys.singleOrNull() == NextStepGroup.Unknown) {
                rows(fresh)
            } else {
                steps.forEach { (group, items) ->
                    item(key = "group/$group", contentType = "group") { GroupHeading(groupLabel(group), items.size, Modifier.animateItem()) }
                    rows(items)
                }
            }
            if (stale.isNotEmpty()) {
                item(key = "older", contentType = "older") {
                    OlderRow(stale.size, all = fresh.isEmpty(), open = older) { older = !older }
                }
                if (older) rows(stale)
            }
            after()
        }
    }
}

/** The desktop's words for each. */
internal fun groupLabel(group: NextStepGroup): String = when (group) {
    NextStepGroup.NeedsYou -> "Needs you"
    NextStepGroup.ReadyToMerge -> "Ready to merge"
    NextStepGroup.UnderWay -> "Under way"
    NextStepGroup.Unknown -> "Everything else"
}

@Composable
private fun GroupHeading(label: String, count: Int, modifier: Modifier = Modifier) {
    Row(modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp).semantics(mergeDescendants = true) { heading() }) {
        Text(label, style = MaterialTheme.typography.titleSmall)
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

/** A branch or pull request by what it does: its title, the first sentence about it, and its facts. */
@Composable
private fun WorkRow(
    item: WorkItem,
    /** Whose it is, as far as that isn't plain. */
    projectName: String?,
    /** The most pressing state of the agents on it. */
    state: RowState?,
    selected: Boolean,
    now: Long,
    onOpen: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val colors = MaterialTheme.colorScheme
    val facts = remember(item, projectName) { workFacts(item, projectName) }
    val spoken = remember(item, projectName, state, now) {
        listOfNotNull(
            item.title,
            workKind(item.pullRequest),
            state?.let { "agent: ${rowStateLabel(it)}" },
            item.stepText(),
            item.summary?.takeIf { it != item.title },
            facts.joinToString(", ") { it.spoken },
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
        Icon(workMark(item.pullRequest), null, Modifier.padding(top = 2.dp).size(20.dp), tint = workTint(item.pullRequest))
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Row {
                Text(
                    item.title,
                    style = MaterialTheme.typography.bodyLarge,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                Spacer(Modifier.width(8.dp))
                Row(Modifier.padding(top = 2.dp), verticalAlignment = Alignment.CenterVertically) {
                    state?.let {
                        RowStateMark(it, size = 16.dp)
                        Spacer(Modifier.width(6.dp))
                    }
                    Text(relativeAge(item.touchedAt, now).orEmpty(), style = MaterialTheme.typography.labelMedium, color = colors.onSurfaceVariant)
                }
            }
            // Work of one commit is often named by it.
            item.summary?.takeIf { it != item.title }?.let {
                Text(it, style = MaterialTheme.typography.bodyMedium, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            item.stepText()?.let {
                Text(
                    it,
                    style = MaterialTheme.typography.bodyMedium,
                    color = if (item.stepNeedsYou) LocalStatusColors.current.attention else colors.onSurfaceVariant,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.padding(top = 2.dp),
                )
            }
            if (facts.isNotEmpty()) {
                Text(
                    factsText(facts),
                    style = MaterialTheme.typography.labelMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.padding(top = 2.dp),
                )
            }
        }
    }
}

/** One thing a row says of its work, and how it is coloured. */
internal data class WorkFact(val text: String, val tone: Tone = Tone.Quiet, val spoken: String = text) {
    enum class Tone { Quiet, Problem, Attention, Success }
}

/**
 * What a row says beneath its words, what is wrong first: then what GitHub
 * waits for, what is on the computer alone, [project], and how much it
 * changes. A narrow phone cuts off the end, so the least comes last.
 */
internal fun workFacts(item: WorkItem, project: String?): List<WorkFact> = buildList {
    val pullRequest = item.pullRequest
    if (pullRequest != null) addAll(pullRequestFacts(pullRequest, item.nextStep?.group == NextStepGroup.ReadyToMerge))
    if (item.uncommitted > 0) add(WorkFact("${item.uncommitted} not committed", spoken = "${count(item.uncommitted.toLong(), "file")} not committed"))
    if (item.unpushed && !item.stepSaysUnpushed) add(WorkFact("Not all pushed"))
    project?.takeIf { it.isNotBlank() }?.let { add(WorkFact(it)) }
    item.size?.let { size ->
        val lines = lineCounts(size)
        if (lines != null) add(WorkFact(lines, spoken = "${size.addedLines} lines added, ${size.removedLines} removed"))
        // A mode or a picture changes no line.
        else if (size.files > 0) add(WorkFact(count(size.files, "file")))
    }
}

/** [ready] to merge, it also says which assurances it lacks: neither holds it back. */
private fun pullRequestFacts(pullRequest: WorkPullRequest, ready: Boolean): List<WorkFact> = buildList {
    when (pullRequest.state) {
        PullRequestState.Merged -> {
            add(WorkFact("Merged"))
            return@buildList
        }
        PullRequestState.Closed -> {
            add(WorkFact("Closed", WorkFact.Tone.Problem))
            return@buildList
        }
        else -> Unit
    }
    if (pullRequest.conflicts) add(WorkFact("Conflicts", WorkFact.Tone.Problem))
    val checks = pullRequest.checks
    if (checks != null && checks.failed > 0) add(WorkFact("${count(checks.failed.toLong(), "check")} failed", WorkFact.Tone.Problem))
    if (pullRequest.review == ReviewState.ChangesRequested) add(WorkFact("Changes requested", WorkFact.Tone.Problem))
    if (pullRequest.draft) add(WorkFact("Draft"))
    if (checks != null && checks.failed == 0) {
        if (checks.pending > 0) add(WorkFact("${count(checks.pending.toLong(), "check")} running", WorkFact.Tone.Attention))
        else if (checks.cancelled > 0) add(WorkFact("${count(checks.cancelled.toLong(), "check")} cancelled", WorkFact.Tone.Attention))
        else if (checks.passed > 0) add(WorkFact("Checks passed", WorkFact.Tone.Success))
    }
    if (pullRequest.review == ReviewState.Approved) add(WorkFact("Approved", WorkFact.Tone.Success))
    if (ready) {
        if (pullRequest.review == null) add(WorkFact("Not reviewed"))
        if (checks == null) add(WorkFact("No checks")) else if (checks.passed == 0) add(WorkFact("Checks skipped"))
    }
}

/** "+14 −3", leaving out what is none; null when it changes no line. */
internal fun lineCounts(size: WorkSize): String? = listOfNotNull(
    "+${size.addedLines}".takeIf { size.addedLines > 0 },
    "−${size.removedLines}".takeIf { size.removedLines > 0 },
).joinToString(" ").ifEmpty { null }

internal fun count(n: Long, what: String) = "$n $what${if (n == 1L) "" else "s"}"

@Composable
internal fun factsText(facts: List<WorkFact>): AnnotatedString {
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    val problem = MaterialTheme.colorScheme.error
    val status = LocalStatusColors.current
    return buildAnnotatedString {
        facts.forEachIndexed { index, fact ->
            if (index > 0) withStyle(SpanStyle(color = quiet)) { append(" · ") }
            val color = when (fact.tone) {
                WorkFact.Tone.Quiet -> quiet
                WorkFact.Tone.Problem -> problem
                WorkFact.Tone.Attention -> status.attention
                WorkFact.Tone.Success -> status.success
            }
            withStyle(SpanStyle(color = color)) { append(fact.text) }
        }
    }
}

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
