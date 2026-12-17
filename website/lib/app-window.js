// The cagents window in HTML, as the home page draws it: once per theme in
// the theme showcase, and once in the hero, where the reader can click
// through it. Everything here is the app's own vocabulary: its icons (from
// crates/cagents-ui-kit/src/icons, sprited by themes.js), its permission
// modes' names (src/chat/permission_mode.rs), its title bar controls
// (crates/cagents-ui/src/app/chrome_ui.rs) and its sidebar states
// (crates/cagents-ui-kit/src/sidebar/attention.rs).
import { escapeHtml } from "./html.js";

export const ICONS = [
  "claude", "codex", "antigravity", "muse", "omp", "settings", "alarm", "board", "sidebar", "worktree", "command",
  "draft-pull-request", "split-panel", "search", "plus", "check", "chevron-down", "chevron-right", "chevron-up",
  "attention", "microphone", "terminal", "close", "diff", "plan", "permission", "question", "waiting", "avatar",
  "phone", "chat", "stop", "minus", "utilities", "changes", "window-minimize", "window-maximize", "window-close",
];

export const i = (name, className = "") => `<svg class="i${className ? ` ${className}` : ""}" aria-hidden="true"><use href="#app-icon-${name}" /></svg>`;
// Every gauge sweeps in the accent, as the app draws a healthy one
// (gauge.rs's budget_radial).
const ring = (value) => `<span class="a-ring" style="--v:${value}" aria-hidden="true"></span>`;
const badge = (count) => `<span class="a-badge">${count}</span>`;

// What a sidebar row or tab shows after its title, as the app draws it: a
// spinner while an agent works, an accent count of unread turns, and a
// warning-toned mark for what a waiting agent needs (attention.rs).
const WAITING = {
  permission: ["permission", "waiting for approval"],
  plan: ["plan", "waiting for plan review"],
  question: ["question", "waiting for an answer"],
};
function status(state = {}) {
  if (state.working) return { html: `<span class="a-spin" aria-hidden="true"></span>`, said: "working" };
  if (state.waiting) {
    const [icon, said] = WAITING[state.waiting];
    return { html: `<span class="a-ask">${i(icon)}</span>`, said };
  }
  if (state.unread) return { html: badge(state.unread), said: `${state.unread} unread` };
  return { html: "", said: "" };
}

// The providers' models and permission modes, as the composer's pickers
// list them. A provider without its own list falls back to Claude's modes,
// as permission_mode.rs's generic names do.
export const PROVIDERS = {
  claude: {
    name: "Claude Code",
    models: [["Opus 5.5", "Most capable, for complex work"], ["Sonnet 5.5", "Fast and capable for everyday tasks"], ["Haiku 5.5", "Fastest, for quick answers"]],
    modes: [
      ["Ask before edits", "Review tool requests before allowing them"],
      ["Auto-accept edits", "Allow file edits; review other tool requests"],
      ["Plan", "Explore and plan before making changes"],
      ["YOLO", "Skip approval checks"],
    ],
  },
  codex: {
    name: "Codex",
    models: [["GPT-6.1 Sol", "Frontier model for coding"], ["GPT-6.1 Sol mini", "Smaller and faster"]],
    modes: [
      ["Read only", "Read files without changing the workspace"],
      ["Workspace write", "Allow changes inside the workspace"],
      ["Full access", "No sandbox; ask only when the agent requests approval"],
    ],
  },
  antigravity: {
    name: "Antigravity",
    models: [["Claude Sonnet 5.5", "Through Antigravity"], ["GPT-6.1 Sol", "Through Antigravity"]],
    modes: [
      ["Ask before edits", "Ask before edits and commands"],
      ["Auto-accept edits", "Approve file edits in the workspace without asking"],
      ["Always proceed", "Run every action without asking for approval"],
    ],
  },
  muse: {
    name: "Muse",
    models: [["Default model", "The model Muse is set to use"]],
    modes: [
      ["Ask before unmatched", "Ask for approval when no permission rule covers the action"],
      ["Ask on request", "Ask for approval only when the action requires it"],
      ["Allow all", "Run every action without asking for approval"],
    ],
  },
  omp: {
    name: "Oh My Pi",
    models: [["Default model", "The model Oh My Pi is set to use"]],
    modes: [["Ask before edits", "Review tool requests before allowing them"], ["YOLO", "Skip approval checks"]],
  },
};

// The accounts the reader has signed in, with their plan and allowance
// windows, named as each provider reports them: the status bar shows one chip
// per provider, and the composer the account its chat runs on.
export const ACCOUNTS = {
  work: { provider: "claude", name: "Work", plan: "Team", windows: [["Session", 0.41, "Resets in 2h 14m · 16:30"], ["Weekly", 0.59, "Resets in 2d 19h · Thu 09:00"], ["Weekly · Opus", 0.72, "Resets in 2d 19h · Thu 09:00"]] },
  personal: { provider: "claude", name: "Personal", plan: "Max", windows: [["Session", 0.88, "Resets in 4h 02m · 18:18"], ["Weekly", 0.81, "Resets in 5d 3h · Sun 17:00"]] },
  chatgpt: { provider: "codex", name: "ChatGPT", plan: "Pro", windows: [["5h window", 0.92, "Resets in 1h 40m · 15:56"], ["Weekly", 0.65, "Resets in 3d 21h · Fri 11:00"]] },
  google: { provider: "antigravity", name: "Google", plan: "Pro", windows: [["Claude and GPT models · 5-hour", 0.86, "Resets in 2h 59m · 17:15"]] },
  muse: { provider: "muse", name: "Muse", windows: [] },
  omp: { provider: "omp", name: "Oh My Pi", windows: [] },
};

// The share left of an account's tightest window, if it reports any.
const headroom = (account) => (account.windows.length ? Math.min(...account.windows.map(([, remaining]) => remaining)) : undefined);
const gauge = (account) => (headroom(account) === undefined ? "" : ring(headroom(account)));

const left = (fraction) => `${Math.round(fraction * 100)}% left`;

// A picker button and the menu it opens. The menu is the app's: a list of
// choices, the current one checked, hovered and focused ones filled.
function picker(kind, label, options, current, { icon = "", className = "" } = {}) {
  const items = options.map(([name, detail], index) => `
          <button type="button" role="menuitemradio" aria-checked="${index === current}" tabindex="-1" data-value="${escapeHtml(name)}"><span><b>${escapeHtml(name)}</b><small>${escapeHtml(detail)}</small></span>${i("check", "a-tick")}</button>`).join("");
  return `<span class="a-pick${className ? ` ${className}` : ""}"><button type="button" class="a-chip" aria-haspopup="menu" aria-expanded="false" aria-label="${escapeHtml(label)}: ${escapeHtml(options[current][0])}" data-menu="${kind}">${icon}<span class="a-chip-text">${escapeHtml(options[current][0])}</span>${i("chevron-down", "a-dim")}</button>
        <div class="a-menu" role="menu" aria-label="${escapeHtml(label)}" hidden><p class="a-menu-head" aria-hidden="true">${escapeHtml(label)}</p>${items}
        </div></span>`;
}

// One allowance window: its name, a bar of what's left, and when it resets.
const allowance = ([name, remaining, resets]) => `
          <div class="a-allowance"><span><b>${escapeHtml(name)}</b><span>${left(remaining)}</span></span><span class="a-bar" style="--v:${remaining}"></span><small>${escapeHtml(resets)}</small></div>`;

// A status bar chip and the account details it opens: the provider, the
// account and its plan, then each window. An account named for its provider
// is said once.
function accountChip(key, { interactive }) {
  const account = ACCOUNTS[key];
  const provider = PROVIDERS[account.provider].name;
  const owner = account.name === provider ? provider : `${provider}, ${account.name}`;
  // The chip states the window nearest its limit, with when it resets.
  const tightest = account.windows.reduce((low, window) => (window[1] < low[1] ? window : low), account.windows[0]);
  const text = tightest ? `${left(tightest[1])} · ${tightest[2].replace(/^Resets in (.*?) ·.*/, "$1")}` : "Limits not reported";
  const label = `${owner}: ${text}`;
  const inner = `${i(account.provider)}${gauge(account)}<span>${escapeHtml(text)}</span>`;
  if (!interactive) return `<span class="a-stat">${inner}</span>`;
  return `<span class="a-pick a-up"><button type="button" class="a-stat" aria-haspopup="dialog" aria-expanded="false" aria-label="${escapeHtml(label)}" data-menu="account">${inner}</button>
        <div class="a-menu a-account" role="dialog" aria-label="${escapeHtml(`${owner} allowance`)}" tabindex="-1" hidden>
          <p class="a-account-head">${i(account.provider)}<span><b>${escapeHtml(provider)}</b>${account.name === provider ? "" : `<small>${escapeHtml(account.name)}</small>`}</span>${account.plan ? `<span class="a-tier">${escapeHtml(account.plan)}</span>` : ""}</p>${account.windows.length ? account.windows.map(allowance).join("") : `<p class="a-dim">${escapeHtml(PROVIDERS[account.provider].name)} does not report its usage limits.</p>`}
        </div></span>`;
}

// A chat pane's composer (chat_ui/view.rs): the message box, with Stop
// while the agent works, then the account it runs on, its model, its
// permission mode and how much context is left. The app's footer doesn't
// name the branch. A started chat keeps its account, so only a draft offers
// a choice of them.
function composer(pane, { interactive }) {
  const provider = PROVIDERS[pane.provider];
  const account = ACCOUNTS[pane.account];
  const model = Math.max(0, provider.models.findIndex(([name]) => name === pane.model));
  const mode = Math.max(0, provider.modes.findIndex(([name]) => name === pane.mode));
  const stop = pane.working ? `<span class="a-stop">${i("stop")}</span>` : "";
  const box = `<div class="a-input">${i("plus", "a-dim")}<span>${pane.working ? "Steer this turn" : "Message"}</span>${stop}${i("microphone", "a-dim")}</div>`;
  // The account's tightest allowance stands where its avatar would; one
  // that reports none keeps the avatar. A split pane cuts the name short
  // before the model or permission mode gives up any room.
  const owner = `<span class="a-who">${headroom(account) === undefined ? i("avatar") : gauge(account)}<span class="a-owner">${escapeHtml(account.name)}</span></span>`;
  const context = `<span class="a-context">${ring(pane.context)}<span>${left(pane.context)}</span></span>`;
  if (!interactive) {
    return `<div class="a-composer">${box}
        <div class="a-chips">${owner}<span class="a-right">${i(pane.provider)}${escapeHtml(provider.models[model][0])} ${i("chevron-down", "a-dim")}</span><span>${escapeHtml(provider.modes[mode][0])} ${i("chevron-down", "a-dim")}</span>${context}</div></div>`;
  }
  return `<div class="a-composer">${box}
        <div class="a-chips">${owner}${picker("model", "Model", provider.models, model, { icon: i(pane.provider), className: "a-right" })}${picker("mode", "Permissions", provider.modes, mode)}${context}</div></div>`;
}

// The plan a chat works to, pinned above its transcript (plan_view): the
// step in hand pointed at in the accent, the rest quiet.
const MARKERS = { done: i("check"), now: i("chevron-right", "a-now"), todo: i("minus") };
function pinnedPlan(steps) {
  if (!steps) return "";
  const done = steps.filter(([state]) => state === "done").length;
  return `<div class="a-plan"><small>Plan · ${done} of ${steps.length} done</small>${steps.map(([state, text]) => `<div class="a-step${state === "now" ? " a-step-now" : ""}">${MARKERS[state]}<span>${escapeHtml(text)}</span></div>`).join("")}</div>`;
}

// What a chat does once its request is answered, kept in a template per
// answer until main.js plays it: the transcript that follows, whether the
// agent works on, the permission mode it moves to and the plan it pins.
function outcomesHtml(outcomes = {}) {
  return Object.entries(outcomes).map(([answer, { body, working = false, mode = "", plan }]) =>
    `<template data-answer="${escapeHtml(answer)}" data-working="${working}" data-mode="${escapeHtml(mode)}">${pinnedPlan(plan)}${body.join("\n")}</template>`).join("");
}

function paneHtml(pane, options) {
  if (pane.kind === "terminal") return `<section class="a-pane a-term"><pre>${pane.body}</pre></section>`;
  // Only the hero's answers are buttons; the showcase's window is a picture.
  const body = options.interactive && pane.outcomes
    ? pane.body.replace(/<span class="(a-button[^"]*)" data-answer="([^"]*)">/g, '<button type="button" class="$1" data-answer="$2">').replace(/(data-answer="[^"]*">[^<]*)<\/span>/g, "$1</button>")
    : pane.body;
  return `<section class="a-pane a-chat">${pinnedPlan(pane.plan)}<div class="a-scroll">${body}</div>${options.interactive ? outcomesHtml(pane.outcomes) : ""}${composer(pane, options)}</section>`;
}

const tabLabel = (pane) => (pane.kind === "terminal" ? i("terminal") : i(pane.provider));

function tabsHtml(channel, focus, { interactive }) {
  return channel.panes.map((pane, index) => {
    const on = index === focus;
    const { html, said } = status(pane.state);
    // The focused chat's tab switches it to a terminal; the close mark shows
    // on the focused tab and the one under the pointer (chrome_ui.rs).
    const ends = `${pane.kind === "chat" ? i("terminal", "a-dim a-switch") : ""}${i("close", "a-dim a-close")}`;
    const inner = `${tabLabel(pane)}<span class="a-title">${escapeHtml(pane.tab)}</span>${html}${on || interactive ? ends : ""}`;
    if (!interactive) return `<span class="a-tab${on ? " a-tab-on" : ""}">${inner}</span>`;
    return `<button type="button" class="a-tab${on ? " a-tab-on" : ""}" data-pane="${index}"${on ? ` aria-current="true"` : ""} aria-label="${escapeHtml(pane.tab)}${said ? `, ${said}` : ""}">${inner}</button>`;
  }).join("");
}

function rowHtml(key, channel, selected, { interactive }) {
  const lead = channel.panes.find((pane) => pane.kind === "chat");
  const icon = channel.icon ?? (lead ? lead.provider : "terminal");
  // The badge counts the channel's agents and plain terminals (members.rs).
  const members = channel.panes.length;
  const mark = `<span class="a-mark">${i(icon)}${members > 1 ? `<span class="a-members">${members}</span>` : ""}</span>`;
  const { html, said } = status(channel.state);
  const inner = `${mark}<span class="a-title">${escapeHtml(channel.title)}</span>${html}`;
  const on = key === selected;
  if (!interactive) return `<div class="a-row${on ? " a-selected" : ""}">${inner}</div>`;
  return `<button type="button" class="a-row${on ? " a-selected" : ""}" data-channel="${key}"${on ? ` aria-current="true"` : ""} aria-label="${escapeHtml(channel.title)}${members > 1 ? `, ${members} members` : ""}${said ? `, ${said}` : ""}">${inner}</button>`;
}

// The window. `scene` (lib/app-scenes.js) supplies its projects, channels
// and panes; an interactive window draws every channel's panes and tabs,
// with all but the selected channel's hidden until main.js shows them.
export function windowHtml(scene, { interactive = false } = {}) {
  const options = { interactive };
  const channels = Object.entries(scene.channels);
  const shown = interactive ? channels : channels.filter(([key]) => key === scene.selected);
  const group = (key, html) => (interactive ? `<div class="a-set" data-set="${key}"${key === scene.selected ? "" : " hidden"}>${html}</div>` : html);

  const sidebar = `
    <aside class="a-sidebar"${interactive ? ` aria-label="Projects"` : ""}>
      <div class="a-sidebar-head"><b>Projects</b><span class="a-tools">${i("attention")}${i("search")}${i("plus")}</span></div>
      ${scene.projects.map((project) => `
      <div class="a-project"><span class="a-avatar" style="--a:${project.colours[0]};--b:${project.colours[1]}"></span><b>${escapeHtml(project.name)}</b>${i("chevron-down", "a-dim")}</div>
      ${project.channels.map((key) => rowHtml(key, scene.channels[key], scene.selected, options)).join("\n      ")}`).join("")}
    </aside>`;

  // The strip shows the focused pane and the one after it, as the app's
  // strip does once it has scrolled to the focused pane.
  const strip = shown.map(([key, channel]) => group(key, channel.panes.map((pane, index) =>
    `<div class="a-slot${channel.panes.length === 1 ? " a-solo" : ""}" data-pane="${index}"${index === 1 ? " data-second" : ""}${index > 1 ? " hidden" : ""}>${paneHtml(pane, options)}</div>`).join(""))).join("");
  const tabs = shown.map(([key, channel]) => group(key, tabsHtml(channel, 0, options))).join("");

  return `
  <div class="a-window"${interactive ? "" : ` aria-hidden="true"`}>
    <header class="a-titlebar">
      <div class="a-corner"><span class="a-tools">${i("settings")}${i("alarm")}${i("board")}</span>${i("sidebar")}</div>
      <nav class="a-tabs"${interactive ? ` aria-label="Panes"` : ""}>${tabs}${i("plus", "a-dim a-new")}</nav>
      <span class="a-tools a-end">${i("split-panel")}${i("command")}${i("worktree")}${i("draft-pull-request")}</span>
      <span class="a-tools a-controls">${i("window-minimize")}${i("window-maximize")}${i("window-close")}</span>
    </header>
    <div class="a-body">${sidebar}<div class="a-strip">${strip}</div></div>
    <footer class="a-status">
      ${scene.status.map((key) => accountChip(key, options)).join("")}
      <span class="a-stat a-right">${ring(0.18)}CPU 18%</span><span class="a-stat">${ring(0.42)}RAM 42%</span><span class="a-stat">${ring(0.57)}Disk 57%</span><span class="a-rule"></span>${i("phone", "a-dim")}<span class="a-stat">This device ${i("chevron-up", "a-dim")}</span>
    </footer>
  </div>`;
}

// A request's answer; the hero makes it a button (paneHtml).
const answer = (name, className = "") => `<span class="a-button${className ? ` ${className}` : ""}" data-answer="${escapeHtml(name)}">${escapeHtml(name)}</span>`;

// Transcript parts, for the scenes.
export const part = {
  user: (text) => `<div class="a-user">${escapeHtml(text)}</div>`,
  tool: (icon, text, { running = false, time = "" } = {}) =>
    `<div class="a-tool">${i(icon)}<span>${escapeHtml(text)}</span>${running ? `<span class="a-spin" aria-hidden="true"></span>` : i("check", "a-push")}${time ? `<small>${time}</small>` : ""}${i("chevron-right", "a-dim")}</div>`,
  p: (html) => `<p>${html}</p>`,
  list: (items) => `<ul>${items.map((item) => `<li>${item}</li>`).join("")}</ul>`,
  code: (html) => `<pre class="a-code">${html}</pre>`,
  diff: (file, plus, minus, lines) =>
    `<div class="a-diff"><div class="a-diff-head">${i("diff")}<span>${escapeHtml(file)}</span><span class="a-plus">+${plus}</span><span class="a-minus">−${minus}</span></div>${lines.map(([sign, text]) => `<div class="${sign === "+" ? "a-add" : "a-del"}">${sign}${escapeHtml(text)}</div>`).join("")}</div>`,
  // Claude's plan request (protocol/claude/plan.rs): approving comes first,
  // in the first mode offered.
  planReview: (steps) =>
    `<div class="a-request"><div class="a-request-head">${i("plan")}<b>Claude proposed a plan</b></div>
        <ol>${steps.map((step) => `<li>${escapeHtml(step)}</li>`).join("")}</ol>
        <div class="a-field">What should change?</div>
        <div class="a-actions">${answer("Approve and auto-accept edits", "a-primary")}${answer("Approve and review edits")}${answer("Keep planning")}</div></div>`,
  // An approval offers no default, and its refusal comes first. Codex's
  // describes the command: why, what, and where (protocol/codex.rs).
  approval: (title, { reason, command, cwd }, answers) =>
    `<div class="a-request a-approval"><div class="a-request-head"><span class="a-ask">${i("permission")}</span><b>${escapeHtml(title)}</b></div>
        <p>${escapeHtml(reason)}</p><pre class="a-code">${escapeHtml(command)}</pre><small>Working directory: ${escapeHtml(cwd)}</small>
        <div class="a-actions">${answers.map((name) => answer(name)).join("")}</div></div>`,
  finished: (text) => `<div class="a-finished">${i("check")}${escapeHtml(text)}</div>`,
};
