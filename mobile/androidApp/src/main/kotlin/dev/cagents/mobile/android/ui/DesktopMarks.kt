package dev.cagents.mobile.android.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.vectorResource
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.android.R
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.protocol.Activity

/*
 * The desktop's own marks (crates/cagents-ui-kit/src/icons), so a state, a
 * provider or a place reads on the phone as it does in the desktop's sidebar.
 */

/** The desktop's glyphs, tinted where they are drawn. */
object DesktopMark {
    val Permission: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_permission)
    val Plan: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_plan)
    val Question: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_question)
    val Waiting: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_waiting)
    val Error: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_error)
    val UsageLimit: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_usage_limit)
    val UsageWait: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_usage_wait)
    val Background: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_background)
    val Channel: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_channel)
    val Folder: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_folder)
    val Terminal: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_terminal)
    val Agent: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_agent)
    val Chat: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_chat)
    val Plus: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_plus)
    val WorktreeAdd: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_worktree_add)
    val Branch: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_branch)
    val Diff: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_diff)
    val PullRequest: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_pull_request)
    val DraftPullRequest: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_pull_request_draft)
    val MergedPullRequest: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_pull_request_merged)
    val ClosedPullRequest: ImageVector @Composable get() = ImageVector.vectorResource(R.drawable.ic_mark_pull_request_closed)
}

/** A provider's mark, and whether it is drawn in the text's colour rather than its own. */
private data class ProviderArt(@param:DrawableRes val drawable: Int, val symbolic: Boolean)

private fun providerArt(provider: String?): ProviderArt? = when (provider) {
    "claude" -> ProviderArt(R.drawable.ic_provider_claude, symbolic = false)
    "codex" -> ProviderArt(R.drawable.ic_provider_codex, symbolic = true)
    "omp" -> ProviderArt(R.drawable.ic_provider_omp, symbolic = false)
    "antigravity" -> ProviderArt(R.drawable.ic_provider_antigravity, symbolic = false)
    "muse" -> ProviderArt(R.drawable.ic_provider_muse, symbolic = false)
    else -> null
}

/** Whether the desktop has a mark for [provider], as the bridge names it. */
fun hasProviderMark(provider: String?): Boolean = providerArt(provider) != null

/**
 * [provider]'s mark, as the desktop draws it; nothing for one it has no mark
 * for. [description] names it to TalkBack where the mark stands in for the name.
 */
@Composable
fun ProviderMark(provider: String?, size: Dp, modifier: Modifier = Modifier, description: String? = null) {
    val art = providerArt(provider) ?: return
    if (art.symbolic) {
        Icon(painterResource(art.drawable), description, modifier.size(size), tint = MaterialTheme.colorScheme.onSurface)
    } else {
        Image(painterResource(art.drawable), description, modifier.size(size))
    }
}

/** What a row's state says, in words, as the desktop's mark says it on hover. */
fun rowStateLabel(state: RowState): String = when (state) {
    RowState.Approval -> "Waiting for your permission"
    RowState.Plan -> "Waiting for you to review a plan"
    RowState.Question -> "Waiting for your answer"
    RowState.Waiting -> "Waiting for your input"
    RowState.Failed -> "Failed"
    RowState.Limited -> "Out of usage"
    RowState.Working -> "Working"
    RowState.UsageWait -> "Waiting for usage"
    RowState.Background -> "Running something in the background"
}

/**
 * A row's state by the desktop's mark: what a waiting agent asks by its
 * kind's glyph, a failure, a usage limit, a quiet usage wait and what goes
 * on in the background by their own, and work by a spinner.
 */
@Composable
fun RowStateMark(state: RowState, modifier: Modifier = Modifier, size: Dp = 20.dp) {
    val status = LocalStatusColors.current
    val glyph = when (state) {
        RowState.Approval -> DesktopMark.Permission
        RowState.Plan -> DesktopMark.Plan
        RowState.Question -> DesktopMark.Question
        RowState.Waiting -> DesktopMark.Waiting
        RowState.Failed -> DesktopMark.Error
        RowState.Limited -> DesktopMark.UsageLimit
        RowState.Working -> null
        RowState.UsageWait -> DesktopMark.UsageWait
        RowState.Background -> DesktopMark.Background
    }
    Box(modifier.size(size), contentAlignment = Alignment.Center) {
        when (glyph) {
            null -> ActivityMark(Activity.Working, exited = false, Modifier.size(size))
            else -> Icon(
                glyph,
                null,
                Modifier.size(size),
                tint = when (state) {
                    RowState.Failed -> MaterialTheme.colorScheme.error
                    RowState.Background -> status.working
                    RowState.UsageWait -> MaterialTheme.colorScheme.onSurfaceVariant
                    else -> status.attention
                },
            )
        }
    }
}
