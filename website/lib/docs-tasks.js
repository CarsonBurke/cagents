// What people come to the docs to do, for the docs' front page and for search.
// `to` names a heading of a guide in docs/ the way the guides link to each
// other, so a heading that goes away or a page that moves can't leave a dead
// link: the build resolves each one and fails when it leads nowhere.
//
// `words` are other ways people ask for the same thing. Search weighs them,
// and the titles, well above the words of the guides' text.
export const TASKS = [
  {
    name: "Start",
    tasks: [
      { title: "Open a project", to: "user-guide.md#open-a-project-or-folder", words: "add a project folder repository repo clone directory new project" },
      { title: "Start a conversation", to: "user-guide.md#native-agent-chat", words: "start new chat conversation talk to agent run claude code codex" },
      { title: "Add an account or sign in", to: "account-configuration.md", words: "log in login sign in to claude codex chatgpt add another account second subscription" },
      { title: "Continue an earlier conversation", to: "user-guide.md#resume-a-saved-conversation", words: "resume conversation session history old previous conversations find lost chat" },
      { title: "Update cagents", to: "installation.md#updating", words: "update upgrade new version latest release" },
    ],
  },
  {
    name: "Work with agents",
    tasks: [
      { title: "Answer a permission request", to: "user-guide.md#permissions-and-approvals-in-a-chat", words: "approve approval permission allow deny mode bypass yolo ask before edits" },
      { title: "Stop or redirect an agent", to: "user-guide.md#send-messages-while-an-agent-works", words: "stop interrupt cancel an agent steer queue message while working" },
      { title: "Attach an image or file", to: "user-guide.md#copy-find-and-attach-in-a-chat", words: "attach image screenshot file paste drop upload copy text" },
      { title: "Run a prompt on a schedule", to: "user-guide.md#scheduled-automations", words: "schedule prompt cron automation daily recurring" },
      { title: "Get alerts on my desktop or phone", to: "notifications.md", words: "notification notifications alert sound phone mobile push" },
    ],
  },
  {
    name: "Work on code",
    tasks: [
      { title: "Work on several things at once", to: "user-guide.md#worktrees", words: "create new worktree branch parallel agents at the same time" },
      { title: "Commit and push changes", to: "user-guide.md#stage-commit-and-push", words: "commit push stage diff see changes git publish branch" },
      { title: "Review a pull request", to: "user-guide.md#pull-request-review", words: "review pull request pr github code review approve" },
      { title: "Delete a worktree", to: "user-guide.md#removing-a-worktree", words: "delete remove clean up worktree discard" },
      { title: "Work on another computer over SSH", to: "devices.md", words: "connect remote server ssh machine device vm" },
    ],
  },
  {
    name: "Fix or change something",
    tasks: [
      { title: "Fix an agent that isn't found or won't start", to: "getting-started.md#if-something-goes-wrong", words: "agent not starting not found not installed missing not signed in cagents app won't open doesn't start nothing happens" },
      { title: "Fix a daemon that stopped replying", to: "user-guide.md#if-the-daemon-stops-replying", words: "daemon not running not responding disconnected restart daemon frozen stuck" },
      { title: "Report a crash", to: "diagnostics.md", words: "crash crashed bug report issue logs log file error" },
      { title: "Find a keyboard shortcut", to: "user-guide.md#navigation", words: "keyboard shortcuts keys hotkeys keybindings" },
      { title: "Change the theme or text size", to: "user-guide.md#settings", words: "change theme dark light mode colors font size appearance zoom" },
    ],
  },
];

// More headings with the words people use for them.
export const SEARCH_WORDS = {
  "installation.md#uninstall-or-purge": "uninstall remove delete cagents",
  "installation.md#install-on-apple-silicon-macos": "macos mac install blocked open anyway cannot be opened unidentified developer malware dmg apple",
  "installation.md#linux-appimage": "appimage linux install fuse ubuntu fedora arch",
  "installation.md#requirements": "requirements supported windows x11 wayland intel mac which systems",
  "user-guide.md#open-terminals-chats-and-other-panes": "split pane side by side new terminal tab",
  "user-guide.md#change-how-wide-panes-are": "pane width resize split wider narrower",
  "user-guide.md#default-keyboard-shortcuts": "keyboard shortcuts keys hotkeys list mac cmd",
  "user-guide.md#account-usage-in-the-window": "usage limit reached left quota rate limit resets",
  "account-configuration.md#choosing-defaults-from-the-cli": "switch account default account change account",
  "account-configuration.md#using-a-usage-reset": "usage limit reached reset quota",
  "user-guide.md#dictation": "dictation voice speech microphone talk speak",
  "user-guide.md#updating-provider-clis": "update claude code codex version agent cli",
  "user-guide.md#keep-and-back-up-conversation-history": "backup back up export history where are conversations stored",
  "user-guide.md#windows": "new window second window multiple monitors",
  "user-guide.md#switching-between-terminal-and-chat": "terminal chat switch tui native",
  "user-guide.md#close-a-terminal": "close kill terminal quit process",
  "user-guide.md#messages-branches-and-child-agents": "subagents fork branch conversation",
  "user-guide.md#find-and-replace-in-a-file": "find replace search in file editor",
  "worktree-setup.md": "copy env file into worktree install dependencies npm install new worktree setup",
  "configuration.md#files-and-directories": "where are files settings stored data directory config location",
  "configuration.md#keyboard-shortcuts": "change customize rebind keyboard shortcut",
  "configuration.md#terminal-themes": "terminal theme colors",
  "daemon.md#starting-at-boot": "start at boot autostart login startup",
};
