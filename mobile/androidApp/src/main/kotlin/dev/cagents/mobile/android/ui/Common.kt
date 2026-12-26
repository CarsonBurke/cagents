package dev.cagents.mobile.android.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.expandVertically
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.CloudOff
import androidx.compose.material.icons.outlined.Error
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.WarningAmber
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.hostKeyFile
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestKind
import kotlin.time.Duration
import kotlin.time.Duration.Companion.days
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeMark
import kotlinx.coroutines.delay

/**
 * Says what the connection is doing when it isn't simply connected, with
 * the one thing the person can do about it. While the screen shows what
 * came before ([hasData]) but isn't [live], it says how old that is and
 * that actions wait.
 */
@Composable
fun ConnectionBanner(
    connection: ConnectionState,
    hasData: Boolean,
    live: Boolean,
    lastHeard: TimeMark?,
    computer: String,
    onRetry: () -> Unit,
    onSettings: () -> Unit,
    onReviewHostKey: () -> Unit,
) {
    val outOfDate = hasData && !live && connection !is ConnectionState.NeedsAction
    // Connected and catching up is usually over in a moment, as on coming
    // back to the app: only said once it takes a while. A banner already
    // up, as while reconnecting, goes straight on to say it.
    val catchingUp = outOfDate && connection == ConnectionState.Connected
    val wasVisible = remember { VisibleBefore() }
    var waited by remember(catchingUp) { mutableStateOf(wasVisible.value) }
    LaunchedEffect(catchingUp) {
        if (catchingUp && !waited) {
            delay(CATCH_UP_GRACE)
            waited = true
        }
    }
    val showOutOfDate = outOfDate && (!catchingUp || waited)
    val visible = showOutOfDate || (!outOfDate && connection != ConnectionState.Connected && connection != ConnectionState.Unresponsive)
    // What it said last, so it shrinks away with its text rather than empty.
    val current = BannerContent(showOutOfDate, connection, lastHeard.takeIf { hasData && !live })
    var last by remember { mutableStateOf(current) }
    SideEffect {
        wasVisible.value = visible
        if (visible) last = current
    }
    val shown = if (visible) current else last
    AnimatedVisibility(visible = visible, enter = expandVertically(), exit = shrinkVertically()) {
        if (shown.outOfDate) {
            OutOfDateBanner(shown.connection, shown.lastHeard, computer, onRetry, onSettings)
        } else {
            StateBanner(shown.connection, shown.lastHeard, onRetry, onSettings, onReviewHostKey)
        }
    }
}

/** What the connection is doing, or needs from the person, and with something older on screen how old that is. */
@Composable
private fun StateBanner(connection: ConnectionState, lastHeard: TimeMark?, onRetry: () -> Unit, onSettings: () -> Unit, onReviewHostKey: () -> Unit) {
    when (connection) {
        ConnectionState.Connected, ConnectionState.Unresponsive -> Unit
        // A failed attempt and the next one share one layout, so the banner
        // doesn't jump as it moves between them every few seconds.
        is ConnectionState.Connecting -> when {
            connection.lastFailure != null ->
                Banner(
                    icon = null,
                    text = "${connection.lastFailure} Trying again…",
                    progress = true,
                    actions = listOf("Settings" to onSettings),
                    actionsBelow = true,
                )
            else -> Banner(icon = null, text = "Connecting…", progress = true)
        }
        ConnectionState.Offline ->
            Banner(Icons.Outlined.CloudOff, "Offline", actions = listOf("Connect" to onRetry))
        is ConnectionState.Retrying ->
            Banner(
                Icons.Outlined.CloudOff,
                "${connection.message} Trying again…",
                // Settings stays at the right edge, where the attempt shows it too.
                actions = listOf("Retry now" to onRetry, "Settings" to onSettings),
                actionsBelow = true,
            )
        is ConnectionState.NeedsAction -> {
            val failure = connection.failure
            val text = listOfNotNull(failure.message, lastHeard?.let { "Last updated ${ageOf(it)}." }).joinToString(" ")
            when (failure) {
                is ConnectFailure.UnknownHostKey, is ConnectFailure.HostKeyChanged ->
                    Banner(Icons.Outlined.Key, text, actions = listOf("Review" to onReviewHostKey))
                is ConnectFailure.Unauthorized ->
                    Banner(Icons.Outlined.Key, text, actions = listOf("Settings" to onSettings))
                // Such as a cagents too old for this app: worth trying again once it's updated.
                else ->
                    Banner(
                        Icons.Outlined.Error,
                        text,
                        actions = listOf("Try again" to onRetry, "Settings" to onSettings),
                        actionsBelow = true,
                        error = true,
                    )
            }
        }
    }
}

/** Says that the phone has no network, which is so for every computer. */
@Composable
internal fun OfflineBanner(offline: Boolean, onRetry: () -> Unit) {
    AnimatedVisibility(visible = offline, enter = expandVertically(), exit = shrinkVertically()) {
        Banner(Icons.Outlined.CloudOff, "This phone is offline. What shows may be out of date.", actions = listOf("Connect" to onRetry))
    }
}

/** Whether the banner was up as of the last composition, read as the next one decides. */
private class VisibleBefore(var value: Boolean = false)

private data class BannerContent(val outOfDate: Boolean, val connection: ConnectionState, val lastHeard: TimeMark?)

private val CATCH_UP_GRACE = 1.5.seconds

/**
 * What the screen shows is from before the connection went: which computer
 * is being reached again, as of when, and that nothing can be sent until then.
 */
@Composable
private fun OutOfDateBanner(
    connection: ConnectionState,
    lastHeard: TimeMark?,
    computer: String,
    onRetry: () -> Unit,
    onSettings: () -> Unit,
) {
    val offline = connection == ConnectionState.Offline
    val reason = when (connection) {
        is ConnectionState.Connecting -> connection.lastFailure
        is ConnectionState.Retrying -> connection.message
        else -> null
    }
    var details by remember { mutableStateOf(false) }
    val actions = buildList {
        if (reason != null) add((if (details) "Hide details" else "Details") to { details = !details })
        when {
            offline -> add("Connect" to onRetry)
            connection is ConnectionState.Retrying -> add("Retry now" to onRetry)
        }
        if (reason != null && details) add("Settings" to onSettings)
    }
    val place = computer.ifBlank { "the computer" }
    Surface(
        color = MaterialTheme.colorScheme.secondaryContainer,
        contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
        shape = RoundedCornerShape(16.dp),
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 12.dp, vertical = 6.dp).animateContentSize(),
    ) {
        Column(Modifier.padding(start = 16.dp, end = 8.dp, top = 12.dp, bottom = if (actions.isEmpty()) 12.dp else 4.dp)) {
            Row {
                Box(Modifier.padding(top = 2.dp).size(20.dp), contentAlignment = Alignment.Center) {
                    if (offline) {
                        Icon(Icons.Outlined.CloudOff, contentDescription = null, Modifier.size(20.dp))
                    } else {
                        CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp, color = LocalContentColor.current)
                    }
                }
                Spacer(Modifier.width(12.dp))
                Column(Modifier.weight(1f).padding(end = 8.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        when (connection) {
                            ConnectionState.Offline -> "Offline"
                            ConnectionState.Unresponsive -> "Waiting for $place to answer…"
                            ConnectionState.Connected -> "Catching up with $place…"
                            else -> "Reconnecting to $place…"
                        },
                        style = MaterialTheme.typography.titleSmall,
                    )
                    Text(
                        listOfNotNull(lastHeard?.let { "Last updated ${ageOf(it)}." }, "Nothing can be sent until the connection is back.").joinToString(" "),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    if (details) reason?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
                }
            }
            if (actions.isNotEmpty()) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                    actions.forEach { (label, onClick) -> TextButton(onClick = onClick) { Text(label, color = LocalContentColor.current) } }
                }
            }
        }
    }
}

/** How long ago [mark] was, kept current while shown: `just now`, `40 seconds ago`, `2 min ago`. */
@Composable
internal fun ageOf(mark: TimeMark): String {
    var elapsed by remember(mark) { mutableStateOf(mark.elapsedNow()) }
    LaunchedEffect(mark) {
        while (true) {
            delay(if (elapsed < 1.minutes) 1.seconds else 15.seconds)
            elapsed = mark.elapsedNow()
        }
    }
    return describeAge(elapsed)
}

fun describeAge(elapsed: Duration): String = when {
    elapsed < 5.seconds -> "just now"
    elapsed < 1.minutes -> "${elapsed.inWholeSeconds} seconds ago"
    elapsed < 1.hours -> "${elapsed.inWholeMinutes} min ago"
    elapsed < 1.days -> "${elapsed.inWholeHours} h ago"
    else -> elapsed.inWholeDays.let { if (it == 1L) "1 day ago" else "$it days ago" }
}

/**
 * Whether what the screen shows is current. When it isn't, nothing on it
 * moves as though it were: a working agent's spinner stands still.
 */
val LocalLive = compositionLocalOf { true }

/** How far the clock of the computer a screen shows is ahead of the phone's, as [Link.clockAhead]. */
val LocalClockAhead = compositionLocalOf { 0L }

/**
 * One line of status with what the person can do about it. Actions sit
 * beside the text, or beneath it with [actionsBelow], so a long reason keeps its width.
 */
@Composable
private fun Banner(
    icon: ImageVector?,
    text: String,
    actions: List<Pair<String, () -> Unit>> = emptyList(),
    progress: Boolean = false,
    error: Boolean = false,
    actionsBelow: Boolean = false,
) {
    val container = if (error) MaterialTheme.colorScheme.errorContainer else MaterialTheme.colorScheme.secondaryContainer
    val content = if (error) MaterialTheme.colorScheme.onErrorContainer else MaterialTheme.colorScheme.onSecondaryContainer
    val beside = actions.singleOrNull()?.takeUnless { actionsBelow }
    Surface(color = container, contentColor = content, modifier = Modifier.fillMaxWidth().animateContentSize()) {
        Column(Modifier.clearOfSides().padding(start = 16.dp, end = 8.dp, top = 6.dp, bottom = 6.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                // One size for both, so the text starts in the same place.
                Box(Modifier.size(20.dp), contentAlignment = Alignment.Center) {
                    when {
                        progress -> CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp, color = content)
                        icon != null -> Icon(icon, contentDescription = null, Modifier.size(20.dp))
                    }
                }
                Spacer(Modifier.width(12.dp))
                Text(
                    text,
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.weight(1f).padding(vertical = 6.dp),
                )
                beside?.let { (label, onClick) -> TextButton(onClick = onClick) { Text(label, color = content) } }
            }
            if (beside == null && actions.isNotEmpty()) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                    actions.forEach { (label, onClick) -> TextButton(onClick = onClick) { Text(label, color = content) } }
                }
            }
        }
    }
}

/** The host key question of the first of [computers] that has one the person hasn't put off, one at a time. */
@Composable
fun HostKeyDialogs(computers: List<MainViewModel>, onPairAgain: () -> Unit) {
    val asking = computers.map { vm ->
        key(vm.id) {
            val link by vm.link.collectAsStateWithLifecycle()
            val dismissed by vm.dismissedHostKey.collectAsStateWithLifecycle()
            val fingerprint = when (val failure = (link.connection as? ConnectionState.NeedsAction)?.failure) {
                is ConnectFailure.UnknownHostKey -> failure.fingerprint
                is ConnectFailure.HostKeyChanged -> failure.fingerprint
                else -> null
            }
            vm.takeIf { fingerprint != null && fingerprint != dismissed }
        }
    }.firstNotNullOfOrNull { it } ?: return
    key(asking.id) { HostKeyDialog(asking, onPairAgain) }
}

/**
 * Asks the person to trust a computer seen for the first time, or warns when
 * a trusted one presents a different key.
 */
@Composable
private fun HostKeyDialog(vm: MainViewModel, onPairAgain: () -> Unit) {
    val remote by vm.remote.collectAsStateWithLifecycle()
    val among by vm.among.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val failure = (remote.connection as? ConnectionState.NeedsAction)?.failure
    val dismissedFor by vm.dismissedHostKey.collectAsStateWithLifecycle()

    when (failure) {
        is ConnectFailure.UnknownHostKey -> if (dismissedFor != failure.fingerprint) {
            // Known by another key, it is another computer once this one is trusted.
            val replaces = settings.hostKeys.isNotEmpty() && settings.hostKeys[failure.keyType] != failure.fingerprint
            val unsent by produceState<Int?>(null, vm, replaces) { value = if (replaces) vm.unsent() else 0 }
            AlertDialog(
                onDismissRequest = { vm.dismissHostKey(failure.fingerprint) },
                icon = { Icon(Icons.Outlined.Key, contentDescription = null) },
                title = { Text("Trust ${named(among, failure.host.ifEmpty { settings.host })}?") },
                text = {
                    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        if (replaces) {
                            Text("It had another host key before. Check that this fingerprint matches before trusting it. This phone then takes it for another computer and forgets what it kept for the old one.")
                            UnsentGoes(unsent)
                        } else {
                            Text("This is the first connection to this computer. Check that its fingerprint matches before trusting it.")
                        }
                        Fingerprint(failure.fingerprint)
                        Text(
                            hostKeyFile(failure.keyType)?.let { "On the computer: ssh-keygen -lf $it" }
                                ?: "On the computer: ssh-keygen -lf on its host key in /etc/ssh",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                },
                confirmButton = { TextButton(onClick = { vm.trustHostKey(failure) }, enabled = unsent != null) { Text("Trust") } },
                dismissButton = { TextButton(onClick = { vm.dismissHostKey(failure.fingerprint) }) { Text("Not now") } },
            )
        }
        is ConnectFailure.HostKeyChanged -> if (dismissedFor != failure.fingerprint) {
            AlertDialog(
                onDismissRequest = { vm.dismissHostKey(failure.fingerprint) },
                icon = { Icon(Icons.Outlined.WarningAmber, contentDescription = null, tint = MaterialTheme.colorScheme.error) },
                title = { Text("${named(among, failure.host.ifEmpty { settings.host })} changed its identity") },
                text = {
                    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        Text("Its host key differs from the one you trusted. If you didn't reinstall the computer or its SSH server, someone may be impersonating it.")
                        if (settings.paired) {
                            Text("If you did, pair again from the computer to trust its new key.")
                        }
                        Text("Now", style = MaterialTheme.typography.labelMedium)
                        Fingerprint(failure.fingerprint)
                        Text("Trusted", style = MaterialTheme.typography.labelMedium)
                        Fingerprint(failure.pinned)
                    }
                },
                confirmButton = {
                    TextButton(onClick = { vm.dismissHostKey(failure.fingerprint) }) { Text("Keep the old key") }
                },
                dismissButton = {
                    // A paired computer's key came from its pairing code, so a new one comes from a new code.
                    if (settings.paired) {
                        TextButton(onClick = {
                            vm.dismissHostKey(failure.fingerprint)
                            onPairAgain()
                        }) { Text("Pair again") }
                    } else {
                        TextButton(onClick = { vm.forgetHostKey(failure.host.ifEmpty { null }) }) {
                            Text("Forget old key", color = MaterialTheme.colorScheme.error)
                        }
                    }
                },
            )
        }
        else -> Unit
    }
}

/** The address a key question is about, with the computer's name where the phone has several. */
private fun named(computer: String?, host: String): String = if (computer == null || computer == host) host else "$computer ($host)"

@Composable
fun Fingerprint(fingerprint: String) {
    Surface(color = MaterialTheme.colorScheme.surfaceContainerHighest, shape = RoundedCornerShape(8.dp)) {
        SelectionContainer {
            Text(
                fingerprint,
                fontFamily = FontFamily.Monospace,
                style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.padding(10.dp),
            )
        }
    }
}

/** A small mark for what a session or conversation is doing. */
@Composable
fun ActivityMark(activity: Activity, exited: Boolean, modifier: Modifier = Modifier) {
    val status = LocalStatusColors.current
    Box(modifier.size(20.dp), contentAlignment = Alignment.Center) {
        when {
            exited -> Dot(MaterialTheme.colorScheme.outlineVariant)
            activity == Activity.Working -> if (LocalLive.current) {
                CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = status.working)
            } else {
                // Working when last heard; nothing says it still is.
                CircularProgressIndicator(
                    progress = { 0.75f },
                    modifier = Modifier.size(16.dp),
                    strokeWidth = 2.dp,
                    color = status.working.copy(alpha = 0.5f),
                    trackColor = Color.Transparent,
                )
            }
            activity == Activity.Waiting -> Dot(status.attention, size = 12)
            activity == Activity.Idle -> Dot(MaterialTheme.colorScheme.outline)
            else -> Dot(MaterialTheme.colorScheme.outlineVariant)
        }
    }
}

@Composable
private fun Dot(color: Color, size: Int = 10) {
    Box(Modifier.size(size.dp).background(color, CircleShape))
}

fun activityLabel(activity: Activity, exited: Boolean): String = when {
    exited -> "Exited"
    activity == Activity.Working -> "Working"
    activity == Activity.Waiting -> "Needs you"
    activity == Activity.Idle -> "Idle"
    else -> "Unknown"
}

/**
 * Whether a conversation waits for the person's permission: an approval, or
 * consent to something such as sharing the screen, as the desktop's sidebar
 * marks both with its shield.
 */
fun asksPermission(exited: Boolean, requests: List<PendingRequest>): Boolean =
    !exited && requests.any { it.kind == RequestKind.Approval || it.kind == RequestKind.Consent }

/**
 * What a conversation is doing, in its header's words: an approval it waits
 * for is named as the desktop's chat names it, "Approval needed". Its chat
 * doesn't count consent as one.
 */
fun conversationStatus(activity: Activity, exited: Boolean, requests: List<PendingRequest>): String {
    val approvals = if (exited) 0 else requests.count { it.kind == RequestKind.Approval }
    return when {
        approvals == 1 -> "Approval needed"
        approvals > 1 -> "$approvals approvals needed"
        else -> activityLabel(activity, exited)
    }
}

/** A compact age as the desktop writes one: `now`, `5m`, `3h`, `2d`, `3w`, `4mo` or `2y`. */
fun relativeAge(millis: Long?, now: Long = System.currentTimeMillis()): String? {
    val seconds = ageSeconds(millis, now) ?: return null
    return when {
        seconds < 60 -> "now"
        seconds < 3600 -> "${seconds / 60}m"
        seconds < 86_400 -> "${seconds / 3600}h"
        seconds < 7 * 86_400 -> "${seconds / 86_400}d"
        seconds < 30 * 86_400 -> "${seconds / (7 * 86_400)}w"
        seconds < 365 * 86_400 -> "${seconds / (30 * 86_400)}mo"
        else -> "${seconds / (365 * 86_400)}y"
    }
}

/** [relativeAge] as TalkBack should say it, such as "5 minutes ago". */
fun spokenAge(millis: Long?, now: Long = System.currentTimeMillis()): String? {
    val seconds = ageSeconds(millis, now) ?: return null
    fun ago(count: Long, unit: String) = "$count $unit${if (count == 1L) "" else "s"} ago"
    return when {
        seconds < 60 -> "just now"
        seconds < 3600 -> ago(seconds / 60, "minute")
        seconds < 86_400 -> ago(seconds / 3600, "hour")
        seconds < 7 * 86_400 -> ago(seconds / 86_400, "day")
        seconds < 30 * 86_400 -> ago(seconds / (7 * 86_400), "week")
        seconds < 365 * 86_400 -> ago(seconds / (30 * 86_400), "month")
        else -> ago(seconds / (365 * 86_400), "year")
    }
}

private fun ageSeconds(millis: Long?, now: Long): Long? =
    if (millis == null || millis <= 0) null else ((now - millis) / 1000).coerceAtLeast(0)
