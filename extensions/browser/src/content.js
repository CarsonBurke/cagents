const runtime = (globalThis.browser ?? chrome).runtime;
const rowLink = [
  '[data-listview-item-title-container] a[data-testid="listitem-title-link"]',
  '[data-listview-item-title-container] a[data-testid="issue-listitem-title-link"]',
  '.js-issue-row a.Link--primary[data-hovercard-type]',
].join(", ");
const detailTitle = [
  '[data-issue-header] h1[data-component="PH_Title"]',
  'react-app[app-name="repo"] [data-component="TitleArea"] h1[data-component="Heading"]',
  'h1.gh-header-title',
].join(", ");
const surfaces = `${rowLink}, ${detailTitle}`;
const triggerClass = "cagents-browser-trigger";
const menuSelector = "[data-cagents-menu]";
const noticedSelector = ".cagents-browser-notices";
const panelStyle = new CSSStyleSheet();
panelStyle.replaceSync(panelCss);

const mounted = new Map();
const headings = new WeakMap();
let pathname;
let active;
let notices;

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function button(text, className) {
  const node = element("button", className, text);
  node.type = "button";
  return node;
}

function shadow(host) {
  const root = host.attachShadow({ mode: "closed" });
  root.adoptedStyleSheets = [panelStyle];
  return root;
}

function surfaceSubject(surface, page = githubPage(location.href)) {
  if (!page || !surface.isConnected) return null;
  if (surface.matches(detailTitle)) {
    // GitHub can change the URL before replacing the previous title.
    const title = surface.textContent;
    const number = title.match(/#\s*(\d+)\s*$/)?.[1];
    const previous = headings.get(surface);
    if (!page.kind || Number(number) !== page.number ||
        (previous?.title === title && !sameSubject(previous.subject, page))) return null;
    headings.set(surface, { title, subject: page });
    return page;
  }
  const linked = githubPage(surface.getAttribute("href"));
  return !page.kind && linked?.kind && sameRepo(linked, page) ? linked : null;
}

function mount(surface, page) {
  const subject = surfaceSubject(surface, page);
  if (!subject) return;
  const container = surface.closest("[data-listview-item-title-container]") ?? surface.parentElement;
  const existing = mounted.get(container);
  if (existing) {
    existing.surface = surface;
    existing.button.setAttribute("aria-label", `cagents commands for #${subject.number}`);
    if (!existing.button.isConnected) container.append(existing.button);
    return;
  }
  // Turbo can restore copied DOM with no extension event listeners.
  container.querySelector(`:scope > .${triggerClass}`)?.remove();
  const trigger = button("cagents", triggerClass);
  if (surface.matches(detailTitle)) trigger.classList.add(`${triggerClass}--detail`);
  trigger.setAttribute("aria-label", `cagents commands for #${subject.number}`);
  trigger.setAttribute("aria-expanded", "false");
  trigger.setAttribute("aria-haspopup", "dialog");
  const caret = element("span", "", "▾");
  caret.setAttribute("aria-hidden", "true");
  trigger.append(caret);

  const entry = { surface, button: trigger };
  trigger.addEventListener("click", (event) => {
    if (!event.isTrusted) return;
    event.stopPropagation();
    const current = surfaceSubject(entry.surface);
    if (!current) return;
    if (active?.trigger === trigger) closeMenu(true);
    else void openMenu(entry, current);
  });
  mounted.set(container, entry);
  container.append(trigger);
}

const added = new Set();
let scanScheduled = false;
let checkMounted = false;

function queueScan(root) {
  if (added.has(document)) return;
  // A hidden tab can stop animation frames while GitHub keeps changing its DOM.
  if (added.size >= 100) {
    added.clear();
    added.add(document);
  } else {
    added.add(root);
  }
}

function scheduleScan() {
  if (scanScheduled) return;
  scanScheduled = true;
  requestAnimationFrame(() => {
    scanScheduled = false;
    const pathChanged = pathname !== location.pathname;
    if (pathChanged) {
      pathname = location.pathname;
      closeMenu();
      added.clear();
      added.add(document);
    }
    const page = githubPage(location.href);
    if (page) {
      for (const root of added) {
        if (!root.isConnected) continue;
        for (const panel of root.querySelectorAll(`${menuSelector}, ${noticedSelector}`)) {
          if (panel !== active?.panel && panel !== notices?.host) panel.remove();
        }
        if (root instanceof Element && root.matches(surfaces)) mount(root, page);
        for (const surface of root.querySelectorAll(surfaces)) mount(surface, page);
      }
    }
    added.clear();
    if (pathChanged || checkMounted) {
      for (const [container, entry] of mounted) {
        if (!container.contains(entry.surface) || !surfaceSubject(entry.surface, page)) {
          entry.button.remove();
          mounted.delete(container);
        } else if (entry.button.parentNode !== container) {
          container.append(entry.button);
        }
      }
      checkMounted = false;
      if (active && !stillCurrent(active)) closeMenu();
    }
  });
}

new MutationObserver((records) => {
  if (!githubPage(location.href)) {
    if (pathname !== location.pathname) scheduleScan();
    return;
  }
  for (const record of records) {
    if (record.type === "attributes") {
      if (record.target.matches(rowLink)) {
        queueScan(record.target);
        checkMounted = true;
      }
      continue;
    }
    for (const node of record.addedNodes) {
      if (node instanceof Element && !node.matches(`.${triggerClass}, ${noticedSelector}, ${menuSelector}`)) {
        queueScan(node);
      }
    }
    if (record.removedNodes.length) checkMounted = true;
    const changed = record.target instanceof Element ? record.target : record.target.parentElement;
    const heading = changed?.closest(detailTitle);
    if (heading) {
      queueScan(heading);
      checkMounted = true;
    }
  }
  if (added.size || checkMounted || pathname !== location.pathname) scheduleScan();
}).observe(document.documentElement, {
  childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ["href"],
});

window.addEventListener("popstate", scheduleScan);
document.addEventListener("turbo:render", scheduleScan);
scheduleScan();

function stillCurrent(menu) {
  const current = surfaceSubject(menu.entry.surface);
  return menu.path === location.pathname && menu.trigger.isConnected && menu.panel.isConnected &&
    current && sameSubject(current, menu.subject);
}

function closeMenu(restoreFocus = false) {
  if (!active) return;
  const { panel, trigger } = active;
  active = undefined;
  trigger.setAttribute("aria-expanded", "false");
  trigger.removeAttribute("aria-controls");
  panel.remove();
  if (restoreFocus && trigger.isConnected) trigger.focus();
}

function place(menu) {
  if (!menu.trigger.isConnected) return;
  const { panel, trigger } = menu;
  const anchor = trigger.getBoundingClientRect();
  if (anchor.bottom <= 0 || anchor.top >= innerHeight || anchor.right <= 0 || anchor.left >= innerWidth) {
    closeMenu();
    return;
  }
  const margin = 12;
  const gap = 6;
  const width = panel.offsetWidth;
  panel.style.left = `${Math.max(margin, Math.min(anchor.right - width, innerWidth - width - margin))}px`;

  const below = innerHeight - anchor.bottom - margin - gap;
  const above = anchor.top - margin - gap;
  const openAbove = panel.scrollHeight > below && above > below;
  panel.style.maxHeight = `${Math.max(0, openAbove ? above : below)}px`;
  panel.style.top = `${openAbove ? anchor.top - gap - panel.offsetHeight : anchor.bottom + gap}px`;
}

async function send(message) {
  try {
    return await runtime.sendMessage(message) ?? { error: { message: "The cagents extension could not respond. Reload the GitHub page and try again." } };
  } catch {
    return { error: { message: "The cagents extension could not respond. Reload the GitHub page and try again." } };
  }
}

function feedback(container, { message, action, install }, afterUpdate) {
  // Mount the empty live region before announcing its contents.
  requestAnimationFrame(() => {
    if (!container.isConnected) return;
    container.textContent = message;
    if (install) container.append(element("code", "install", "cagents browser-extension install"));
    if (action) {
      const link = element("a", "", action.label);
      link.href = action.url;
      link.addEventListener("click", (event) => {
        if (!event.isTrusted) event.preventDefault();
      });
      container.append(" · ", link);
    }
    afterUpdate?.();
  });
}

function toast() {
  if (!notices?.host.isConnected) {
    const host = element("div", "cagents-browser-notices");
    notices = { host, root: shadow(host) };
    // Turbo replaces the body, including while a run is waiting for a reply.
    document.documentElement.append(host);
  }
  const card = element("div", "notice");
  const status = element("div");
  status.setAttribute("role", "status");
  status.setAttribute("aria-atomic", "true");
  const dismiss = button("×", "dismiss");
  dismiss.setAttribute("aria-label", "Dismiss notification");
  dismiss.addEventListener("click", () => {
    card.remove();
    if (!notices.root.childElementCount) notices.host.remove();
  });
  card.append(status, dismiss);
  notices.root.append(card);
  if (notices.root.childElementCount > 3) notices.root.firstElementChild.remove();
  return (result) => feedback(status, result);
}

async function openMenu(entry, subject) {
  closeMenu();
  const trigger = entry.button;
  const panel = element("div");
  panel.id = "cagents-browser-command-panel";
  panel.setAttribute("data-cagents-menu", "");
  panel.setAttribute("popover", "manual");
  panel.setAttribute("role", "dialog");
  panel.setAttribute("aria-label", `cagents commands for #${subject.number}`);
  panel.tabIndex = -1;
  // Events from the closed shadow tree look like clicks on the row's
  // container to GitHub's navigation and keyboard handlers.
  for (const type of ["click", "keydown", "keyup"]) {
    panel.addEventListener(type, (event) => event.stopPropagation());
  }
  const root = shadow(panel);
  const menu = { entry, trigger, subject, panel, root, path: location.pathname };
  active = menu;

  const loading = element("div", "menu-status");
  loading.setAttribute("role", "status");
  root.append(loading);
  trigger.after(panel);
  trigger.setAttribute("aria-expanded", "true");
  trigger.setAttribute("aria-controls", panel.id);
  panel.showPopover();
  place(menu);
  panel.focus();
  feedback(loading, { message: "Loading commands…" }, () => place(menu));

  const { commands, error } = await send({ op: "list_commands", subject });
  if (active !== menu) return;
  if (!stillCurrent(menu)) return closeMenu();
  if (error || !commands.length) {
    feedback(loading, error ?? { message: "No saved commands apply here." }, () => place(menu));
    return;
  }
  showCommands(menu, commands);
}

function showCommands(menu, commands, focusIndex = 0) {
  const choices = commands.map((command, index) => {
    const choice = button(undefined, "choice");
    choice.append(element("strong", "", command.name));
    if (command.description) choice.append(element("small", "", command.description));
    choice.addEventListener("click", (event) => {
      if (!event.isTrusted) return;
      if (command.input) showPrompt(menu, command, () => showCommands(menu, commands, index));
      else void run(menu, command);
    });
    choice.addEventListener("keydown", (event) => {
      if (!event.isTrusted || event.altKey || event.ctrlKey || event.metaKey) return;
      let next;
      switch (event.key) {
        case "ArrowUp": next = (index + choices.length - 1) % choices.length; break;
        case "ArrowDown": next = (index + 1) % choices.length; break;
        case "Home": next = 0; break;
        case "End": next = choices.length - 1; break;
        default: return;
      }
      event.preventDefault();
      choices[next].focus();
    });
    return choice;
  });
  menu.root.replaceChildren(...choices);
  place(menu);
  choices[focusIndex].focus();
}

function showPrompt(menu, command, back) {
  const container = element("div", "prompt");
  const field = element("textarea");
  field.id = "cagents-command-input";
  field.rows = 3;
  const label = element("label", "", command.input);
  label.htmlFor = field.id;
  const error = element("div", "input-error");
  error.id = "cagents-command-input-error";
  error.setAttribute("role", "status");
  field.setAttribute("aria-describedby", error.id);
  const actions = element("div", "actions");
  const backButton = button("Back");
  const submit = button("Run", "run");
  submit.setAttribute("aria-label", `Run ${command.name}`);
  submit.setAttribute("aria-keyshortcuts", "Control+Enter Meta+Enter");
  submit.title = "Ctrl+Enter or Cmd+Enter";
  backButton.addEventListener("click", (event) => {
    if (event.isTrusted) back();
  });
  const submitInput = (event) => {
    if (!event.isTrusted) return;
    event.preventDefault();
    const input = field.value.trim();
    let message;
    if (!input) message = "Enter input to run this command.";
    else if (byteLength(input) > maxInputBytes) message = "Enter 4 KiB of text or less.";
    if (message) {
      field.setAttribute("aria-invalid", "true");
      feedback(error, { message }, () => place(menu));
      field.focus();
      return;
    }
    void run(menu, command, input);
  };
  submit.addEventListener("click", submitInput);
  field.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && (event.ctrlKey || event.metaKey) && !event.isComposing) submitInput(event);
  });
  field.addEventListener("input", () => {
    const input = field.value.trim();
    if (field.hasAttribute("aria-invalid") && input && byteLength(input) <= maxInputBytes) {
      field.removeAttribute("aria-invalid");
      feedback(error, { message: "" }, () => place(menu));
    }
  });
  actions.append(backButton, submit);
  container.append(label, field, error, actions);
  menu.root.replaceChildren(container);
  place(menu);
  field.focus();
}

async function run(menu, command, input) {
  if (active !== menu || !stillCurrent(menu)) return closeMenu();
  closeMenu(true);
  const notify = toast();
  notify({ message: `Starting "${command.name}" on #${menu.subject.number}…` });
  const { error, openUrl } = await send({
    op: "run_command",
    subject: menu.subject,
    commandId: command.id,
    revision: command.revision,
    key: crypto.randomUUID(),
    ...(input !== undefined ? { input } : {}),
  });
  notify(error ?? {
    message: `Started "${command.name}" on #${menu.subject.number}`,
    action: { label: "Open in cagents", url: openUrl },
  });
}

document.addEventListener("click", (event) => {
  if (active && !event.composedPath().includes(active.panel) && !active.trigger.contains(event.target)) closeMenu();
}, true);
document.addEventListener("focusin", (event) => {
  if (active && event.target !== active.panel && event.target !== active.trigger) closeMenu();
}, true);
document.addEventListener("keydown", (event) => {
  if (active && event.key === "Escape" && event.isTrusted) {
    event.preventDefault();
    event.stopPropagation();
    closeMenu(true);
  }
}, true);
window.addEventListener("resize", () => {
  if (active) place(active);
});
window.addEventListener("scroll", (event) => {
  if (active && event.target !== active.panel) place(active);
}, true);
