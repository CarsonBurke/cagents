package dev.cagents.mobile.client

// What the person reads when the app can do more than their computer's
// cagents: what the update would give, and which computer to update.

/** Where a clipped output would open in full. */
fun fullOutputHint(computer: String): String = "Full output needs a newer cagents on ${named(computer)}"

/** Where an edited file would open its diff. */
fun diffHint(computer: String): String = "Diffs need a newer cagents on ${named(computer)}"

/** Where a transcript image would open. */
fun imageHint(computer: String): String = "Images need a newer cagents on ${named(computer)}"

/** Said beneath an answer whose pictures the computer doesn't send. */
fun pictureHint(computer: String): String = "Update cagents on ${named(computer)} to see the pictures here."

/** Said beneath an answer whose pictures this phone isn't allowed to see. */
fun allowPicturesHint(computer: String): String = "To see the pictures here, allow this phone to start work in cagents on ${named(computer)}."

/** For attaching a photo. */
fun photoHint(computer: String): String = "Update cagents on ${named(computer)} to send photos."

/** For attaching a file. */
fun fileHint(computer: String): String = "Update cagents on ${named(computer)} to send files."

/** Where a new chat would take photos and files, but [computer]'s cagents takes them only in one that has started. */
fun startAttachmentsHint(computer: String): String = "Update cagents on ${named(computer)} to start a chat with photos or files."

/** Where a new chat would list each agent's models, but [computer]'s cagents starts it only on its default. */
fun startChoicesHint(computer: String): String = "Update cagents on ${named(computer)} to choose the model and account from here."

/** Where a chat's model and permissions would change. */
fun chatSettingsHint(computer: String): String = "Update cagents on ${named(computer)} to change the model and permissions from here."

/** Where the changes and pull requests in progress would be listed. */
fun workHint(computer: String): String = "Update cagents on ${named(computer)} to read changes and pull requests here."

/** Where the chats its agents keep would be listed and searched. */
fun historyHint(computer: String): String = "Update cagents on ${named(computer)} to find its saved chats here."

/** Where the accounts and what each has left would be listed. */
fun usageHint(computer: String): String = "Update cagents on ${named(computer)} to see your accounts' usage here."

/** Where the usage would be listed, on a phone whose pairing doesn't show it the accounts. */
fun pairAgainToSeeUsage(computer: String): String = "To see your accounts' usage on this phone, pair it again on ${named(computer)}."

/** For an action the computer refused with `unknown_op`. */
fun unknownOpHint(computer: String): String = "Update cagents on ${named(computer)} to do this."

private fun named(computer: String) = computer.ifBlank { "this computer" }

/**
 * What to call the computer: the name the person paired it under, else the
 * name it gives itself, else the address the phone reaches it at.
 */
fun computerName(name: String, reported: String?, address: String): String =
    name.ifBlank { reported?.takeIf { it.isNotBlank() } ?: address }
