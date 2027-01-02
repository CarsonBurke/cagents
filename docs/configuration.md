# Configuration

- [Files and directories](#files-and-directories)
- [Settings file](#settings-file)
- [Settings keys](#settings-keys)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Terminal themes](#terminal-themes)
- [Language servers](#language-servers)
- [Upgrading older settings files](#upgrading-older-settings-files)
- [Migrating from settings.json](#migrating-from-settingsjson)
- [File safety](#file-safety)
- [Default shell](#default-shell)

Most preferences are edited from **Settings** (the gear at the top of the
sidebar). Valid changes save automatically; an invalid draft shows an error
without replacing the last valid value.

## Files and directories

cagents follows the XDG base-directory convention. Production paths are:

- Settings: `${XDG_CONFIG_HOME:-$HOME/.config}/cagents/settings.toml`
- Agent concurrency limit: `${XDG_CONFIG_HOME:-$HOME/.config}/cagents/agent-concurrency.toml`, which you create to change it (see [Concurrent runs](agent-execution.md#concurrent-runs))
- Session database: `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/sessions.sqlite3`
- Named-window databases: `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/windows/<name>/sessions.sqlite3`
- What a window typed or changed in the last moments, which it shows again after
  an update or a crash: `carried.sqlite3` beside its database, and `carried/`
  for pictures that haven't reached the computer their chat is on
- Full-upgrade checkpoint: `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/daemon-upgrade/`
- Agent attention journal: `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/agent-attention.sqlite3`
- Speech models for local dictation (shared across production and development instances; override with `CAGENTS_DICTATION_MODELS`): `${XDG_DATA_HOME:-$HOME/.local/share}/cagents-speech-models/`
- Terminal transcripts: `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/transcripts/`
- Cache, when present: `${XDG_CACHE_HOME:-$HOME/.cache}/cagents/`. Its
  `messages.sqlite3` holds what was said in your Claude, Codex and Oh My Pi
  chats, for searching them
- Diagnostics, the GitHub status cache and the
  [log of worktrees deleted by themselves](user-guide.md#delete-finished-worktrees-by-themselves):
  `${XDG_STATE_HOME:-$HOME/.local/state}/cagents/`
- What GitHub last answered about pull requests, issues and branches, shared by
  every cagents process for a day at most: `$XDG_RUNTIME_DIR/cagents-github/`
  on Linux, and beside the GitHub status cache on macOS
- Daemon socket and lock: `$XDG_RUNTIME_DIR/cagents/` (protocol
  changes do not create a second owner)
- Claims on the saved data, which keep a daemon or window from another runtime
  directory off it: `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/claims/`
- The last boot whose resume of stopped sessions has run, so that a daemon
  restarted later in that boot does not run it again (see
  `resume_sessions_after_reboot`): `${XDG_DATA_HOME:-$HOME/.local/share}/cagents/resumed-boot`

Development builds substitute `cagents-development` for the final `cagents`
directory component. Program files installed by `install.sh` live separately
under `${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/`.

The daemon removes superseded, completed upgrade evidence and unused preparation
captures after 30 days. It keeps the current upgrade's verification files and
retains checkpoints or captures still needed to recover chats or review
an interrupted update.

## Settings file

Preferences live in `${XDG_CONFIG_HOME:-$HOME/.config}/cagents/settings.toml`
(`cagents-development` in place of `cagents` for development builds). The
Settings pane edits the same file, so most people never open it by hand. A few
preferences exist only in the file: language servers and a custom terminal
palette.

The file uses schema version 3. `schema_version` identifies the format; all
other missing keys take their defaults. Unknown keys are
ignored and preserved on save. Values this build cannot read use their default
with a warning and remain in the file until that setting is changed.
Unsupported schema versions and malformed TOML are
errors. A file that fails to load is reported when the
app starts. That session then runs on defaults and does not write the file, so
your file is not overwritten.

To edit the file, run **Open settings.toml** from the command palette. It makes
the file from your current settings if there is none.

Open windows pick up what you save to the file, and what other windows save to
it, without a restart:

- A save from a window re-reads the file and writes only the fields that window
  changed since its last save, so several windows and your editor can share it.
- If the file cannot be read, nothing changes in an open window. A notice says
  what is wrong and on which line, and goes once the file is fixed. Until then
  windows cannot save; what you changed in one meanwhile is saved after the fix.
- If only a value cannot be used, that setting stays as the window has it and
  the rest applies.
- `sidebar_width`, `inspector_width`, `inspector_fit`, the two
  `*_pull_request_filter` keys, `expand_description_sections`,
  `editor_find_options` and `editor_replace_preserve_case` belong to each
  window. An open window keeps its own, and a new one starts from the file
  unless it restores a saved layout.
- A save from a window lays the file out anew, so comments and the order of keys
  you wrote are lost. It happens whenever cagents keeps something there: a
  setting changed in the app, a font zoomed, a command run from the palette.
- Agent permissions and models in the file apply to chats you start afterwards,
  not to running ones, just as when they are chosen in a chat's menus.
- Deleting the file changes nothing in open windows. The next save makes it
  again from the settings of the window that saves.

**Reset all settings**, at the end of Settings → About, first copies the file to
`settings.toml.bak-` and the date and time, beside it, and says the name. It
never replaces an earlier copy, and without a copy it does not reset. Values
from a newer version stay in the new file, except for which projects chats
trust: one cagents can't read is only in the copy. To go back, copy the file you want
over `settings.toml`. cagents does not delete these copies. In a window that
works with another computer, the reset leaves which projects chats trust as it
is, on both computers. If this computer's file can't say which, its chats then
ask first, except in projects you trusted in the agent itself. Projects stay off
where cagents still finds a no, or an answer it can't read.

### Example

This example shows common preferences and shortcut defaults. Omitted optional
fields use their defaults. When `language_servers` is missing, the built-in
list applies (see [Language servers](#language-servers)).

```toml
schema_version = 3
max_hot_cards = 6
hibernation_delay_ms = 30000
focus_follows_mouse = true
app_theme = "system"
ui_scale = 1.0
terminal_line_height = 1.286
terminal_scroll_speed = 1.0
terminal_padding = 8.0
terminal_scroll_size = 2
terminal_cursor_style = "beam"
terminal_theme = "auto"
terminal_font_size = 14.0
terminal_font_family = ""
sidebar_width = 260.0
inspector_width = 380.0
default_column_fraction = 0.5
panes_side_by_side = 6
pane_gap = 8
pane_corner_radius = 10
pane_outline_width = 1
pane_highlight_active = true
terminal_scrollback_mib = 16
link_open_destination = "integrated_browser"
link_open_gesture = "control_click"
pull_request_open_target = "review"
managed_worktree_directory = ".worktrees/"
worktree_sort = "newest"
editor_auto_save = true
editor_auto_close = true
editor_wrap_lines = false
editor_wrap_prose = true
editor_syntax_theme = "auto"
confirm_terminal_close = true
chat_enter_sends = true
dictation_sends = false
show_status_bar = true
relaunch_agents_on_upgrade = true
resume_sessions_after_reboot = false
send_problems_back = true
trust_projects_in_chats = true
check_for_updates = true
early_updates = false
update_providers_automatically = true
provider_cli_storage_limit_mib = 8192
work_stale_after_days = 7
terminal_keeps_shell_keys = true
shortcut_defaults_revision = 12
preference_defaults_revision = 5

[keyboard_shortcuts]
new_terminal = ["Ctrl+Shift+T"]
new_native_thread = ["Ctrl+T", "Ctrl+Shift+N"]
chat_account = ["Ctrl+E"]
chat_model = ["Ctrl+M"]
chat_permissions = ["Ctrl+O"]
dictate = ["Ctrl+Shift+Space"]
new_channel = ["Ctrl+Shift+G"]
clone_pane = ["Ctrl+Shift+D"]
close_focused_column = ["Ctrl+W", "Ctrl+Shift+W"]
search_projects = ["Ctrl+Shift+F"]
find_in_pane = ["Ctrl+F"]
filter_attention = ["Alt+A"]
open_project = ["Ctrl+Shift+O"]
open_candidates = ["Ctrl+Shift+K"]
run_command = ["Ctrl+P"]
previous_column = ["Alt+Q", "Ctrl+PageUp"]
next_column = ["Alt+R", "Ctrl+PageDown"]
cycle_pane_width = ["Alt+W"]
fit_panes = ["Alt+Shift+W"]
previous_workspace = ["Alt+Shift+Tab", "Ctrl+Alt+PageUp"]
next_workspace = ["Alt+Tab", "Ctrl+Alt+PageDown"]
review_toggle_viewed = ["Alt+V"]
review_next_file = ["Alt+Down"]
review_previous_file = ["Alt+Up"]
review_next_unviewed = ["Alt+Shift+Down"]
review_next_change = ["Alt+J", "F7"]
review_previous_change = ["Alt+K", "Shift+F7"]
toggle_tab_focus = ["Ctrl+Shift+M"]
next_decision = ["Alt+Shift+A"]
end_chat = []
previous_decision = ["Alt+Shift+Z"]
quick_chat = ["Ctrl+Shift+A"]
go_back = ["Alt+Left"]
go_forward = ["Alt+Right"]
go_to_line = ["Ctrl+G"]
search_files = ["Ctrl+Alt+F"]
review_next_pull_request = ["Alt+PageDown"]
review_previous_pull_request = ["Alt+PageUp"]

[notifications]
enabled = true
success = true
failure = true
waiting = true
while_focused = false
review_requests = true
```

TOML does not allow a top-level key after a table header. Put every plain
`key = value` line, including `language_servers = []`, before
`[keyboard_shortcuts]` or any other `[table]` or `[[array]]` header.

## Settings keys

Floating-point ranges include both ends. NaN and infinity are rejected.

| Key | Type | Default | Accepted values |
| --- | --- | --- | --- |
| `schema_version` | integer | `3` | Exactly `3`. Required |
| `max_hot_cards` | integer | `6` | `1` through `9223372036854775807`. The number of panes kept live; extra background panes can hibernate |
| `hibernation_delay_ms` | integer | `30000` | `0` through `9223372036854775807` milliseconds before a background pane hibernates |
| `focus_follows_mouse` | boolean | `true` | Activates a pane, and puts the keyboard in its message input, terminal or editor, as soon as the pointer crosses into it. Passing over a pane does not mark it read. An open chat menu or picker, dialog or palette suppresses it. `false` activates panes only on click or keyboard navigation. A shortcut that opens a pane, or the palette, counts as choosing the active pane: the new pane opens beside it, and it is marked read. A pane opened from the sidebar or a menu goes beside the one last chosen, not one the pointer crossed |
| `app_theme` | string | `"system"` | `"system"`, `"dark"`, `"light"`, `"catppuccin_mocha"`, `"catppuccin_latte"`, `"dracula"`, `"nord"`, `"tokyo_night"`, `"gruvbox_dark"`, or `"solarized_light"`. Colors the application. Terminals and syntax colors left on `"auto"` use a named theme's own palette; for `"system"`, `"dark"` and `"light"`, terminals use the Dark or Light preset by tone, and syntax colors a dark palette or the Light preset's |
| `ui_scale` | float | `1.0` | `0.8` through `1.5`. Multiplies display scaling |
| `interface_font_family` | string | `""` | Empty for the system default font, or a font family of up to 128 bytes that is not only whitespace. Used for labels, menus, buttons, and inputs |
| `interface_font_size` | float | `13.0` | `10.0` through `16.0` logical pixels. Base size for labels, headings, and captions; `ui_scale` enlarges everything |
| `chat_font_family` | optional string | absent | Follows `interface_font_family` when absent or empty; otherwise a font family of up to 128 bytes that is not only whitespace, for chat messages and Markdown prose |
| `chat_font_size` | optional float | absent | One logical pixel larger than `interface_font_size` when absent; otherwise `8.0` through `40.0` logical pixels for chat messages and Markdown prose |
| `terminal_line_height` | float | `1.286` | `1.0` through `2.0`, relative to the font size |
| `terminal_scroll_speed` | float | `1.0` | `0.25` through `4.0`. Multiplies wheel and trackpad scrolling. Mouse wheel events sent to applications that track the mouse are not scaled |
| `terminal_scroll_on_input` | boolean | `true` | Typing in a terminal scrolled into its history returns it to the prompt |
| `terminal_clipboard_write` | boolean | `true` | A program in the focused terminal may put text on the clipboard with OSC 52, up to 1 MiB at a time. No program can read or clear it |
| `terminal_padding` | float | `8.0` | `0.0` through `24.0` logical pixels |
| `terminal_scroll_size` | integer | `2` | `1` through `10` lines per mouse-wheel notch, before `terminal_scroll_speed`. Trackpad scrolling doesn't use it. Only this file sets it: Settings has **Scroll speed**, which changes both |
| `terminal_cursor_style` | string | `"beam"` | `"application"` uses the cursor shape the program requests. `"block"`, `"beam"`, and `"underline"` override that request |
| `terminal_theme` | string or table | `"auto"` | `"auto"` follows the application theme: a named app theme such as `"dracula"` uses its own palette, and `"system"`, `"dark"` or `"light"` use the Dark or Light preset to match. Otherwise choose one of the 25 terminal presets (see [Terminal themes](#terminal-themes)). When **Custom** is selected, the file stores the palette here as a `[terminal_theme.custom]` table |
| `terminal_minimum_contrast` | string | `"standard"` | The least contrast terminal text keeps with its background: `"off"` shows the program's own colors, `"standard"` lifts them to 3:1 and `"high"` to 4.5:1 |
| `terminal_font_size` | float | `14.0` | `8.0` through `40.0` logical pixels |
| `terminal_font_family` | string | `""` | Empty for the system monospace font, or a family name of up to 128 bytes that is not only whitespace. The terminal grid needs one character width. A family whose glyph widths differ falls back to the system monospace font |
| `editor_font_family` | optional string | absent | Follows the terminal family when absent; otherwise a font family of up to 128 bytes |
| `editor_font_size` | optional float | absent | Follows the terminal size when absent; otherwise `8.0` through `40.0` logical pixels |
| `confirm_multiline_paste` | boolean | `true` | Confirm multiline terminal paste when bracketed paste is unavailable |
| `browser_search_url` | string | `"https://duckduckgo.com/?q={query}"` | HTTP(S) search URL containing `{query}`. Settings offers common engines by name, and **Custom** for any other address |
| `sidebar_width` | float | `260.0` | `180.0` through `420.0` |
| `inspector_width` | float | `380.0` | `200.0` through `480.0`. The widest an inspector gets, in a pane with room for it; see [Inspector width](#inspector-width) |
| `inspector_fit` | table | empty | Widths chosen by dragging an inspector in a narrower pane; see [Inspector width](#inspector-width) |
| `inspector_open_by_default` | boolean | `true` | Opens each new pane's inspector with it, except beside a pane whose open inspector shows the same worktree |
| `inspector_show_work` | boolean | `true` | Lists the pull requests and worktrees a chat worked on in its inspector |
| `inspector_show_activity` | boolean | `true` | No longer used; kept for older versions sharing the file |
| `default_column_fraction` | float | `0.5` | `0.25` through `1.0`. The share of the workspace every new pane takes beside others (Settings → Appearance → **New panes take**) |
| `panes_side_by_side` | integer | `6` | `2` through `8`. The most panes **Fit panes to window** lays out across the workspace, and the narrowest **Cycle pane width** preset, one of this many. Fewer fit where a pane would be narrower than 480 logical pixels, so a 2560 px window with the sidebar open fits four |
| `pane_gap` | integer | `8` | `0` through `32` logical pixels between panes that share the workspace, and between them and the window's bare edges. The title bar, the sidebar and the status bar keep their own space (Settings → Appearance → **Space between panes**). A pane alone fills the workspace, with no gap, rounded corners or outline |
| `pane_corner_radius` | integer | `10` | `0` through `24` logical pixels. How round the corners of panes that share the workspace are |
| `pane_outline_width` | integer | `1` | `0` through `4` logical pixels. The outline of panes that share the workspace; `0` draws none |
| `pane_highlight_active` | boolean | `true` | Draws the active pane's outline brighter than the others' |
| `terminal_scrollback_mib` | integer | `16` | `0` through `1024` MiB, allocated lazily. Applies to terminals started after the change. Legacy line preferences migrate at 1 KiB per requested line, rounded up to MiB; an explicit MiB value wins |
| `link_open_destination` | string | `"integrated_browser"` | Where an ordinary link click opens: `"integrated_browser"` or `"system_default"` |
| `link_open_gesture` | string | `"control_click"` | The gesture that always opens a link in the system browser, and a file link in a chat in the file's default application: `"control_click"` or `"control_shift_click"`. The other gesture always opens a link in the in-app browser and a file in the app |
| `pull_request_open_target` | string | `"review"` | What opening a pull request in the sidebar does: `"review"` opens the in-app review pane, and `"link"` opens the pull request's web page as a link, using the settings above |
| `pull_request_copy_format` | string | `"number"` | What copying pull requests from an inspector gives: `"number"`, `"link"` or `"markdown"` |
| `show_mentioned_pull_requests` | boolean | `false` | Also lists pull requests a channel only mentioned |
| `managed_worktree_directory` | string | `".worktrees/"` | A path that is not blank and has no control characters. It can be absolute or relative to the repository root; an in-checkout destination is excluded clone-locally on creation |
| `worktree_sort` | string | `"newest"` | `"newest"`, `"oldest"`, or `"alphabetical"`. The main worktree always comes first. Imported worktrees with no known creation date come after dated ones, sorted by path |
| `sidebar_worktrees` | string | `"hidden"` | How the sidebar shows each project's worktrees: `"grouped"`, `"expanded"`, or `"hidden"`. Hidden lists each open pane under its project instead, and applies to every project whatever its own mode. The sidebar header's **Show worktrees** button switches between hidden and the visible mode last used. Takes effect only with the `sidebar_checkouts` experiment on; while it is off the sidebar lists panes and keeps this value for later. Turning the experiment on in Settings also replaces `"hidden"` with the visible mode last used |
| `sidebar_worktrees_when_shown` | string | `"grouped"` | The mode showing worktrees again returns to: `"grouped"` or `"expanded"`. Written by cagents |
| `sidebar_worktree_overrides.<project>` | string | absent | One project's own mode in place of `sidebar_worktrees`, by the project's ID. Set from the project's menu |
| `project_branch_prefixes.<path>` | string | absent | What the names of a project's new branches start with, such as `"agent/"`, by the path of the project's Git directory, such as `"/home/ann/app/.git"`. Up to 128 bytes that Git accepts at the start of a branch name. Set it under **Prefix, base & destination** when you create a worktree |
| `worktree_branch_prefixes.<project>` | string | absent | Where `project_branch_prefixes` was saved before, by an ID that only one window had for the project. That window moves it when you next create a worktree there |
| `show_worktree_changes_icons` | boolean | `true` | Marks worktrees with uncommitted changes in the sidebar |
| `default_worktree_pane` | string | `"native_chat"` | What an empty worktree opens with: `"native_chat"` or `"terminal"` |
| `default_channel_pane` | string | `"native_chat"` | What an empty channel opens with: `"native_chat"` or `"terminal"` |
| `editor_auto_save` | boolean | `true` | Saves edited files after a pause. Auto-save stops when there is a conflict or a save error |
| `editor_auto_close` | boolean | `true` | Typing an opening bracket or quote in the editor adds the closing one after it |
| `editor_wrap_lines` | boolean | `false` | Wraps long lines in the native editor and its diffs. When it is off, you scroll sideways. A diff's own **Wrap long lines** button changes it for that pane |
| `editor_wrap_prose` | boolean | `true` | Wraps Markdown and plain-text (`.txt`, `.text`) files and their diffs even when `editor_wrap_lines` is off. Code files follow `editor_wrap_lines` only |
| `diff_hide_unchanged` | boolean | `true` | Folds the unchanged lines between changes in diffs |
| `diff_ignore_whitespace` | boolean | `false` | Leaves changes in spaces, tabs and line endings alone out of diffs. **Ignore whitespace** in a diff's **⋯** menu sets it for every open diff |
| `expand_description_sections` | boolean | `false` | Whether the sections of a pull request's description start open instead of folded to a line each. The description's **Expand all sections** and **Collapse all sections** button sets it |
| `editor_find_options` | table | all options `false` | Persisted Find matching options; see the three fields below |
| `editor_find_options.case_sensitive` | boolean | `false` | Match case in the native editor Find strip |
| `editor_find_options.regex` | boolean | `false` | Interpret Find queries as bounded regular expressions |
| `editor_find_options.whole_word` | boolean | `false` | Require word boundaries outside each Find match |
| `editor_replace_preserve_case` | boolean | `false` | Preserve upper, lower and title case in plain-text replacements |
| `editor_syntax_theme` | string | `"auto"` | Syntax colors for editors, diffs and chat code blocks: `"auto"` (follows the app theme: a named theme's palette colors keywords magenta, functions blue, types and builtins cyan, numbers and constants yellow, strings green, invalid code red, and comments in a muted italic; a light `"system"` or `"light"` colors them the same way from the Light terminal preset, and a dark `"system"` or `"dark"` takes Ocean), `"solarized_dark"`, `"mocha"`, `"ocean"`, `"eighties"`, or `"inspired_github"` (`"inspired_git_hub"`, written by earlier versions, is also read) |
| `confirm_terminal_close` | boolean | `true` | Asks before closing a terminal that has a foreground program or background jobs. An idle shell closes without asking |
| `confirmations.<question>` | boolean | absent (asks) | `false` stops one routine question: `stop_working_chat` or `remove_project`. Questions about losing work or files always ask |
| `chat_enter_sends` | boolean | `true` | When on, Enter sends a chat message and Shift+Enter starts a new line. When off, Enter starts a new line and Ctrl+Enter sends |
| `chat_expand_tool_groups` | boolean | `false` | Shows an agent's grouped tool calls opened instead of folded to a line |
| `chat_content_fraction` | float | `0.5` | `0.25` through `1.0`. No longer used; kept for older versions sharing the file |
| `composer_status_bar.*` | boolean | see right | What the bar under a chat's message box shows. `account`, `model`, `permissions` and `context` are on by default; `branch`, `cost` and `schedule` are off |
| `dictation_model` | optional string | absent (`"parakeet-tdt-0.6b-v3"`) | Catalog ID of the local speech model for [dictation](user-guide.md#dictation) (`"parakeet-tdt-0.6b-v3"` for 25 European languages, or `"parakeet-tdt-0.6b-v2"` for English). Set under **Settings → Chats → Dictation** |
| `dictation_sends` | boolean | `false` | When on, stopping dictation with the microphone button or `dictate` shortcut sends the message once final words arrive. **Done** and **Escape** always leave the text in the draft. Set under **Settings → Chats → Dictation** |
| `show_status_bar` | boolean | `true` | Shows the bar at the bottom of the window: what is left on the account the agent in front runs on, any other account in use that is nearly out, and how loaded the device is. Hiding it also stops the usage checks that feed it, unless the Accounts pane is open |
| `account_usage_display` | string | `"left"` | Whether an account's allowances show what is `"left"` or `"used"` |
| `show_reset_countdown` | boolean | `true` | Shows how long until each account's weekly limit resets, such as `2d 16h`, in a chat's account picker |
| `context_usage_display` | string | `"used"` | Whether a chat's context shows what is `"used"` or `"left"` |
| `usage_preview_rows.<provider>` | array of strings | absent | Which of a provider's usage rows the status bar previews. Set from the bar's own menu |
| `usage_history.<provider>` | boolean | absent | Shows or hides a provider's usage history in Accounts; `true` or absent shows it once there is history to chart |
| `usage_history_days` | integer | `3` | How many days back and ahead the usage charts in Accounts reach: `3` or `7`. Picked on the chart |
| `providers.<provider>` | boolean | absent (on) | `false` turns a provider off, by its command, such as `muse`: the app no longer offers it for new chats. Its open chats keep running |
| `relaunch_agents_on_upgrade` | boolean | `true` | When a daemon upgrade finds an agent whose chat cannot be resumed exactly, relaunches it into its provider's resume picker (or a fresh chat, when it had none yet) instead of refusing the upgrade. Other running jobs still block the upgrade. `cagents daemon prepare-upgrade` and `install.sh --restart-daemon` follow this unless told otherwise; see [Daemon and upgrades](daemon.md#full-daemon-upgrades) |
| `resume_sessions_after_reboot` | boolean | `false` | After this computer restarts, the first daemon to run, at boot or the first time the app or a `cagents` command starts it, reopens every stopped chat and agent that an earlier boot ran, as `cagents resume --all` would, without waiting for a window; that includes ones already stopped before the restart. Each waits idle for its next message, except agents cut off while they worked, which go on by themselves whether this is on or off ([Results and retries](agent-execution.md#results-and-retries)). One that cannot resume, such as one whose provider's sign-in needs attention, gets a **Did not resume when this computer started** notification naming `cagents resume ID`; the ones it leaves untried, such as chats paired with their provider's terminal, share one. Both follow the **An agent fails or is stopped** notification setting. `cagents resume` lists the ones still stopped, and counts those only the app can resume, which is how to see them on a computer with no window; the app resumes each. Once it has run, a daemon restarted within the same boot, as by an update, reopens no other chats by itself; one held back for recovery, or interrupted, leaves it to the next daemon of that boot. Agent apps in terminals, such as Claude Code, aren't reopened. Turn on **Reopen chats and agents** under **Settings → Closing & restarting → When this computer restarts** for the computer the window runs on, or with `cagents daemon boot enable --resume-sessions` (`--no-resume-sessions` turns it off) on the computer it applies to, for example over SSH; the daemon reads it from this file. See [Resume a saved chat](user-guide.md#resume-a-saved-chat) |
| `send_problems_back` | boolean | `true` | When a pull request of work you handed over conflicts with its base branch, fails a check or is refused by a reviewer, tells its agent, which carries on and counts against your usage limit; see [Problems go back to the agent](user-guide.md#problems-go-back-to-the-agent). Set it under **Settings → Projects → Pull requests** for the computer the window runs on; the daemon reads it from this file |
| `credit_cagents_in_commits` | boolean | `false` | Has agents credit cagents as co-author of the commits they make |
| `trust_projects_in_chats` | boolean | `true` | Trusts the projects you added to cagents, and their worktrees, in chats, so Claude Code, Codex and Muse use the permission rules, tools and settings the project brings. When `false`, a chat asks before it starts in a project that brings something the agent holds back until you trust it. Claude Code runs a project's hooks, variables, helpers and most MCP servers without asking, unless you turn the project off. Terminals always show the agent's own question. Set it under **Settings → Projects → Trust**, which in a device's window changes it on that device; the daemon reads it from this file. See [Trust a project in chats](user-guide.md#trust-a-project-in-chats) |
| `project_trust` | table | empty | Your answer for each project you were asked about or switched on or off, by the path cagents keeps it under, or for a folder that can't be confirmed to belong to one, by its own path: `true` trusts it in chats, `false` doesn't. An answer applies whether `trust_projects_in_chats` is on or off. `false` also comes before a yes in the agent itself, and counts for everything in the folder that has no `true` of its own; see [Turn a project off](user-guide.md#turn-a-project-off); with `true`, what you answered there stands. If the file can't be read, every project counts as `false`. Change one under **Settings → Projects → Trust**, which in a device's window changes it on that device |
| `work_stale_after_days` | integer | `7` | Days without a commit, a file change, agent activity or a change to its pull request after which a [Work board](user-guide.md#work-board) card moves to **Stale**. Between 1 and 365; set it under **Settings → Projects → Work**. The daemon reads it from this file too |
| `delete_finished_worktrees` | boolean | `false` | On Linux, deletes a worktree after its pull request merged and it has stayed untouched for `delete_finished_worktrees_after_hours`, if it holds no unsaved work and nothing in cagents uses it, and keeps its branch; see [Delete finished worktrees by themselves](user-guide.md#delete-finished-worktrees-by-themselves). Set it under **Settings → Projects → Work**, which in another computer's window changes it on that computer and on this computer can also check and update your other running computers; the background service reads it from this file |
| `delete_finished_worktrees_after_hours` | integer | `24` | Hours (`3` through `720`) a finished worktree must stay untouched before `delete_finished_worktrees` removes it. Set under **Settings → Projects → Work** as **Wait before deleting**; if out of range or unreadable, automatic deletion stays off. An older background service ignores this key and uses `24` hours |
| `candidates_pull_request_filter` | string | `"with"` | Which work [Candidates](user-guide.md#candidates) lists by its pull request: `"any"`, `"with"` or `"without"`. With `"with"`, a project that has branches and no pull request lists its branches |
| `terminal_keeps_shell_keys` | boolean | `true` | While a terminal has focus, gives the program in it the default shortcuts that shells and terminal programs use too. When `false`, those shortcuts act in cagents. Set it under **Settings → Keyboard**; see [Keys a terminal keeps](#keys-a-terminal-keeps) |
| `check_for_updates` | boolean | `true` | Looks for a new release at startup, every six hours, and on opening **Settings → About** when the last check is over 15 minutes old. A check that cannot reach the release server is retried with backoff, and About offers **Try again**. The daemon looks every hour, also without a window, and gets a new release ready in the background: it fetches what changed and tries it out on a copy of what is stored. With this off, cagents looks only when asked: by About's **Check for updates**, or when somebody chose to have a version here |
| `early_updates` | boolean | `false` | Also offers nightly versions of cagents, which are newer than the one everyone is offered and which few people have used yet. Set it with **Get nightly versions** under **Settings → About**, on each computer that is to have them: linked computers don't follow to a nightly. Turned off again, cagents keeps the version it has until a newer one is out for everyone |
| `update_providers_automatically` | boolean | `true` | Lets the daemon check enrolled provider CLIs at startup and every four hours. Run `cagents provider status` for the last result |
| `provider_cli_storage_limit_mib` | integer | `8192` | Capacity in MiB for published managed provider executables. An update that would exceed the limit is deferred. Lowering the limit preserves existing versions |
| `lsp_idle_timeout_seconds` | integer | `600` | Idle language-server lifetime after its final document closes (1 second to 7 days) |
| `lsp_max_sessions` | integer | `8` | Global language-server limit (1–64); idle servers are evicted in least recently used order, active documents are preserved |
| `language_servers` | array of tables | built-in list | See [Language servers](#language-servers). An empty list turns off language servers |
| `shortcut_defaults_revision` | integer | `12` | The revision of the built-in shortcut defaults the file's `[keyboard_shortcuts]` has been upgraded to. Written by cagents; a file without it is treated as revision `1`. See [Upgrading older settings files](#upgrading-older-settings-files) |
| `palette_recents` | array of strings | `[]` | What was last run from the command palette. Written by cagents |
| `preference_defaults_revision` | integer | `5` | The revision of the built-in preference defaults the file has been upgraded to. Written by cagents; a file without it is treated as revision `1`. See [Upgrading older settings files](#upgrading-older-settings-files) |
| `keyboard_shortcuts.*` | array of strings | shown above | See [Keyboard shortcuts](#keyboard-shortcuts) |
| `experiments.*` | boolean | absent (off) | Features still being worked out, turned on under **Settings → Experimental**. Each key names one experiment, such as `workspace_view` or `sidebar_checkouts`; turning one off removes its key. A key this version does not offer, from a newer version or a retired experiment, is kept and ignored. See [Experiments](experiments.md) |
| `new_agents.start_with` | string | `"last_used"` | `"fixed"` while a default is set for new chats, by **Make default** in a chat's model or permission menu. See [New chats](#new-chats) |
| `new_agents.made.models`, `new_agents.made.permission_modes` | arrays of strings | absent | The harnesses, by command, whose model and permission mode are defaults. When absent with `"fixed"`, as an older version leaves it, all of them are |
| `new_agents.harness` | string | absent | The agent new chats start on, by its command, such as `"claude"`: the default, or the one last used. A name this version doesn't know is ignored and kept |
| `new_agents.permission_modes.<harness>` | string | absent | The default permission mode of that harness's new chats, wherever they start. One that skips approvals and was made the default in a chat isn't here, and holds only for chats started in this computer's windows. When the table is absent with `"fixed"`, the modes in `chat_permission_modes` are taken into it |
| `chat_model_preferences.<harness>` | table | absent | The model (`model`) and reasoning effort (`reasoning`) that harness's new chats start with: the default, or the last chosen in one of its chats. A model the harness no longer lists starts on its default instead |
| `chat_permission_modes.<harness>` | string | absent | The permission mode last chosen in one of that harness's chats, as its picker names it, which its new chats start in unless they have a default. One the harness no longer offers, or that policy forbids, gives way to the nearest stricter one; see [New chats](#new-chats) |
| `notifications.enabled` | boolean | `true` | Enables desktop agent alerts |
| `notifications.success` | boolean | `true` | Alerts for explicit successful turn completion |
| `notifications.failure` | boolean | `true` | Alerts for failures and cancellations |
| `notifications.waiting` | boolean | `true` | Alerts when a supported provider needs attention |
| `notifications.while_focused` | boolean | `false` | Also alerts for the focused pane in a focused window |
| `notifications.review_requests` | boolean | `true` | Alerts for incoming GitHub review requests |

## New chats

A new chat starts with the agent, model, effort and permissions you used last.
**Make default** at the end of a chat's model or permission menu starts new
chats with that chat's choice instead, whatever you choose later. **Remove
default** in the same place goes back.

What you used last fills only a chat you can see before you send it. A default
also applies where nothing is shown first:

| Started from | Without a default | With a default |
| --- | --- | --- |
| A new chat in a window | what you used last | the default |
| The phone | what you used last, except permissions that let the agent edit or run commands without asking, which are left to the agent's own settings | the default |
| `cagents agent spawn` in your own shell | the agent's own settings; `--provider` must be named | the default, for what the command leaves out |
| **New session** for a comment on a candidate | the agent's own settings | the default |
| A window on another device | what you used last on this computer | the device's default, otherwise yours |

A default that skips approval checks holds only for chats you start in this
computer's windows. One chosen in the settings of an older version keeps
applying everywhere until you change it.

An agent another agent starts never uses either: it gets no more than the
permissions of the agent that started it. Automations and saved commands run
with what they were saved with, and a chat you go on with is not a new
chat.

When a chosen agent is off, missing or signed out, new chats start on another
one that works. A model that is no longer listed gives way to the agent's
default. A permission mode the agent can't start in gives way to the nearest
stricter one, never a freer one, and with none the chat waits for you to choose.
The chat and the command say so each time.

## Keyboard shortcuts

Each action takes a list of chords. A chord has one key and one or more
modifiers, joined by `+`. Names are case-insensitive.

- Modifiers: `Ctrl` (or `Control`), `Alt`, `Super` (or `Meta`), and `Shift`.
  Each chord needs `Ctrl`, `Alt`, or `Super`, except function keys, which can
  stand alone. `Shift` is optional.
- Keys: `A`-`Z`, `0`-`9`, `Left`, `Right`, `Up`, `Down`, `Tab`, `PageUp`, or
  `PageDown`, punctuation, or `F1`–`F12`. Use `Comma` and `Plus` for separator
  keys, for example `Ctrl+Comma`.
- No chord can appear twice, even under different actions.
- A chord you bind here is not passed to the program running in a pane, except
  for the [keys a terminal keeps](#keys-a-terminal-keeps).
  For that reason, bare `Ctrl+C`, `Ctrl+D`, `Ctrl+Z`, `Ctrl+S`, and `Ctrl+Q`
  cannot be bound. Versions with more modifiers, such as `Ctrl+Shift+C`, can
  be bound. Other keys a shell uses, such as `Ctrl+K` and `Alt` with a letter
  or arrow, can be bound but then no longer reach a terminal.
  The defaults bind **Ctrl+W** and **Ctrl+Shift+W** to close the focused pane, **Alt+Q** and
  **Alt+R** to move to the previous and next pane, **Alt+W** to cycle pane
  width, **Alt+I** to toggle the inspector, **Alt+Shift+I** to show or hide every
  pane's inspector at once, **Alt+A** to show only projects
  needing attention, **Alt+Shift+A** and **Alt+Shift+Z** to go to the next and
  previous agent waiting, failed, out of usage, unknown outcome or unread, and **Ctrl+T** to create a native
  thread tab.
- `find_in_pane` (**Ctrl+F**) finds in the focused editor, chat transcript or
  terminal scrollback, and searches projects from a pane without Find.
  `search_projects` (**Ctrl+Shift+F**) searches projects.
  File and hunk navigation also works in local diff panes. Viewed-file commands
  act only in a pull request pane. The chords reach terminals outside that scope.
- `chat_account`, `chat_model`, and `chat_permissions` apply only to the
  focused native chat. `chat_account`'s **Ctrl+E** opens the account
  picker, or, where the agent has one account, shows that account in the
  status bar; a terminal keeps it as end of line. Account selection is available
  before the chat starts. Up/Down or Tab/Shift+Tab choose an account
  or permission mode, and Enter confirms it. The model picker, and an account picker listing more
  than three accounts, accept a search followed by Enter.
- **Ctrl+A**, **Ctrl+Z**, **Ctrl+Shift+Z** and **Ctrl+Y** go to a focused
  text field or editor first, as Select All, undo and redo, even when an
  action is bound to them; the action runs only when nothing there takes the
  chord. A text field in the sidebar or an inspector always keeps them.
- In a text field in the sidebar or an inspector, `find_in_pane` searches
  projects rather than the pane.
- `new_terminal`, `close_focused_column`, `search_projects`,
  `previous_column`, and `next_column` need at least one chord. The rest
  including the command palette, pane actions and the six `review_*` actions
  can be empty lists (`[]`), which leaves
  them unbound.

### Keys a terminal keeps

While a terminal has focus and `terminal_keeps_shell_keys` is `true`, these
default chords go to the program in it: `Ctrl+W`, `Ctrl+F`, `Ctrl+T`, `F2`,
`Alt+R` and `Alt+1` through `Alt+9`. On macOS that is only `F2`, as the other
defaults use `Cmd`.

- An action keeps acting on its other default chords: `Ctrl+Shift+W` closes the
  terminal, `Ctrl+Shift+N` starts a chat and `Ctrl+PageDown` goes to the next
  pane.
- `Ctrl+Shift+F` finds in the terminal instead of searching projects, unless
  you changed `find_in_pane` or chose `Ctrl+Shift+F` for something yourself.
- An action whose chords you changed acts on all of them in a terminal too. To
  close terminals with `Ctrl+W` and leave the other keys to them, set
  `close_focused_column = ["Ctrl+W"]`.

## Inspector width

A pane gives its inspector 30% of its width, but at least 240 pixels and at
most `inspector_width`, so a narrow pane has a narrow inspector. A docked
inspector always leaves its pane's content 400 pixels, and one floating over a
pane too narrow to dock it is 300 wide.

Dragging an inspector's edge sets its width in panes of about that size only. In
a wide pane that is `inspector_width`, also in **Settings → Inspector**. The
widths for narrower panes are kept here, each from `200.0` through `480.0` and
absent until you drag one there:

```toml
inspector_width = 380.0

[inspector_fit]
narrow_width = 220.0    # panes up to 800 pixels wide
medium_width = 260.0    # about 1000 pixels
wide_width = 320.0      # about 1270 pixels
wider_width = 350.0     # about 1600 pixels
floating_width = 280.0  # floating over a pane too narrow to dock it
```

A pane between two of these sizes gets a width between theirs, and one 1900
pixels or wider gets `inspector_width`. Double-clicking the edge removes what
was chosen for panes of that size. Lowering the width in Settings also narrows
the inspectors dragged wider than it, while a later drag can go past it in a
narrower pane.

## Terminal themes

There are 25 dark and light terminal presets. The values are `"dark"`,
`"light"`, `"solarized_dark"`, `"solarized_light"`, `"dracula"`,
`"catppuccin_mocha"`, `"catppuccin_macchiato"`, `"catppuccin_frappe"`,
`"catppuccin_latte"`, `"nord"`, `"gruvbox_dark"`, `"gruvbox_light"`,
`"tokyo_night"`, `"tokyo_night_storm"`, `"tokyo_night_day"`, `"rose_pine"`,
`"rose_pine_moon"`, `"rose_pine_dawn"`, `"kanagawa_wave"`, `"kanagawa_lotus"`,
`"one_dark"`, `"github_dark"`, `"github_light"`, `"everforest_dark"`, and
`"everforest_light"`. Choose one under **Settings → Terminal → Color theme**.

To make your own palette:

1. Add a `[custom_terminal_theme]` table after the top-level keys.
2. Choose **Custom** in the terminal color theme dropdown.

cagents keeps this table when you switch to a preset. On load, this table
replaces any palette stored under `terminal_theme`, so editing the table
updates an active custom theme.

The table rules:

- Colors use `#RRGGBB`.
- `ansi` has exactly 16 colors: normal colors 0-7, then bright colors 8-15.
- `light` is optional and defaults to `false`. It tells terminal programs
  whether the palette is light or dark.
- Colors that programs set themselves, with truecolor or OSC palette changes,
  take precedence over this palette.

```toml
[custom_terminal_theme]
foreground = "#d8d8d8"
background = "#101010"
cursor = "#ffffff"
light = false
ansi = [
  "#3b4252", "#bf616a", "#a3be8c", "#ebcb8b",
  "#81a1c1", "#b48ead", "#88c0d0", "#e5e9f0",
  "#4c566a", "#d08770", "#b1d196", "#f0d399",
  "#8fbcdb", "#c5a0c0", "#93ccdc", "#eceff4",
]
```

## Language servers

Language servers are shared by workspace root. Rust selects the outermost Cargo
workspace (or nearest Cargo package); JavaScript and TypeScript recognize npm
workspaces, `pnpm-workspace.yaml`, and TypeScript project references. Discovery
runs off the UI thread. The inspector lists live servers and their cached process
RSS, refreshed in the background; RSS describes the server process, excluding its
children. Closing the last document arms the idle timeout. Worktree removal
retires its servers immediately; removals outside the app are detected within
five seconds. When all slots have active documents, opening a new server reports
the limit instead of evicting a server in use. Set the two scalar options before
any TOML table headers.

`language_servers` lists external Language Server Protocol (LSP) servers for
the native editor. If the key is missing, cagents uses this built-in list. If
the key is present, its list replaces the built-in one entirely; the two are
not merged. `language_servers = []` turns off language servers.

| id | Command | Extensions |
| --- | --- | --- |
| `rust-analyzer` | `rust-analyzer` | `rs` |
| `pyright` | `pyright-langserver --stdio` | `py` |
| `typescript-language-server` | `typescript-language-server --stdio` | `js`, `mjs`, `cjs`, `jsx`, `ts`, `mts`, `cts`, `tsx` |
| `gopls` | `gopls` | `go` |
| `clangd` | `clangd` | `c`, `h`, `cc`, `cpp`, `cxx`, `hh`, `hpp`, `hxx` |
| `lua-language-server` | `lua-language-server` | `lua` |
| `bash-language-server` | `bash-language-server start` | `sh`, `bash` |

A server entry has these fields:

- `id`: a unique name that is not empty.
- `command`: an argument list, not a shell command line. Its first item names
  the executable. A plain name is looked up on `PATH`. A name that contains `/`
  is treated as a path.
- `languages`: one or more tables. Each has an LSP `language_id` and at least
  one `extensions` value. Write extensions in lowercase without the leading
  dot. When cagents matches a file, the case of the file's extension does not
  matter.
- `root_markers` (optional): relative paths that mark a project root, such as
  `Cargo.toml`. They cannot contain empty, `.`, or `..` path components. To
  find a file's project root, cagents checks its ancestors up to the worktree
  root on a background worker. Rust files prefer the topmost Cargo workspace;
  JavaScript and TypeScript files prefer an npm/pnpm workspace or TypeScript
  project-reference root. Otherwise the nearest marker wins. With no marker,
  the worktree root is used. Documents can also join an existing ancestor
  server in the same worktree.
- `initialization_options` (optional): server-specific JSON-compatible TOML data,
  sent in the first `initialize` request before workspace loading. It is limited
  to 1 MiB of encoded JSON. For example, `initialization_options = { checkOnSave = false }`
  configures rust-analyzer startup; supported keys depend on the server.

An extension can belong to only one server.

```toml
[[language_servers]]
id = "rust-analyzer"
command = ["rust-analyzer"]
root_markers = ["Cargo.toml", "rust-project.json", ".git"]

[[language_servers.languages]]
language_id = "rust"
extensions = ["rs"]
```

`[[language_servers]]` headers can appear before or after
`[keyboard_shortcuts]`. The inline `language_servers = []` must come before
every table header.

## Upgrading older settings files

cagents upgrades version 1 and version 2 files when it loads them. It writes
them back as version 3 the next time it saves.

- **Version 1:** a `sidebar_width` from 180 through 480 is clamped to the
  current range of 180 through 420. Other values are kept as written.
- **Version 2:** these files get the default `inspector_width` and the built-in
  language servers. A shortcut written as a single string becomes a list with
  one chord.
- **Old scroll key:** early version 3 files set lines per notch with an integer
  `terminal_scroll_speed`. If `terminal_scroll_size` is missing, that value is
  moved to `terminal_scroll_size`, and an old value of `1` becomes the new
  default of `2`.
- **One new pane width:** earlier files kept a separate
  `default_native_pane_fraction` for new chat, review and file panes. A value
  other than the default `0.5` replaces `default_column_fraction`, which now
  sizes every new pane; the old key is then dropped.
- **Renamed shortcut:** a `new_thread` shortcut, the name used before channels
  were named, is read as `new_channel`. If both names are present,
  `new_channel` is used.
- **New shortcut defaults:** a file without `shortcut_defaults_revision` was
  written against the first defaults. Each action still bound to exactly its
  old default, in any order or spelling, moves to the current one:

  | Action | Old default | Current default |
  | --- | --- | --- |
  | `new_terminal` | `Ctrl+T` | `Ctrl+Shift+T` |
  | `new_channel` | `Alt+G` | `Ctrl+Shift+G` |
  | `clone_pane` | `Alt+E` | `Ctrl+Shift+D` |
  | `close_focused_column` | `Ctrl+Shift+W` (revisions 2–3), `Ctrl+W` (revisions 1 and 4–10) | `Ctrl+W`, `Ctrl+Shift+W` |
  | `previous_column` | `Alt+Q`, `Alt+Left`; `Ctrl+PageUp` (revisions 2–6) | `Alt+Q`, `Ctrl+PageUp` |
  | `next_column` | `Alt+W`, `Alt+Right`; `Ctrl+PageDown` (revisions 2–6) | `Alt+R`, `Ctrl+PageDown` |
  | `cycle_pane_width` | `Alt+R` (revisions 1 and 4–6), `Ctrl+Shift+R` (revisions 2–3), `Alt+Shift+R` (revision 7) | `Alt+W` |
  | `chat_account` | `Ctrl+Shift+A` (revisions 1–7), `Ctrl+U` (revision 8), `Ctrl+A` (revision 9) | `Ctrl+E` |
  | `toggle_inspector` | `Ctrl+Shift+I` (revisions 1–7) | `Alt+I` |
  | `new_native_thread` | `Ctrl+Shift+N` | `Ctrl+T`, `Ctrl+Shift+N` |
  | `review_next_change` | `Alt+J` (revisions 1–11) | `Alt+J`, `F7` |
  | `review_previous_change` | `Alt+K` (revisions 1–11) | `Alt+K`, `Shift+F7` |

  An action the table leaves out counts as on its old default. A version-2
  file that spells `previous_column` as `"Alt+Q"` or `next_column` as
  `"Alt+W"`, the defaults before chord lists, moves too. An action you
  changed, extended, or emptied keeps your chords. A new chord
  another action already uses is not taken from it; if that leaves an action
  with no new chord, it keeps its old default. The next save records
  `shortcut_defaults_revision = 12`, after which an old default you choose
  again is kept.
- **New preference defaults:** a file at an older `preference_defaults_revision`
  (one without it is at revision 1) may hold a preference cagents wrote out
  rather than one you chose, so a value matching a default a later revision
  changed takes the new default. `focus_follows_mouse = false`, the default
  before revision 2, becomes `true`. `sidebar_worktrees = "grouped"`, the
  default before revision 3, becomes `"hidden"`; `"expanded"` is kept.
  `context_usage_display = "left"`, the default before revision 4, becomes
  `"used"`. Before revision 5 the Candidates view shared
  `work_pull_request_filter`, so `"without"` there is copied to
  `candidates_pull_request_filter`. The next save records
  `preference_defaults_revision = 5`, after which an old default chosen again
  is kept.
- **Newer shortcuts:** a `[keyboard_shortcuts]` table that lacks a newer action
  gets its default chord. These actions are `new_channel` (Ctrl+Shift+G),
  `clone_pane` (Ctrl+Shift+D), `cycle_pane_width` (Alt+W),
  `previous_workspace` (Alt+Shift+Tab), `next_workspace` (Alt+Tab),
  `review_toggle_viewed` (Alt+V), `review_next_file` (Alt+Down),
  `review_previous_file` (Alt+Up), `review_next_unviewed` (Alt+Shift+Down),
  `review_next_change` (Alt+J, F7), `review_previous_change` (Alt+K, Shift+F7),
  `fit_panes` (Alt+Shift+W), `toggle_tab_focus` (Ctrl+Shift+M),
  `next_decision` (Alt+Shift+A), `previous_decision` (Alt+Shift+Z),
  `quick_chat` (Ctrl+Shift+A), `go_back` (Alt+Left), `go_forward` (Alt+Right),
  `go_to_line` (Ctrl+G), `search_files` (Ctrl+Alt+F),
  `review_next_pull_request` (Alt+PageDown), and
  `review_previous_pull_request` (Alt+PageUp). If another action already uses
  that chord, the existing binding is kept and the new action stays unbound
  (`[]`) until you give it a free chord.
- **Your bindings:** any binding you set yourself is kept, including an empty
  list. A conflicting binding that you set yourself is still an error.

In the Settings pane, text fields save valid edits after a short pause.
Leaving or closing the pane also applies valid pending edits. Invalid fields
and disk-write failures stay on screen as errors. Your existing preferences,
such as an `"application"` cursor, are kept and are not replaced by newer
defaults.

## Migrating from settings.json

cagents migrates a `settings.json` in the same directory only when
`settings.toml` does not exist. The JSON file must use schema version 1. Every
field is optional, and unknown fields are rejected. cagents checks the JSON,
writes and syncs the TOML file, and then tries to delete the JSON file. If
deletion fails, the JSON file stays and is ignored. An existing TOML file
always takes precedence. If the TOML file is malformed, cagents reports the
error and does not fall back to the JSON file.

## File safety

- cagents sets the configuration directory to mode `0700` and the settings file
  to mode `0600`.
- Both must be owned by the effective user.
- If any component of the path is a symbolic link, cagents rejects the path. A
  `settings.toml` linked from a dotfiles repository is therefore not read, at a
  start or while windows are open; keep the file itself there.
- Saves write a temporary file and rename it into place.
- A `settings.toml.lock` file keeps separate windows from saving at the same
  time.

## Default shell

New terminal panes use a default shell. So does `cagents terminal spawn` when
you give it no command. cagents tries these in order and uses the first one
that is an absolute path to an executable file:

1. The shell in the effective user's passwd entry.
2. `SHELL`.
3. `/bin/sh`.

This lookup applies only when cagents creates a new default terminal.
Explicit CLI commands and launch recipes restored from saved sessions run
unchanged.

## Merged worktree notices and ignored files

Settings → Notifications → **Tell me when a merged worktree still has my files**
shows a notice, while a
window is open, when a GitHub worktree's exact current commit is merged,
including while chats, terminals or editors are open in it. The notice names what deleting the worktree would
discard: uncommitted changes and ignored user files such as `.env`. When the
ignored-file check cannot finish, the notice says so instead of reporting
nothing. Each merged worktree is noticed once per app launch.

The notice never deletes anything. To remove a worktree, choose **Delete
worktree** from its row's right-click menu in Candidates and confirm; the branch is
retained. To have finished ones deleted without being asked, turn on
[Delete finished worktrees](user-guide.md#delete-finished-worktrees-by-themselves).
The option is saved as
`notify_merged_worktrees`; a value saved under its earlier name,
`auto_delete_merged_worktrees`, carries over.

For a check that runs with no window open, have an automation
[run when a pull request merges](user-guide.md#automations-that-run-when-a-pull-request-merges).

The notice's ignored-file inventory skips the default disposable-directory names
`node_modules`, `target`, `dist`, `build`, `.venv`, `__pycache__`,
`.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.tox`, `.gradle`, `.next`,
`.nuxt`, `.svelte-kit`, `.turbo`, `.parcel-cache` and `coverage`. A directory
name matches at any depth, including its nested contents, but only where Git
ignores the directory as a whole. With only `.env` in `.gitignore`, `build/.env`
is reported. A regular file with a listed name is reported too, and so is other
ignored content, such as `.env`. `.pyc` files in `__pycache__` are left out.

`cagents work rm --landed` reads this list too, and is stricter. It leaves a
worktree with any ignored file or folder except:

- a listed directory that Git ignores as a whole
- a listed directory that ignores itself, with a `.gitignore` of only `*`, as
  virtual environments do
- `.pyc` files directly in a `__pycache__`

An ignored folder by any other name keeps the worktree, whatever is in it. This
repository's `mise run prune:worktrees` reads the list as well. The list never
deletes anything by itself.

There is no settings control for this list. To change it for one clone, set its
clone-local Git configuration, which its linked worktrees share:

```sh
git config --local cagents.cleanupDisposableDirectories '["node_modules","target"]'
```

While a clone has no list of its own, the automatic
[deletion of finished worktrees](user-guide.md#delete-finished-worktrees-by-themselves)
also wants to see that a tool made each `build`, `coverage`, `dist` and `target`
folder. `mise run prune:worktrees` asks the same of `build`, `coverage` and
`dist`. Once you set the list, the names in it are enough. It replaces the whole
default list: with only `dist` in it, `node_modules` counts as your own files and
keeps the worktree.

An empty array treats every ignored directory as user data. Values must be
simple directory names, with no slashes, traversal components or control
characters.
