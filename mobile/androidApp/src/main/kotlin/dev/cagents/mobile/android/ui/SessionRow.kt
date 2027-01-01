package dev.cagents.mobile.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.atWork
import dev.cagents.mobile.client.inBackground
import dev.cagents.mobile.client.limitHeadline
import dev.cagents.mobile.client.problemText
import dev.cagents.mobile.client.standingText
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface

internal val Session.waiting: Boolean get() = activity == Activity.Waiting && !exited

/**
 * A session's row: its state's mark, its name, and beneath it only what the
 * mark doesn't say: what it asks while waiting, else a problem it reports.
 * The rest (its state in words, provider, a terminal's) is in its
 * description.
 */
@Composable
internal fun SessionRow(
    session: Session,
    groupWorktree: String?,
    /** The channel it opens in, if any. */
    channel: String?,
    selected: Boolean,
    now: Long,
    onOpen: (String) -> Unit,
    showProvider: Boolean = false,
) {
    val status = LocalStatusColors.current
    val terminal = session.surface == SessionSurface.Terminal
    val openable = opensOnPhone(session)
    val waiting = session.waiting
    val name = sessionName(session)
    val context = LocalContext.current
    val ahead = LocalClockAhead.current
    val clock = remember(context, now, ahead) { localClock(context, now + ahead) }
    val problem = remember(session, clock) { problemText(session, clock) }
    val failure = problem?.takeIf { !waiting && !session.atWork }
    val provider = name.besideIt(session.providerLabel)
    val detail = listOfNotNull(
        when {
            waiting -> askText(session)
            failure != null -> failure
            session.exited -> null
            session.standing == AgentStanding.Limited -> limitHeadline(session, clock) ?: stateText(session)
            else -> standingText(session.standing, session.background)
        },
        provider?.takeIf { showProvider },
    ).joinToString(" · ").ifBlank { null }
    val spoken = listOfNotNull(
        name.text,
        // A limit says so itself, and until when.
        stateText(session).takeUnless { session.standing == AgentStanding.Limited && failure != null },
        (session.request?.summary ?: session.savedRequest)?.takeIf { waiting && it.isNotBlank() },
        provider,
        if (terminal) "in a terminal" else null,
        "open it on the computer".takeIf { !openable },
        spokenAge(session.activeAt, now)?.let { "active $it" },
        // Read even while the row shows what it asks instead.
        problem?.let { if (session.limit != null) it else "problem: $it" },
    )
    // A session working elsewhere than its channel says where.
    val worktree = when (val own = session.worktree) {
        null -> if (groupWorktree != null && session.projectId != null) "main checkout" else null
        groupWorktree -> null
        else -> own
    }

    Row(
        Modifier
            .fillMaxWidth()
            .then(returnFocusTo(session.id))
            .then(if (openable) Modifier.clickable(onClickLabel = openLabel(channel)) { onOpen(session.id) } else Modifier)
            // One description for the row, title first: a merged child's own
            // description would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = (listOf(spoken.first()) + listOfNotNull(worktree?.let { "worktree $it" }) + spoken.drop(1)).joinToString(", ")
                this.selected = selected
            }
            .background(if (selected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface)
            .heightIn(min = 48.dp)
            .clearOfSides()
            .padding(start = 16.dp, end = 16.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        StateMark(session)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    name.text,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodyLarge,
                    color = when {
                        session.exited -> MaterialTheme.colorScheme.onSurfaceVariant
                        openable || waiting -> MaterialTheme.colorScheme.onSurface
                        else -> MaterialTheme.colorScheme.onSurfaceVariant
                    },
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
            detail?.let {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    if (failure != null && session.standing != AgentStanding.Limited) {
                        Icon(
                            when {
                                session.limit?.goesOn == true -> DesktopMark.UsageWait
                                session.limit != null -> DesktopMark.UsageLimit
                                else -> Icons.Outlined.ErrorOutline
                            },
                            null,
                            Modifier.size(14.dp),
                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Spacer(Modifier.width(4.dp))
                    }
                    Text(
                        it,
                        style = MaterialTheme.typography.bodyMedium,
                        color = if (waiting) status.attention else MaterialTheme.colorScheme.onSurfaceVariant,
                        fontWeight = if (waiting) FontWeight.Medium else null,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
        Spacer(Modifier.width(8.dp))
        if (terminal) {
            Icon(Icons.Outlined.Terminal, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.width(6.dp))
        }
        relativeAge(session.activeAt, now)?.let {
            Text(it, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

/**
 * A session's state by shape as well as colour: what a waiting session asks
 * by its kind's mark, a ring while it works, an hourglass while only what it
 * left running goes on, a dot when idle, an empty ring once it has exited.
 */
@Composable
private fun StateMark(session: Session) {
    val status = LocalStatusColors.current
    Box(Modifier.size(24.dp), contentAlignment = Alignment.Center) {
        when {
            session.waiting -> Icon(askIcon(AttentionInbox.askOf(session)), null, Modifier.size(18.dp), tint = status.attention)
            session.exited -> Box(Modifier.size(10.dp).border(1.5.dp, MaterialTheme.colorScheme.outline, CircleShape))
            inBackground(session.activity, session.standing, session.background) ->
                Icon(DesktopMark.Background, null, Modifier.size(18.dp), tint = status.working)
            session.standing == AgentStanding.Limited && session.limit?.goesOn == true ->
                Icon(DesktopMark.UsageWait, null, Modifier.size(18.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            session.standing == AgentStanding.Limited ->
                Icon(DesktopMark.UsageLimit, null, Modifier.size(18.dp), tint = status.attention)
            else -> ActivityMark(session.activity, exited = false)
        }
    }
}
