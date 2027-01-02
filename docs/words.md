# Words the app uses

The same thing has the same name on the desktop, on the phone, in the output of
`cagents` and in these guides. Use the word on the left in anything a person
reads. The words on the right still name types, wire values, saved settings and
command-line flags, which keep their names.

| Say | For | Not |
| --- | --- | --- |
| **chat** | One conversation with an agent | thread, conversation, native chat, session |
| **chats and terminals** | Both kinds of running work together | sessions |
| **agent** | Claude Code, Codex and the others, and the one doing the work. Say the product's name where either could be meant. Never an account. | provider, harness |
| **background service** | What keeps chats and terminals running while the window is closed. The command is still `cagents daemon`. | daemon, terminal service, host |
| **channel** | The place in a project that keeps related chats and terminals together. It isn't a chat: it can hold several, or none. | workspace |
| **workspace** | Only the optional view that puts panes from several channels side by side in slots | the window, a project, a channel, everything that is open |
| **main checkout** | The folder a project was added from | main, primary or root checkout or worktree |
| **worktree** | A separate folder for a branch | checkout |
| **computer**, **This computer** | A machine cagents runs on. The page that lists them is **Devices**. | device, local, host name |
| **permissions** | What an agent may do without asking | permission mode, approval policy |
| **usage limit** | How much an account may use in a period | allowance, quota |
| **Send while it works** | A message the agent reads at its next step | steer |
| **Send when it's done** | A message that waits for the turn to end | queue, follow up |

Old words stay as search terms in Settings and the command palette, so someone
who knows one still finds what they want.

## States

- A chat is **Working**, **Needs you**, **Failed**, **Crashed** or **Cut off**.
  Clearing what it asks for is **Mark as done**.
- Work in a project is **Active**, **Started**, **In review**, **Landed** or
  **Stale**.

## Actions

What several places offer has one name and one picture, both kept in
`CommonAction` in `crates/cagents-ui-kit`.

| Say | For | Not |
| --- | --- | --- |
| **Show in file manager** | Opening a folder, or the folder a file is in, in this computer's file manager. On another computer it is **Browse files on** and its name, which opens in cagents. | Show in folder, Reveal, Open folder |
| **Copy branch** | Copying a branch's name | Copy branch name |
| **Open in default app** | Opening a file in whatever this computer opens it with. A file that another computer holds says **Open in this computer's app**. | Open in another app, Open externally |
| **Delete draft comment** | A comment that wasn't sent | Remove |
| **Try again** | Doing what failed once more. Where several things can be, **Retry** and what it repeats: **Retry save**. | Retry by itself |

**Show files** is another action: it lists a folder's files in cagents.

## Writing the rest

- Say what happens to the person's work, not how the app does it. Deleting a
  channel says which chats close, where to open them again, and what is gone.
- Give a value the way people say it: "Half the window", not "0.5×".
- A setting needs a sentence beneath it only when that sentence would change
  what someone chooses. Make it one short sentence and leave the rest to the
  guides. A greyed control says what would make it usable.
- An error says what to do next. Identifiers, protocol names and file
  descriptors belong in the log.
