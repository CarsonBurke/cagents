package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SheetValue
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.client.WorkSteps
import dev.cagents.mobile.client.steps
import dev.cagents.mobile.protocol.BranchPush
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.CommitOffer
import dev.cagents.mobile.protocol.FirstStaged
import dev.cagents.mobile.protocol.PullRequestOffer
import dev.cagents.mobile.protocol.WorkNext

/** What the person has typed for a commit. */
internal data class CommitDraft(val message: TextFieldValue = TextFieldValue(), val stagedOnly: Boolean = false)

/** A pull request as the person has it so far. */
internal data class PullRequestDraft(val title: String, val body: String, val notReady: Boolean = false)

/** What a button that takes a step says: how much it takes, when that is known. */
internal fun stepLabel(step: WorkStep, next: WorkNext): String = when (step) {
    WorkStep.Commit -> "Commit ${count(next.commit?.everyFile ?: 0, "file")}"
    WorkStep.Push -> {
        val commits = next.push?.everyCommit ?: 0L
        if (commits > 0) "Push ${count(commits, "commit")}" else "Push"
    }
    WorkStep.OpenPullRequest -> "Open pull request"
}

/** How many commits it pushes, without merges, when that is known. */
private val BranchPush.everyCommit: Long?
    get() = (if (moreCommits) earlierCommits else 0)?.let { commits.size.toLong() + it }

/** What a push takes that its list of commits doesn't show, and why; null when that is all of it. */
internal fun unlistedCommits(offer: BranchPush): String? {
    val earlier = offer.earlierCommits
    return when {
        offer.commits.isEmpty() && offer.moreCommits -> "Every commit the branch has goes with it."
        offer.commits.isEmpty() -> "Only merges, with nothing else of their own."
        !offer.moreCommits -> null
        // Nothing says what the remote has, or they are too many to count.
        earlier == null -> "Any earlier commits ${offer.remote} doesn’t have go with it too."
        earlier == 1 -> "1 earlier commit ${offer.remote} doesn’t have goes with it."
        else -> "$earlier earlier commits ${offer.remote} doesn’t have go with it."
    }
}

private val CommitOffer.everyFile: Long get() = files.size.toLong() + moreFiles

private val FirstStaged.everyFile: Long get() = files.size.toLong() + moreFiles

/** Whether the bar offers to merge, and whether that is what comes next for the pull request. */
internal enum class MergeButton { None, Offered, Next }

/**
 * The next step with a branch, in reach of a thumb, and beside it one that can
 * be taken as well; and merging its pull request, which stands out only once
 * it is what comes next. Each opens a sheet that shows it first.
 */
@Composable
internal fun StepBar(next: WorkNext?, merge: MergeButton, mergeUnderWay: Boolean, enabled: Boolean, onMerge: () -> Unit, onOpen: (WorkStep) -> Unit) {
    Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
        Row(
            Modifier
                .fillMaxWidth()
                .windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom))
                .clearOfSides()
                .padding(horizontal = 16.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            val steps = next?.steps.orEmpty()
            if (merge != MergeButton.None) {
                val alone = steps.isEmpty()
                val size = (if (alone) Modifier.weight(1f) else Modifier).heightIn(min = 48.dp)
                val label = @Composable { Text(if (mergeUnderWay) "Merging…" else "Merge…", maxLines = 1) }
                when {
                    !alone -> TextButton(onMerge, size, enabled) { label() }
                    merge == MergeButton.Next -> Button(onMerge, size, enabled) { label() }
                    else -> FilledTonalButton(onMerge, size, enabled) { label() }
                }
            }
            if (next != null) {
                steps.asReversed().forEach { step ->
                    val label = @Composable { Text(stepLabel(step, next), maxLines = 1, overflow = TextOverflow.Ellipsis) }
                    val size = Modifier.weight(1f).heightIn(min = 48.dp)
                    if (step == steps.first()) Button({ onOpen(step) }, size, enabled) { label() } else TextButton({ onOpen(step) }, size, enabled) { label() }
                }
            }
        }
    }
}

/**
 * The open step's sheet: all it will do, then the button that does it. It
 * shows the work as it was when it was opened, so that nothing changes under
 * a finger; the computer refuses a step that is out of date, and the sheet
 * then shows the work as it is.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun StepSheet(item: String, model: WorkItemModel, steps: WorkSteps, working: Boolean, live: Boolean) {
    val step = model.open ?: return
    var shown by remember(step, model.tries) { mutableStateOf(steps.next) }
    // Lost with an answer, it is shown once the computer is back.
    LaunchedEffect(steps.next, shown) { if (shown == null) shown = steps.next }
    val busy = steps.taking != null
    val latestBusy by rememberUpdatedState(busy)
    // While it is under way the sheet stays, to say how it went.
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true, confirmValueChange = { it != SheetValue.Hidden || !latestBusy })
    ModalBottomSheet(
        onDismissRequest = { if (!latestBusy) model.open = null },
        sheetState = sheet,
        contentWindowInsets = { WindowInsets.safeDrawing.only(WindowInsetsSides.Top) },
    ) {
        Column(
            Modifier
                .keepSheetInView(sheet)
                .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
                .clearOfSidesCentred(BottomSheetDefaults.SheetMaxWidth)
                .padding(bottom = 16.dp),
        ) {
            val next = shown
            val commit = next?.commit
            val push = next?.push
            val pullRequest = next?.pullRequest
            val failed = steps.problem?.takeIf { !busy && it.step == step }
            val problem = failed?.let {
                when {
                    !it.lost -> it.text
                    next == null -> "${it.text} You will see here once the computer answers."
                    else -> "${it.text} This is the work as it is now."
                }
            }
            when {
                step == WorkStep.Commit && commit != null -> CommitSheet(commit, model.commitDraft, { model.commitDraft = it }, working, busy, live, problem) { message, staged ->
                    model.take(step, Call.CommitWork(item, commit.seen, message, staged))
                }
                step == WorkStep.Push && push != null -> PushSheet(push, stepLabel(step, next), busy, live, problem) {
                    model.take(step, Call.PushWork(item, push.seen))
                }
                step == WorkStep.OpenPullRequest && pullRequest != null -> PullRequestSheet(
                    pullRequest,
                    model.pullRequestDraft ?: PullRequestDraft(pullRequest.title, pullRequest.body),
                    { model.pullRequestDraft = it },
                    busy, live, problem,
                ) { title, body, draft ->
                    model.take(step, Call.OpenPullRequest(item, pullRequest.seen, title, body, draft))
                }
                else -> {
                    problem?.let { SheetProblem(it) }
                    Spacer(Modifier.padding(top = 12.dp))
                    SheetNote(
                        when {
                            next == null -> "Looking at the work again once the computer answers."
                            next.blocked != null -> next.blocked.orEmpty()
                            step == WorkStep.Commit -> "There is nothing left to commit."
                            step == WorkStep.Push -> "There is nothing left to push."
                            else -> "There is no pull request left to open."
                        },
                    )
                    GoOnButton("Close", "", busy = false, enabled = true) { model.open = null }
                }
            }
        }
    }
}

@Composable
internal fun Heading(text: String) =
    Text(text, style = MaterialTheme.typography.titleLarge, modifier = Modifier.padding(horizontal = 16.dp).semantics { heading() })

@Composable
private fun ColumnScope.CommitSheet(
    offer: CommitOffer,
    draft: CommitDraft,
    onDraft: (CommitDraft) -> Unit,
    /** An agent is at work in the checkout. */
    working: Boolean,
    busy: Boolean,
    live: Boolean,
    problem: String?,
    onCommit: (message: String, stagedOnly: Boolean) -> Unit,
) {
    val message = draft.message
    val latest by rememberUpdatedState(draft)
    val write: (TextFieldValue) -> Unit = { onDraft(latest.copy(message = it)) }
    val alone = offer.stagedAlone
    val staged = alone?.takeIf { draft.stagedOnly }
    val dictating = rememberDictating(Unit, { latest.message }, write)
    Heading("Commit to ${offer.branch}")
    if (working) {
        Text(
            "An agent is still working here. It may not be done with these files.",
            style = MaterialTheme.typography.bodyMedium,
            color = LocalStatusColors.current.attention,
            modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
        )
    }
    if (alone != null) {
        SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)) {
            listOf("Everything ${offer.everyFile}", "Only staged ${alone.everyFile}").forEachIndexed { index, label ->
                SegmentedButton(
                    selected = (staged != null) == (index == 1),
                    onClick = { onDraft(draft.copy(stagedOnly = index == 1)) },
                    shape = SegmentedButtonDefaults.itemShape(index, 2),
                    enabled = !busy,
                    icon = {},
                    label = { Text(label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                )
            }
        }
    }
    LazyColumn(Modifier.weight(1f, fill = false)) {
        items(staged?.files ?: offer.files, key = { it.path }) { FileRow(it, onOpen = null) }
        val more = staged?.moreFiles ?: offer.moreFiles
        if (more > 0) item { SheetNote("And ${count(more.toLong(), "more file")}, too many to list.") }
    }
    problem?.let { SheetProblem(it) }
    DictationStatus(dictating)
    MessageField(
        value = message,
        onValueChange = write,
        placeholder = "What does it change?",
        dictating = dictating,
        enabled = !busy,
        keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp).padding(top = 8.dp),
    )
    val files = staged?.everyFile ?: offer.everyFile
    GoOnButton("Commit ${count(files, "file")}", "Committing…", busy, enabled = live && message.text.isNotBlank()) {
        dictating.stop()
        onCommit(message.text.trim(), staged != null)
    }
}

@Composable
private fun ColumnScope.PushSheet(offer: BranchPush, label: String, busy: Boolean, live: Boolean, problem: String?, onPush: () -> Unit) {
    Heading("Push ${offer.branch}")
    Fact("To", offer.address.ifBlank { offer.remote })
    Fact("Branch", if (offer.creates) "${offer.remoteBranch}, new there" else offer.remoteBranch)
    LazyColumn(Modifier.weight(1f, fill = false).padding(top = 8.dp)) {
        items(offer.commits, key = { it.id }) { commit ->
            ListItem(
                headlineContent = { Text(commit.subject, maxLines = 2, overflow = TextOverflow.Ellipsis) },
                supportingContent = { Text(listOf(commit.author, commit.id.take(8)).filter { it.isNotBlank() }.joinToString(" · ")) },
                colors = ListItemDefaults.colors(containerColor = Color.Transparent),
            )
        }
        unlistedCommits(offer)?.let { item { SheetNote(it) } }
    }
    problem?.let { SheetProblem(it) }
    GoOnButton(label, "Pushing…", busy, enabled = live, onClick = onPush)
}

@Composable
private fun ColumnScope.PullRequestSheet(
    offer: PullRequestOffer,
    draft: PullRequestDraft,
    onDraft: (PullRequestDraft) -> Unit,
    busy: Boolean,
    live: Boolean,
    problem: String?,
    onOpen: (title: String, body: String, draft: Boolean) -> Unit,
) {
    Heading("Open a pull request")
    Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
        Fact("In", offer.repository.removePrefix("github.com/"))
        Fact("Merges", "${offer.head} into ${offer.base}")
        val sentences = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences)
        val field = Modifier.fillMaxWidth().padding(horizontal = 16.dp).padding(top = 8.dp)
        OutlinedTextField(draft.title, { onDraft(draft.copy(title = it.replace('\n', ' '))) }, field, enabled = !busy, label = { Text("Title") }, keyboardOptions = sentences, maxLines = 3)
        OutlinedTextField(draft.body, { onDraft(draft.copy(body = it)) }, field, enabled = !busy, label = { Text("Description") }, keyboardOptions = sentences, minLines = 3, maxLines = 10)
        ListItem(
            headlineContent = { Text("Draft") },
            supportingContent = { Text("Not ready for review yet") },
            trailingContent = { Switch(checked = draft.notReady, onCheckedChange = null, enabled = !busy) },
            colors = ListItemDefaults.colors(containerColor = Color.Transparent),
            modifier = Modifier.toggleable(draft.notReady, enabled = !busy, role = Role.Switch) { onDraft(draft.copy(notReady = it)) },
        )
    }
    problem?.let { SheetProblem(it) }
    GoOnButton("Open pull request", "Opening…", busy, enabled = live && draft.title.isNotBlank()) { onOpen(draft.title.trim(), draft.body, draft.notReady) }
}

/** One thing a step does, by what it is called. */
@Composable
private fun Fact(name: String, value: String) {
    Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 2.dp).semantics(mergeDescendants = true) {}, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(name, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, style = MaterialTheme.typography.bodyMedium)
    }
}
