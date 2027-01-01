package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.ArrowDropDown
import androidx.compose.material.icons.outlined.ChecklistRtl
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.atWork
import dev.cagents.mobile.client.inBackground
import dev.cagents.mobile.client.standingText
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.PlanStep
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Subagent
import dev.cagents.mobile.protocol.ToolStatus

/**
 * What the bar says of the session showing: its name once, and beneath it,
 * in one line, what it is doing, its subagents, its model and, when its
 * provider has no mark to lead the name, the provider. The line keeps to the
 * parts that fit and counts the rest, which a tap on the name shows.
 */
@Immutable
internal data class SessionHeading(
    val title: String,
    val provider: String?,
    /** The provider's name, which its mark says to the eye and this to TalkBack. */
    val providerName: String? = null,
    val activity: Activity,
    val exited: Boolean,
    /** It waits for the person's permission, which the desktop marks with its shield. */
    val asksPermission: Boolean,
    /** What the status line says, the most telling first: what doesn't fit is left out from the end. */
    val status: List<String>,
    /** Where it works, when that isn't where its channel does. */
    val worktree: String? = null,
    /** Its last turn failed and the person hasn't dismissed that, which the desktop marks with its error. */
    val failed: Boolean = false,
    /** A usage limit stopped it and it won't go on by itself. */
    val limited: Boolean = false,
    /** A usage limit stopped it, and it goes on by itself once there is usage again. */
    val usageWait: Boolean = false,
    /** It does nothing itself while something it left running goes on. */
    val background: Boolean = false,
) {
    companion object {
        /**
         * A conversation's heading from what its watch says, which knows more
         * than the list. [limit] is what stopped it when a usage limit did, as
         * [limitHeadline][dev.cagents.mobile.client.limitHeadline] says it.
         * [listed] is what the list says of it, which knows what the
         * conversation doesn't show.
         */
        fun of(
            view: ConversationView,
            state: ConversationState,
            worktree: String?,
            failed: Boolean = false,
            limit: String? = null,
            catalog: Catalog = Catalog(),
            listed: AgentStanding? = null,
            usageWait: Boolean = view.limit?.goesOn == true,
        ): SessionHeading {
            val provider = view.provider
            // What the conversation asks itself comes first.
            val saved = view.savedRequest?.takeIf { !state.exited && state.activity != Activity.Waiting }
            val stopped = state.activity == Activity.Idle && !state.exited && saved == null
            // Only its subagents go on.
            val limited = limit != null && saved == null && (stopped || listed == AgentStanding.Limited && state.activity == Activity.Working && !state.exited)
            // What it last said may be over.
            val lost = saved == null && listed == AgentStanding.NotConnected && !state.exited && state.activity != Activity.Waiting
            val said = when {
                state.exited || state.activity == Activity.Waiting -> null
                saved != null -> saved
                lost -> standingText(listed, null)
                limited -> limit
                stopped && failed -> wentWrong(listed)
                state.busy && listed == AgentStanding.Stopping -> standingText(listed, null)
                state.standing == AgentStanding.Failed && !stopped -> null
                else -> standingText(state.standing, state.background)
            }
            return SessionHeading(
                title = state.title ?: view.listedName?.text ?: "Chat",
                provider = provider,
                providerName = view.providerLabel ?: provider,
                activity = if (saved != null) Activity.Waiting else if (lost) Activity.Unknown else state.activity,
                exited = state.exited,
                asksPermission = saved != null || asksPermission(state.exited, state.requests),
                status = headingStatus(
                    said ?: conversationStatus(state.activity, state.exited, state.requests),
                    state.subagents,
                    // The message box says it wherever a message can go.
                    chatModelLabel(catalog, state).takeIf { state.model != null && (state.exited || state.readOnly != null) },
                    view.providerBeside(state.title).takeUnless { hasProviderMark(provider) },
                ),
                worktree = worktree,
                failed = stopped && (failed || state.standing == AgentStanding.Failed) && !limited && !lost,
                limited = limited && !lost && !usageWait,
                usageWait = limited && !lost && usageWait,
                background = !state.exited && !lost && saved == null && inBackground(state.activity, state.standing, state.background),
            )
        }

        /** A session's heading from the list alone, as for a terminal, or a conversation still loading. */
        fun of(
            session: Session,
            worktree: String?,
            kind: String? = null,
            failed: Boolean = false,
            limit: String? = null,
            usageWait: Boolean = session.limit?.goesOn == true,
        ): SessionHeading {
            val name = sessionName(session)
            val stopped = !session.atWork
            val said = (limit ?: wentWrong(session.standing).takeIf { failed }).takeIf { stopped && !session.exited }
            val hasLimit = stopped && limit != null
            return SessionHeading(
                title = name.text,
                provider = session.provider,
                providerName = session.providerLabel ?: session.provider,
                activity = session.activity,
                exited = session.exited,
                asksPermission = false,
                status = listOfNotNull(
                    said ?: session.savedRequest?.takeUnless { session.exited } ?: stateText(session),
                    name.besideIt(session.providerLabel).takeUnless { hasProviderMark(session.provider) },
                    kind,
                ),
                worktree = worktree,
                failed = stopped && failed,
                limited = hasLimit && !usageWait,
                usageWait = hasLimit && usageWait,
                background = !session.exited && session.activity != Activity.Waiting && inBackground(session.activity, session.standing, session.background),
            )
        }

        /** How it went wrong, as the computer says it. */
        private fun wentWrong(standing: AgentStanding?): String = when (standing) {
            AgentStanding.Crashed, AgentStanding.CutOff -> standingText(standing, null)
            else -> null
        } ?: "Failed"
    }
}

/**
 * The parts of a heading's status line, in the desktop's words: what it is doing, then
 * its subagents, "3 subagents working · 1 waiting", then its [model], and
 * the [provider] when the name has no mark to say it.
 */
internal fun headingStatus(status: String, subagents: List<Subagent>, model: String?, provider: String?): List<String> =
    listOfNotNull(status, subagentsLabel(subagents), model?.takeIf { it.isNotBlank() }, provider?.takeIf { it.isNotBlank() })

/**
 * How many of a status line's [parts] show in [room], whole, with the count
 * of those left out after them; [width] measures a line. The first always
 * does, as what the session is doing matters most, cut short if it must be.
 */
internal fun partsShown(parts: List<String>, room: Int, width: (String) -> Int): Int =
    (parts.size downTo 2).firstOrNull { width(statusLine(parts.take(it))) + (if (it < parts.size) width(leftOut(parts.size - it)) else 0) <= room }
        ?: minOf(parts.size, 1)

private fun statusLine(parts: List<String>): String = parts.joinToString(" · ")

/** Says that [count] more parts follow. */
private fun leftOut(count: Int): String = "  +$count"

/** What a conversation's subagents are doing, as the desktop's status says it; null when none is. */
internal fun subagentsLabel(subagents: List<Subagent>): String? {
    val waiting = subagents.count { it.waiting }
    val working = subagents.count { !it.waiting && it.status == ToolStatus.Running }
    return when {
        working > 0 && waiting > 0 -> "${subagentCount(working)} working · $waiting waiting"
        working > 0 -> "${subagentCount(working)} working"
        waiting > 0 -> "${subagentCount(waiting)} waiting"
        else -> null
    }
}

private fun subagentCount(n: Int) = if (n == 1) "1 subagent" else "$n subagents"

/** The plan's progress as the desktop's card heads it: "2 of 5". */
internal fun planProgress(plan: List<PlanStep>): String = "${plan.count { it.status == PlanStatus.Done }} of ${plan.size}"

/**
 * The other sessions of the channel, behind the bar's title: how many tabs
 * it has, and whether one of the others needs the person, which the title
 * marks so a waiting tab isn't missed without the strip of tabs.
 */
@Immutable
internal data class TabsBadge(val count: Int, val othersNeedYou: Boolean)

/**
 * A session's bar: back, its name, which opens the channel's tabs where
 * there are any, the status line beneath it, and its plan.
 * While the keyboard is up or the window is short, the bar keeps to one
 * line: the status's mark leads the name, and the line's words go.
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
internal fun SessionBar(
    heading: SessionHeading?,
    /** The name while nothing better is known, as while the session is found. */
    fallbackTitle: String,
    onBack: (() -> Unit)?,
    /** Whether what it says is current, which the working mark shows. */
    live: Boolean,
    plan: List<PlanStep> = emptyList(),
    /** Opens what the session changed, when it has a branch or a pull request in progress. */
    onChanges: (() -> Unit)? = null,
    tabs: TabsBadge? = null,
    onTabs: (() -> Unit)? = null,
    short: Boolean = false,
    /** The computer, when there are several, and the channel it is in, named at the end of the status line, where they give way first. */
    place: List<String> = emptyList(),
) {
    val oneLine = short || WindowInsets.isImeVisible
    TopAppBar(
        expandedHeight = if (oneLine) 48.dp else 56.dp,
        navigationIcon = {
            onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
        },
        actions = {
            if (plan.isNotEmpty()) PlanButton(plan)
            onChanges?.let { IconButton(onClick = it) { Icon(DesktopMark.Diff, "Changes", Modifier.size(22.dp)) } }
        },
        title = {
            CompositionLocalProvider(LocalLive provides live) {
                HeadingTitle(heading, fallbackTitle, oneLine, tabs, onTabs, place)
            }
        },
    )
}

@Composable
private fun HeadingTitle(heading: SessionHeading?, fallbackTitle: String, oneLine: Boolean, tabs: TabsBadge?, onTabs: (() -> Unit)?, place: List<String>) {
    val title = heading?.title ?: fallbackTitle
    val parts = heading?.status.orEmpty() + place.filter { it.isNotBlank() && !it.equals(title, ignoreCase = true) }
    // With no tabs to show, the title opens what the line leaves out.
    var cut by remember { mutableStateOf(false) }
    var showingStatus by remember { mutableStateOf(false) }
    val tabsLabel = tabs?.takeIf { it.count > 1 }?.let { "${it.count} tabs" + if (it.othersNeedYou) ", another needs you" else "" }
    Column(
        Modifier
            .then(
                if (onTabs != null) {
                    Modifier.clickable(onClickLabel = listOfNotNull("Show tabs", tabsLabel).joinToString(", "), role = Role.Button, onClick = onTabs)
                } else if (heading != null && (cut || oneLine)) {
                    Modifier.clickable(onClickLabel = "Show status", role = Role.Button) { showingStatus = true }
                } else {
                    Modifier
                },
            )
            .heightIn(min = 40.dp)
            .padding(end = 4.dp),
        verticalArrangement = Arrangement.Center,
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            when {
                heading == null -> Unit
                oneLine -> {
                    StatusMark(heading)
                    Spacer(Modifier.width(6.dp))
                }
                hasProviderMark(heading.provider) -> {
                    ProviderMark(heading.provider, 16.dp, description = heading.providerName)
                    Spacer(Modifier.width(6.dp))
                }
            }
            Text(
                title,
                style = MaterialTheme.typography.titleMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false).semantics { heading() },
            )
            if (onTabs != null) {
                Icon(Icons.Outlined.ArrowDropDown, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            tabs?.takeIf { it.count > 1 }?.let { TabCount(it) }
        }
        if (heading != null && !oneLine) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                StatusMark(heading)
                Spacer(Modifier.width(4.dp))
                StatusParts(parts, Modifier.weight(1f, fill = false)) { cut = it }
                heading.worktree?.let {
                    Spacer(Modifier.width(6.dp))
                    WorktreeChip(it)
                }
            }
        }
        DropdownMenu(expanded = showingStatus, onDismissRequest = { showingStatus = false }) {
            Column(Modifier.widthIn(max = 320.dp).padding(horizontal = 16.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(title, style = MaterialTheme.typography.titleSmall)
                parts.forEach { Text(it, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant) }
                heading?.worktree?.let { WorktreeChip(it) }
            }
        }
    }
}

/** The status on one line: the [parts] that fit, whole, and how many more there are. [onCut] hears whether any of it is left out. */
@Composable
private fun StatusParts(parts: List<String>, modifier: Modifier, onCut: (Boolean) -> Unit) {
    val style = MaterialTheme.typography.labelMedium
    val measurer = rememberTextMeasurer()
    BoxWithConstraints(modifier) {
        val room = constraints.maxWidth
        val shown = remember(parts, room, style, measurer) {
            partsShown(parts, room) { measurer.measure(it, style, softWrap = false, maxLines = 1).size.width }
        }
        // Heard whole: nothing is short of room there.
        Row(Modifier.clearAndSetSemantics { contentDescription = parts.joinToString(", ") }) {
            Text(
                statusLine(parts.take(shown)),
                style = style,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                onTextLayout = { onCut(shown < parts.size || it.hasVisualOverflow) },
                modifier = Modifier.weight(1f, fill = false),
            )
            if (shown < parts.size) {
                Text(leftOut(parts.size - shown), style = style, color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1)
            }
        }
    }
}

@Composable
private fun StatusMark(heading: SessionHeading) {
    if (heading.asksPermission) {
        Icon(DesktopMark.Permission, null, Modifier.size(14.dp), tint = LocalStatusColors.current.attention)
    } else if (heading.failed) {
        Icon(DesktopMark.Error, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.error)
    } else if (heading.limited) {
        Icon(DesktopMark.UsageLimit, null, Modifier.size(14.dp), tint = LocalStatusColors.current.attention)
    } else if (heading.usageWait) {
        Icon(DesktopMark.UsageWait, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
    } else if (heading.background) {
        Icon(DesktopMark.Background, null, Modifier.size(14.dp), tint = LocalStatusColors.current.working)
    } else {
        ActivityMark(heading.activity, heading.exited, Modifier.size(14.dp))
    }
}

/** How many tabs the channel has, as a browser counts its tabs, in the attention colour when another needs the person. */
@Composable
private fun TabCount(tabs: TabsBadge) {
    val attention = LocalStatusColors.current.attention
    Surface(
        shape = RoundedCornerShape(6.dp),
        color = if (tabs.othersNeedYou) attention else MaterialTheme.colorScheme.surfaceContainerHighest,
        contentColor = if (tabs.othersNeedYou) MaterialTheme.colorScheme.surface else MaterialTheme.colorScheme.onSurfaceVariant,
    ) {
        Text(
            tabs.count.toString(),
            style = MaterialTheme.typography.labelSmall,
            modifier = Modifier.widthIn(min = 18.dp).padding(horizontal = 5.dp, vertical = 1.dp),
            maxLines = 1,
        )
    }
}

/** The plan as an action, its progress on the badge; its steps open beneath it. */
@Composable
private fun PlanButton(plan: List<PlanStep>) {
    var open by remember { mutableStateOf(false) }
    val progress = planProgress(plan)
    // The progress beside the mark rather than on a badge, which the bar's edge would cut.
    TextButton(
        onClick = { open = true },
        contentPadding = PaddingValues(horizontal = 8.dp),
        colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.onSurfaceVariant),
        modifier = Modifier.semantics(mergeDescendants = true) { contentDescription = "Plan, $progress done" },
    ) {
        Icon(Icons.Outlined.ChecklistRtl, null, Modifier.size(20.dp))
        Spacer(Modifier.width(4.dp))
        Text(progress.replace(" of ", "/"), style = MaterialTheme.typography.labelMedium, modifier = Modifier.clearAndSetSemantics {})
    }
    DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
        Column(Modifier.widthIn(min = 200.dp, max = 320.dp).padding(horizontal = 16.dp, vertical = 8.dp)) {
            Text("Plan · $progress", style = MaterialTheme.typography.titleSmall, modifier = Modifier.padding(bottom = 4.dp).semantics { heading() })
            plan.forEach { step ->
                Text(
                    (when (step.status) {
                        PlanStatus.Done -> "✓  "
                        PlanStatus.Active -> "▸  "
                        else -> "○  "
                    }) + step.text,
                    style = MaterialTheme.typography.bodySmall,
                    color = if (step.status == PlanStatus.Done) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.padding(vertical = 3.dp),
                )
            }
        }
    }
}
