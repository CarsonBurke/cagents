package dev.cagents.mobile.client

// What the person reads when the app can do more than their computer's
// cagents: what the update would give, and which computer to update.

/** Where a clipped output would open in full. */
fun fullOutputHint(computer: String): String = "Full output needs a newer cagents on ${named(computer)}"

/** Where an edited file would open its diff. */
fun diffHint(computer: String): String = "Diffs need a newer cagents on ${named(computer)}"

/** For attaching a photo. */
fun photoHint(computer: String): String = "Update cagents on ${named(computer)} to send photos."

/** For an action the computer refused with `unknown_op`. */
fun unknownOpHint(computer: String): String = "Update cagents on ${named(computer)} to do this."

private fun named(computer: String) = computer.ifBlank { "this computer" }
