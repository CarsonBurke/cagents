package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.WorkDone
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkNext
import kotlinx.coroutines.CancellationException

/** A step that finishes a branch, in the order they are taken. */
enum class WorkStep { Commit, Push, OpenPullRequest }

/** The steps that can be taken now. */
val WorkNext.steps: List<WorkStep>
    get() = listOfNotNull(
        WorkStep.Commit.takeIf { commit != null },
        WorkStep.Push.takeIf { push != null },
        WorkStep.OpenPullRequest.takeIf { pullRequest != null },
    )

/** What can be done next with an item, and how the step the person took stands. */
data class WorkSteps(
    /** Null until it is read, and once an answer was lost. */
    val next: WorkNext? = null,
    val taking: WorkStep? = null,
    /** Why the last step wasn't taken, or may not have been. */
    val problem: StepProblem? = null,
)

/** Why [step] wasn't taken; or, its answer [lost], that it may have been. */
data class StepProblem(val step: WorkStep, val text: String, val lost: Boolean = false)

/**
 * Takes a [step] by [call], then reads what can be done next, whatever came of
 * it: refused because the work changed, the person is shown it as it is now,
 * and after a lost answer a step no longer offered was taken. [show] is given
 * how it stands on the way. Returns what was done, null when nothing was or it
 * isn't known.
 */
suspend fun takeStep(
    step: WorkStep,
    call: Call,
    held: WorkSteps,
    take: suspend (Call) -> WorkDone,
    readNext: suspend () -> WorkNext,
    explain: (Exception) -> StepProblem,
    show: (WorkSteps) -> Unit,
): WorkDone? {
    show(held.copy(taking = step, problem = null))
    var problem: StepProblem? = null
    val done = try {
        take(call)
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        problem = explain(e)
        null
    }
    val next = try {
        readNext()
    } catch (e: CancellationException) {
        throw e
    } catch (_: Exception) {
        null
    }
    show(WorkSteps(next, problem = problem))
    return done
}

/**
 * Work by what comes next for it, in the order a list shows it, as the
 * computer says it: what it says of none, or in a word this version doesn't
 * know, comes last.
 */
fun <T> byNextStep(items: List<T>, work: (T) -> WorkItem): Map<NextStepGroup, List<T>> =
    items.groupBy { work(it).nextStep?.group ?: NextStepGroup.Unknown }.toList().sortedBy { it.first }.toMap()
