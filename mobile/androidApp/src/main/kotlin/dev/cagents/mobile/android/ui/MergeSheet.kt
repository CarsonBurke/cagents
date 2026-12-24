package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.MergeQuestion
import dev.cagents.mobile.client.MergeQuestion.Doing
import dev.cagents.mobile.protocol.MergeOffer
import kotlinx.coroutines.delay
import kotlin.time.Duration.Companion.milliseconds

/** How long a merge that can be confirmed is on screen before it can be. */
private val BEFORE_MERGING = 700.milliseconds

/** What [question] asks about pull request [number], or why there is nothing to ask. */
internal fun mergeHeading(question: MergeQuestion, number: Long, gone: Boolean = false): String {
    val offer = question.offer
    return when {
        offer?.merged == true -> "#$number is merged"
        // Off the list the computer has nothing more to say of it.
        question.lost && gone && question.doing == Doing.Unanswered -> "#$number is no longer open"
        question.lost && (question.doing == Doing.Unanswered || offer == null) -> "#$number may have merged"
        question.doing == Doing.Unanswered || offer?.held != null -> "#$number can't be merged now"
        offer == null -> "Merge #$number?"
        else -> "${offer.verb} into ${offer.base}?"
    }
}

/** What a message says of a merge that came to nothing, or may have, with its sheet closed. */
internal fun mergeUnseen(question: MergeQuestion): String {
    val number = question.offer?.number ?: 0
    return when {
        question.offer?.merged == true -> "#$number is merged."
        question.lost -> "#$number may have merged: the answer was lost."
        else -> listOfNotNull("#$number wasn't merged.", question.problem).joinToString(" ")
    }
}

/**
 * Asks before a pull request is merged, as the desktop does: which commit goes
 * where, what stands against that, and what the commit will say. The computer
 * merges what was confirmed here and nothing else. Closed while it merges, it
 * leaves the merge going.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun MergeSheet(merge: PullRequestMerge, question: MergeQuestion, number: Long, gone: Boolean, unpushed: Boolean, live: Boolean) {
    val busy = question.doing == Doing.Merging
    // The button comes where another was, so a second tap on that one mustn't merge what nobody has read.
    var seen by remember(question.doing == Doing.Waiting) { mutableStateOf(false) }
    LaunchedEffect(question.doing == Doing.Waiting) {
        if (question.doing == Doing.Waiting) {
            delay(BEFORE_MERGING)
            seen = true
        }
    }
    // Back after a lost answer, whether it merged is known again.
    LaunchedEffect(live) { if (live && question.doing == Doing.Unanswered) merge.askAgain() }
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    DisposableEffect(sheet.targetValue) {
        merge.seen = sheet.targetValue != SheetValue.Hidden
        onDispose { merge.seen = false }
    }
    ModalBottomSheet(
        onDismissRequest = { merge.open = false },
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
            val offer = question.offer
            Heading(mergeHeading(question, number, gone))
            offer?.let { Subject(it) }
            if (unpushed && offer?.merged != true) SheetNote("The computer has commits this pull request lacks. They won't be merged.")
            // Why a merge failed says more than why asking after it did.
            (question.problem ?: question.unasked)?.let { SheetProblem(it) }
            Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
                when {
                    offer == null -> if (question.doing == Doing.Asking) {
                        SheetNote("Asking GitHub…")
                        LinearProgressIndicator(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp))
                    }
                    offer.held != null -> {
                        Text(offer.held.orEmpty(), style = MaterialTheme.typography.bodyLarge, modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp))
                        // What was typed isn't lost to a merge that has to wait.
                        if (question.edited && !offer.merged) MergeMessage(question, merge::edit)
                    }
                    else -> {
                        // Before the message, so that none of it is out of sight below.
                        if (offer.against.isNotEmpty()) Against(offer.against, question.anyway, enabled = question.doing == Doing.Waiting) { merge.edit { copy(anyway = it) } }
                        if (offer.message != null) {
                            MergeMessage(question, merge::edit)
                        } else {
                            Spacer(Modifier.padding(top = 8.dp))
                            SheetNote("Its commits go in as they are and keep their messages.")
                        }
                    }
                }
            }
            when {
                question.mergeable -> GoOnButton(
                    label = if (question.doing == Doing.Asking) "Checking…" else offer?.verb.orEmpty(),
                    busyLabel = "Merging…",
                    busy = busy,
                    enabled = live && seen && question.confirmed("") != null,
                    onClick = merge::confirm,
                )
                question.mayAskAgain || offer != null && question.doing == Doing.Asking ->
                    GoOnButton(if (question.lost) "Check again" else "Try again", "Checking…", busy = question.doing == Doing.Asking, enabled = live, onClick = merge::askAgain)
                question.doing != Doing.Asking -> GoOnButton("Close", "", busy = false, enabled = true) { merge.open = false }
            }
        }
    }
}

/** The pull request, and the one commit of it that this is about. */
@Composable
private fun Subject(offer: MergeOffer) = Column(Modifier.padding(horizontal = 16.dp).padding(top = 4.dp).semantics(mergeDescendants = true) {}) {
    Text("${offer.title} #${offer.number}", style = MaterialTheme.typography.bodyLarge)
    Text(
        "${offer.repository} · ${offer.head} at ${offer.commit.take(COMMIT_SHOWN)}",
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

/** What stands against it, and the choice to merge all the same. */
@Composable
private fun Against(against: List<String>, anyway: Boolean, enabled: Boolean, onAnyway: (Boolean) -> Unit) {
    val color = LocalStatusColors.current.attention
    Column(Modifier.padding(top = 8.dp).semantics { liveRegion = LiveRegionMode.Polite }) {
        for (line in against) {
            Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 4.dp)) {
                Icon(Icons.Outlined.ErrorOutline, null, Modifier.size(20.dp), tint = color)
                Spacer(Modifier.width(12.dp))
                Text(line, style = MaterialTheme.typography.bodyMedium, color = color, modifier = Modifier.weight(1f))
            }
        }
    }
    Row(
        Modifier
            .fillMaxWidth()
            .toggleable(anyway, enabled = enabled, role = Role.Checkbox, onValueChange = onAnyway)
            .heightIn(min = 48.dp)
            .padding(horizontal = 16.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(anyway, onCheckedChange = null, enabled = enabled, modifier = Modifier.size(20.dp))
        Spacer(Modifier.width(12.dp))
        Text("Merge anyway", style = MaterialTheme.typography.bodyLarge)
    }
}

/** What the commit it makes will say, to edit. */
@Composable
private fun ColumnScope.MergeMessage(question: MergeQuestion, edit: (MergeQuestion.() -> MergeQuestion) -> Unit) {
    val enabled = question.editable
    val sentences = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences)
    val field = Modifier.fillMaxWidth().padding(horizontal = 16.dp).padding(top = 8.dp)
    OutlinedTextField(
        question.title,
        { title -> edit { copy(title = title.replace('\n', ' '), edited = true) } },
        field, enabled = enabled, label = { Text("Commit title") }, keyboardOptions = sentences, maxLines = 3,
    )
    OutlinedTextField(
        question.body,
        { body -> edit { copy(body = body, edited = true) } },
        field, enabled = enabled, label = { Text("Commit description") }, keyboardOptions = sentences, minLines = 2, maxLines = 8,
    )
    if (question.leftOut.isNotEmpty()) {
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp, top = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f).semantics(mergeDescendants = true) {}) {
                val lines = question.leftOut.size
                Text(if (lines == 1) "Left out a line crediting an AI" else "Left out $lines lines crediting an AI", style = MaterialTheme.typography.bodyMedium)
                Text(question.leftOut.joinToString("\n"), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            TextButton(onClick = { edit { withPutBack() } }, enabled = enabled) { Text("Put back") }
        }
    }
}

/** How much of a commit's name is shown, as on the computer. */
private const val COMMIT_SHOWN = 12
