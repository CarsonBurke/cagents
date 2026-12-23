package dev.cagents.mobile.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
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
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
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
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import dev.cagents.mobile.protocol.WorkSize

/**
 * Work in progress across the computer's projects, last touched first, each
 * by what it does and its facts: the pull requests, by what comes next for them, or one press away the
 * branches without one, which are many and seldom say whether they are
 * finished. What nothing has touched for a while folds into the last row. A
 * computer whose cagents doesn't list its work shows its agents' branches.
 */
@Composable
fun WorkScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    /** The item, or on an older computer the session, open beside the list. */
    selected: String?,
    onOpenWork: (item: String) -> Unit,
    onOpen: (session: String) -> Unit,
    onSettings: () -> Unit,
    /** Changes which computer shows; null with only one. */
    onChooseComputer: (() -> Unit)?,
) {
    val computer by vm.name.collectAsStateWithLifecycle()
    DestinationScaffold("Work", vm, snackbar, onSettings, onChooseComputer) { link, padding ->
        if (!link.work) {
            AgentBranches(vm, computer, selected, onOpen, padding)
            return@DestinationScaffold
        }
        FollowWork(vm)
        val listed by vm.work.collectAsStateWithLifecycle()
        val agents by vm.agents.collectAsStateWithLifecycle()
        val work = listed.work
        val failure = listed.failure
        when {
            work == null && failure == null -> Box(Modifier.fillMaxSize().padding(padding), Alignment.Center) { CircularProgressIndicator() }
            work == null -> EmptyState(DesktopMark.PullRequest, "Couldn't list the work", "$failure Trying again.", Modifier.padding(padding).clearOfSides())
            else -> {
                val states = remember(agents) { agents?.let { states(it) }.orEmpty() }
                val branches by vm.showsBranches.collectAsStateWithLifecycle()
                WorkList(work, failure, branches, vm::showBranches, states, selected, onOpenWork, padding)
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
    work: Work,
    /** Why [work] may be out of date. */
    failure: String?,
    branches: Boolean,
    onShowBranches: (Boolean) -> Unit,
    states: Map<String, RowState>,
    selected: String?,
    onOpen: (String) -> Unit,
    padding: PaddingValues,
) {
    val now = rememberNow()
    var project by rememberSaveable { mutableStateOf<String?>(null) }
    var older by rememberSaveable { mutableStateOf(false) }
    val names = remember(work.projects) { work.projects.associate { it.id to it.name } }
    // Only projects with something in progress are worth telling apart.
    val (withPullRequest, without) = remember(work) { work.items.partition { it.pullRequest != null } }
    val ofKind = if (branches) without else withPullRequest
    val busy = remember(work, ofKind) { work.projects.filter { project -> ofKind.any { it.project == project.id } } }
    val only = project?.takeIf { chosen -> busy.size > 1 && busy.any { it.id == chosen } }
    val shown = remember(ofKind, only) { if (only == null) ofKind else ofKind.filter { it.project == only } }
    val (stale, fresh) = remember(shown) { shown.partition { it.stale } }
    fun stateOf(item: WorkItem) = item.sessions.mapNotNull(states::get).minOrNull()
    val steps = remember(fresh) { byNextStep(fresh) }
    // Each problem once, with whose it is unless it is every project's.
    val problems = remember(work, only) {
        val asked = work.projects.filter { only == null || it.id == only }
        asked.filter { it.problem != null }.groupBy { it.problem.orEmpty() }.map { (problem, having) ->
            problem to having.takeIf { it.size < asked.size || only != null }?.joinToString { it.name }
        }
    }
    val reading = remember(work, only) { work.projects.filter { it.reading && (only == null || it.id == only) } }
    if (work.items.isEmpty() && problems.isEmpty() && failure == null) {
        if (reading.isNotEmpty()) {
            Column(Modifier.fillMaxSize().padding(padding).clearOfSides(), Arrangement.spacedBy(16.dp, Alignment.CenterVertically), Alignment.CenterHorizontally) {
                CircularProgressIndicator()
                Text("Looking for branches and pull requests", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            return
        }
        EmptyState(
            DesktopMark.PullRequest,
            "Nothing in progress",
            "Open pull requests, and branches with changes of their own, show here once your agents make some.",
            Modifier.padding(padding).clearOfSides(),
        )
        return
    }
    fun LazyListScope.rows(items: List<WorkItem>) = items(items, key = { it.id }, contentType = { "work" }) { item ->
        WorkRow(
            item,
            // Said only where the list mixes projects.
            projectName = names[item.project].takeIf { only == null && busy.size > 1 },
            state = stateOf(item),
            selected = selected == item.id,
            now = now,
            onOpen = onOpen,
            modifier = Modifier.animateItem(),
        )
    }
    Column(Modifier.padding(top = padding.calculateTopPadding())) {
        SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 4.dp)) {
            listOf("Pull requests" to withPullRequest.size, "Branches" to without.size).forEachIndexed { index, (kind, count) ->
                SegmentedButton(
                    selected = branches == (index == 1),
                    onClick = { onShowBranches(index == 1) },
                    shape = SegmentedButtonDefaults.itemShape(index, 2),
                    icon = {},
                    label = { Text("$kind $count", maxLines = 1, overflow = TextOverflow.Ellipsis) },
                )
            }
        }
        if (busy.size > 1) {
            LazyRow(
                Modifier.fillMaxWidth().clearOfSides(),
                contentPadding = PaddingValues(horizontal = 16.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                item(key = "all") { FilterChip(only == null, onClick = { project = null }, label = { Text("All") }) }
                items(busy, key = { it.id }) { listed ->
                    FilterChip(only == listed.id, onClick = { project = listed.id.takeIf { only != it } }, label = { Text(listed.name) })
                }
            }
        }
        LazyColumn(
            contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + 16.dp),
            modifier = Modifier.fillMaxSize(),
        ) {
            failure?.let { item(key = "failure", contentType = "problem") { Notice("This list may be out of date. $it") } }
            items(problems, key = { "problem/${it.first}" }, contentType = { "problem" }) { (problem, names) ->
                Notice(if (names == null) problem else "$names: $problem")
            }
            if (reading.isNotEmpty()) {
                item(key = "reading", contentType = "reading") {
                    Row(Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                        Spacer(Modifier.width(12.dp))
                        Text(
                            "Still reading ${reading.singleOrNull()?.name ?: "${reading.size} projects"}",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            if (shown.isEmpty() && reading.isEmpty()) {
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
    projectName: String?,
    /** The most pressing state of the agents on it. */
    state: RowState?,
    selected: Boolean,
    now: Long,
    onOpen: (String) -> Unit,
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
            item.summary,
            facts.joinToString(", ") { it.spoken },
            spokenAge(item.touchedAt, now)?.let { "last changed $it" },
        ).joinToString(". ")
    }
    Row(
        modifier
            .fillMaxWidth()
            .then(returnFocusTo(item.id))
            .clickable(onClickLabel = "Read") { onOpen(item.id) }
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
            item.summary?.let {
                Text(it, style = MaterialTheme.typography.bodyMedium, color = colors.onSurfaceVariant, maxLines = 2, overflow = TextOverflow.Ellipsis)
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
 * waits for, [project], and how much it changes.
 */
internal fun workFacts(item: WorkItem, project: String?): List<WorkFact> = buildList {
    val pullRequest = item.pullRequest
    if (pullRequest != null) addAll(pullRequestFacts(pullRequest, item.nextStep?.group == NextStepGroup.ReadyToMerge))
    project?.takeIf { it.isNotBlank() }?.let { add(WorkFact(it)) }
    item.size?.let { size ->
        lineCounts(size)?.let { add(WorkFact(it, spoken = "${size.addedLines} lines added, ${size.removedLines} removed")) }
        if (size.files > 0) add(WorkFact(count(size.files, "file")))
    }
    if (item.uncommitted > 0) add(WorkFact("${item.uncommitted} not committed", spoken = "${count(item.uncommitted.toLong(), "file")} not committed"))
    if (item.unpushed) add(WorkFact("Not all pushed"))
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
