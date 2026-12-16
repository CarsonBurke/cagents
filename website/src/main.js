import { setUpFeaturesMenu, setUpSiteMenu } from "./nav.js";
import { currentPlatform } from "./platform.js";

setUpFeaturesMenu();
setUpSiteMenu();

// Screenshots open full size in a viewer, on the pages that have them.
function setUpViewer(viewer) {
  if (!viewer || typeof viewer.showModal !== "function") return;
  const imageRegion = viewer.querySelector(".viewer-image");
  const expandedImage = imageRegion.querySelector("img");
  const fullSizeLink = viewer.querySelector(".viewer-full-size");
  let trigger;

  for (const link of document.querySelectorAll(".shot-expand")) {
    link.setAttribute("aria-haspopup", "dialog");
    link.addEventListener("click", (event) => {
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      event.preventDefault();

      const thumbnail = link.querySelector("img");
      const source = thumbnail.currentSrc || link.href;
      expandedImage.src = source;
      expandedImage.alt = thumbnail.alt;
      fullSizeLink.href = source;
      trigger = link;
      viewer.showModal();
      imageRegion.scrollTop = 0;
    });
  }

  viewer.addEventListener("click", (event) => {
    if (event.target === viewer) viewer.close();
  });

  viewer.addEventListener("close", () => trigger.focus({ preventScroll: true }));
}

setUpViewer(document.querySelector(".screenshot-viewer"));

// A comparison shows one view at a time once its switch works. The other is
// inert, so its expand link leaves the tab order.
for (const figure of document.querySelectorAll(".compare")) {
  const buttons = figure.querySelectorAll(".compare-switch button");
  const views = figure.querySelectorAll(".compare-view");
  const show = (name) => {
    for (const button of buttons) button.setAttribute("aria-pressed", String(button.dataset.view === name));
    for (const view of views) {
      const shown = view.dataset.view === name;
      view.toggleAttribute("data-shown", shown);
      view.inert = !shown;
    }
  };
  for (const button of buttons) button.addEventListener("click", () => show(button.dataset.view));
  figure.querySelector(".compare-switch").hidden = false;
  figure.classList.add("switchable");
  show(buttons[0].dataset.view);
}

// The sticky navigation gains its bottom border once the page scrolls under it.
const nav = document.querySelector(".nav");
const sentinel = document.querySelector(".scroll-sentinel");
if (nav && sentinel && "IntersectionObserver" in window) {
  new IntersectionObserver(([entry]) => {
    nav.classList.toggle("is-scrolled", !entry.isIntersecting);
  }).observe(sentinel);
}

// The head script names the visitor's platform before first paint. Where the
// browser reports the processor architecture, refine it: an Intel Mac or an
// Arm Linux machine has no cagents build.
const root = document.documentElement;
const showKeys = () => {
  // Intel Macs and iPads report "MacIntel" and use the Mac's keys too.
  const mac = root.dataset.platform === "mac" || /^mac/i.test(navigator.platform ?? "");
  for (const keys of document.querySelectorAll(".keys[data-platform]")) {
    keys.hidden = keys.dataset.platform !== (mac ? "mac" : "linux");
  }
};
showKeys();
currentPlatform().then((platform) => {
  if (platform === root.dataset.platform) return;
  root.dataset.platform = platform;
  showKeys();
});

// Commands on the download page get a copy button where the browser can
// write to the clipboard. The button sits beside the command's box, so it
// stays put while the command scrolls, and says when the copy worked.
if (navigator.clipboard?.writeText) {
  for (const block of document.querySelectorAll(".code-block")) {
    const pre = block.querySelector("pre");
    const button = document.createElement("button");
    button.type = "button";
    button.className = "copy-button";
    button.textContent = "Copy";
    button.setAttribute("aria-label", `Copy the ${pre.getAttribute("aria-label")}`);
    // Screen readers hear the outcome from a status line beside the command.
    const status = document.createElement("span");
    status.className = "visually-hidden";
    status.setAttribute("role", "status");
    let reset;
    button.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(pre.textContent);
        button.textContent = status.textContent = "Copied";
      } catch {
        button.textContent = "Copy failed";
        status.textContent = "Couldn't copy; select the command instead";
      }
      clearTimeout(reset);
      reset = setTimeout(() => { button.textContent = "Copy"; status.textContent = ""; }, 2000);
    });
    block.append(button, status);
  }
}


// The theme showcase (lib/themes.js). Its rows slide with the page's scroll
// in CSS (styles.css); where the browser can't tie an animation to
// scrolling, this drives the slide while the showcase is on screen.
function setUpThemeShowcase(showcase) {
  if (!showcase) return;
  const cards = [...showcase.querySelectorAll(".theme-card")];

  // Where typed calc() division is missing, each window's scale comes from here.
  if (!CSS.supports("transform", "scale(calc(1px / 1px))")) {
    const resize = new ResizeObserver((entries) => {
      for (const { target, contentRect } of entries) {
        target.querySelector(".a-window").style.setProperty("--scale", contentRect.width / 1360);
      }
    });
    for (const card of cards) resize.observe(card.querySelector(".theme-frame"));
  }

  if (CSS.supports("animation-timeline: view()")) return;

  // Each card's progress across the screen, as view() measures it: 0 as its
  // top meets the bottom of the screen, 1 as its bottom passes under the
  // navigation (the page's scroll padding). The cards' places on the page are
  // read once per layout, so a scrolled frame reads only the scroll offset
  // and writes only the animations' times.
  let places = [];
  let padding = 0;
  const measure = () => {
    padding = parseFloat(getComputedStyle(document.documentElement).scrollPaddingTop) || 0;
    places = cards.map((card) => {
      const animations = card.getAnimations({ subtree: true }).filter(({ animationName }) => animationName?.startsWith("theme-"));
      let top = 0;
      for (let node = card; node; node = node.offsetParent) top += node.offsetTop;
      return { animations, top, height: card.offsetHeight };
    });
  };
  let frame = 0;
  const place = () => {
    frame = 0;
    const bottom = window.scrollY + window.innerHeight;
    for (const { animations, top, height } of places) {
      const progress = Math.min(Math.max((bottom - top) / (window.innerHeight - padding + height), 0), 1);
      for (const animation of animations) {
        // The paused default's negative delay counts toward the time.
        const { duration, delay } = animation.effect.getTiming();
        animation.currentTime = progress * duration + delay;
      }
    }
  };
  const schedule = () => {
    frame ||= requestAnimationFrame(place);
  };
  const relayout = () => {
    measure();
    schedule();
  };
  // Only while the showcase is on screen and motion is welcome.
  const motion = window.matchMedia("(prefers-reduced-motion: no-preference)");
  const layout = new ResizeObserver(relayout);
  let visible = false;
  const update = () => {
    if (visible && motion.matches) {
      window.addEventListener("scroll", schedule, { passive: true });
      layout.observe(document.body);
      relayout();
    } else {
      window.removeEventListener("scroll", schedule);
      layout.disconnect();
      cancelAnimationFrame(frame);
      frame = 0;
    }
  };
  new IntersectionObserver(([entry]) => {
    visible = entry.isIntersecting;
    update();
  }).observe(showcase);
  motion.addEventListener("change", update);
}

setUpThemeShowcase(document.querySelector(".theme-showcase"));

// The hero's window: its channels, tabs, pickers and account allowances
// answer clicks and keys as the app's do. The window is one tab stop; the
// arrow keys move between its controls.
function setUpHeroWindow(frame) {
  if (!frame) return;
  const win = frame.querySelector(".a-window");

  if (!CSS.supports("transform", "scale(calc(1px / 1px))")) {
    new ResizeObserver(([{ contentRect }]) => win.style.setProperty("--scale", contentRect.width / 1360)).observe(frame);
  }
  new IntersectionObserver(([entry]) => frame.classList.toggle("is-visible", entry.isIntersecting)).observe(frame);

  // The controls on show, in reading order, leaving out the menus' choices.
  const shown = (element) => element.getClientRects().length > 0;
  const controls = () => [...win.querySelectorAll("button")].filter((button) => !button.closest(".a-menu") && shown(button));
  const currentRow = () => win.querySelector(".a-row[aria-current]");

  // The control last used holds the window's tab stop. When it is hidden,
  // with its channel or pane or by a narrow layout, the open channel's row
  // or else the first control on show takes the stop instead.
  let stop = currentRow();
  for (const button of win.querySelectorAll("button")) button.tabIndex = button === stop ? 0 : -1;
  const hold = (control) => {
    if (!control || control === stop) return;
    stop.tabIndex = -1;
    stop = control;
    stop.tabIndex = 0;
  };
  // Focus a hidden control lost goes to the new stop with it.
  let lost = null;
  const keepStop = () => {
    if (shown(stop)) return;
    const had = lost === stop || document.activeElement === stop;
    hold(shown(currentRow()) ? currentRow() : controls()[0]);
    if (had && (document.activeElement === stop || document.activeElement === document.body || !document.activeElement)) stop.focus();
  };
  // The phone layout (styles.css) hides the sidebar and status bar.
  window.matchMedia("(max-width: 640px)").addEventListener("change", keepStop);
  keepStop();

  // Opening a chat reads it: its unread count goes, as in the app.
  const markRead = (control) => {
    const badge = control?.querySelector(".a-badge");
    if (!badge) return;
    badge.remove();
    control.setAttribute("aria-label", control.getAttribute("aria-label").replace(/, \d+ unread$/, ""));
  };

  // A channel's tabs and panes.
  const sets = (key) => win.querySelectorAll(`[data-set="${key}"]`);

  // A channel whose request was answered, as it was before, so that
  // reopening it asks again.
  const asked = new Map();
  const remember = (key) => {
    if (asked.has(key)) return;
    const row = win.querySelector(`.a-row[data-channel="${key}"]`);
    asked.set(key, { sets: [...sets(key)].map((set) => set.innerHTML), row: row.innerHTML, label: row.getAttribute("aria-label") });
  };
  const restore = (row) => {
    const key = row.dataset.channel;
    const saved = asked.get(key);
    if (!saved) return;
    asked.delete(key);
    [...sets(key)].forEach((set, index) => {
      set.innerHTML = saved.sets[index];
      for (const button of set.querySelectorAll("button")) button.tabIndex = -1;
    });
    row.innerHTML = saved.row;
    row.setAttribute("aria-label", saved.label);
  };

  const showChannel = (row) => {
    if (row !== currentRow()) restore(row);
    for (const other of win.querySelectorAll(".a-row[data-channel]")) {
      const on = other === row;
      other.classList.toggle("a-selected", on);
      if (on) other.setAttribute("aria-current", "true");
      else other.removeAttribute("aria-current");
    }
    for (const set of win.querySelectorAll("[data-set]")) set.hidden = set.dataset.set !== row.dataset.channel;
    markRead(row);
    markRead(sets(row.dataset.channel)[0].querySelector(".a-tab[aria-current]"));
  };

  // The focused pane and its neighbour, as the strip scrolls to show them.
  const focusPane = (tab) => {
    const [tabs, strip] = sets(tab.closest("[data-set]").dataset.set);
    const index = Number(tab.dataset.pane);
    const slots = [...strip.children];
    const first = Math.max(0, Math.min(index, slots.length - 2));
    slots.forEach((slot, n) => {
      slot.hidden = n !== first && n !== first + 1;
      slot.toggleAttribute("data-second", n === first + 1);
    });
    for (const other of tabs.querySelectorAll(".a-tab")) {
      const on = other === tab;
      other.classList.toggle("a-tab-on", on);
      if (on) other.setAttribute("aria-current", "true");
      else other.removeAttribute("aria-current");
    }
    markRead(tab);
  };

  // Menus and the account popovers.
  let open = null;
  const items = (menu) => [...menu.querySelectorAll("[role=menuitemradio]")];
  const shut = (restore = true) => {
    if (!open) return;
    const { chip, menu } = open;
    open = null;
    menu.hidden = true;
    chip.setAttribute("aria-expanded", "false");
    if (restore) chip.focus();
  };
  const show = (chip, toLast = false) => {
    const menu = chip.nextElementSibling;
    shut(false);
    open = { chip, menu };
    menu.hidden = false;
    chip.setAttribute("aria-expanded", "true");
    const choices = items(menu);
    fit(menu);
    if (!choices.length) return menu.focus();
    const checked = choices.find((item) => item.getAttribute("aria-checked") === "true");
    (toLast ? choices.at(-1) : checked ?? choices[0]).focus();
  };
  // A choice relabels its chip.
  const pick = (item) => {
    const menu = item.closest(".a-menu");
    for (const other of items(menu)) other.setAttribute("aria-checked", String(other === item));
    const chip = menu.previousElementSibling;
    const name = item.querySelector("b").textContent;
    chip.querySelector(".a-chip-text").textContent = name;
    chip.setAttribute("aria-label", `${menu.getAttribute("aria-label")}: ${name}`);
  };
  const choose = (item) => {
    pick(item);
    shut();
  };

  // A menu or popover stays inside the window, whatever the window's width.
  const fit = (menu) => {
    menu.style.translate = "";
    const box = menu.getBoundingClientRect();
    const bounds = win.getBoundingClientRect();
    const scale = bounds.width / win.offsetWidth;
    const inset = 8 * scale;
    const dx = Math.max(bounds.left + inset - box.left, 0) + Math.min(bounds.right - inset - box.right, 0);
    const dy = Math.max(bounds.top + inset - box.top, 0) + Math.min(bounds.bottom - inset - box.bottom, 0);
    if (dx || dy) menu.style.translate = `${dx / scale}px ${dy / scale}px`;
  };
  window.addEventListener("resize", () => open && fit(open.menu));

  // A row's or tab's status after an answer: working, or nothing to say.
  const setStatus = (control, working) => {
    control.querySelector(".a-ask, .a-spin")?.remove();
    if (working) control.querySelector(".a-title").insertAdjacentHTML("afterend", `<span class="a-spin" aria-hidden="true"></span>`);
    const label = control.getAttribute("aria-label").replace(/, (working|waiting for [^,]+)$/, "");
    control.setAttribute("aria-label", working ? `${label}, working` : label);
  };

  // Answering a request plays what follows it (lib/app-window.js).
  const answer = (button) => {
    const pane = button.closest(".a-pane");
    const slot = pane.closest(".a-slot");
    const key = slot.closest("[data-set]").dataset.set;
    const template = [...pane.querySelectorAll("template[data-answer]")].find((each) => each.dataset.answer === button.dataset.answer);
    if (!template) return;
    remember(key);
    const working = template.dataset.working === "true";
    const content = template.content.cloneNode(true);
    const plan = content.querySelector(".a-plan");
    if (plan) {
      pane.querySelector(":scope > .a-plan")?.remove();
      pane.prepend(plan);
    }
    button.closest(".a-request").remove();
    const scroll = pane.querySelector(".a-scroll");
    scroll.append(content);
    scroll.scrollTop = scroll.scrollHeight;
    // The composer says what Enter does now, and offers Stop while the agent works.
    const input = pane.querySelector(".a-input");
    const hint = input.querySelector("span");
    hint.textContent = working ? "Steer this turn" : "Message";
    input.querySelector(".a-stop")?.remove();
    if (working) hint.insertAdjacentHTML("afterend", `<span class="a-stop"><svg class="i" aria-hidden="true"><use href="#app-icon-stop" /></svg></span>`);
    const mode = template.dataset.mode && [...pane.querySelectorAll("[data-menu=mode] + .a-menu [role=menuitemradio]")].find((item) => item.dataset.value === template.dataset.mode);
    if (mode) pick(mode);
    const tab = sets(key)[0].querySelector(`.a-tab[data-pane="${slot.dataset.pane}"]`);
    setStatus(currentRow(), working);
    setStatus(tab, working);
    // The answer's button is gone; the chat's tab holds focus and the stop.
    hold(tab);
    tab.focus();
  };

  win.addEventListener("click", (event) => {
    const target = event.target.closest("button");
    if (!target || !win.contains(target)) return;
    if (!target.closest(".a-menu")) hold(target);
    if (target.matches(".a-row[data-channel]")) showChannel(target);
    else if (target.matches(".a-tab[data-pane]")) focusPane(target);
    else if (target.matches("[data-menu]")) (open?.chip === target ? shut() : show(target));
    else if (target.matches("[role=menuitemradio]")) choose(target);
    else if (target.matches("[data-answer]")) answer(target);
    keepStop();
  });

  win.addEventListener("focusin", (event) => {
    lost = null;
    if (!event.target.closest(".a-menu")) hold(event.target.closest("button"));
  });
  win.addEventListener("focusout", (event) => {
    lost = !event.relatedTarget && !shown(event.target) ? event.target : null;
  });

  win.addEventListener("keydown", (event) => {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    if (!open || !open.menu.contains(event.target)) {
      const control = event.target.closest("button");
      if (!control || control.closest(".a-menu")) return;
      // A picker opens with the up and down arrows, as a menu button does.
      if (control.matches("[data-menu]") && ["ArrowUp", "ArrowDown"].includes(event.key)) {
        event.preventDefault();
        return show(control, event.key === "ArrowUp");
      }
      const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[event.key];
      if (!step && event.key !== "Home" && event.key !== "End") return;
      event.preventDefault();
      const list = controls();
      const at = list.indexOf(control);
      const to = event.key === "Home" ? 0 : event.key === "End" ? list.length - 1 : Math.min(Math.max(at + step, 0), list.length - 1);
      list[to].focus();
      return;
    }
    const choices = items(open.menu);
    const at = choices.indexOf(event.target);
    const move = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: choices.length - 1 }[event.key];
    if (event.key === "Escape") {
      event.preventDefault();
      shut();
    } else if (event.key === "Tab") {
      shut(false);
    } else if (move !== undefined && choices.length) {
      event.preventDefault();
      choices[(move + choices.length) % choices.length].focus();
    }
  });

  document.addEventListener("pointerdown", (event) => {
    if (open && !open.chip.parentElement.contains(event.target)) shut(false);
  });
  win.addEventListener("focusout", (event) => {
    if (open && event.relatedTarget && !open.chip.parentElement.contains(event.relatedTarget)) shut(false);
  });
}

setUpHeroWindow(document.querySelector(".hero-frame"));

// The Android app's screen (lib/phone.js): scaled to its frame where CSS
// can't divide lengths, and its spinners turning only while it's on screen.
function setUpPhone(frame) {
  if (!frame) return;
  const phone = frame.querySelector(".ph");
  if (!CSS.supports("transform", "scale(calc(1px / 1px))")) {
    new ResizeObserver(([{ contentRect }]) => phone.style.setProperty("--scale", contentRect.width / 376)).observe(frame);
  }
  new IntersectionObserver(([entry]) => phone.classList.toggle("is-visible", entry.isIntersecting)).observe(frame);
}

setUpPhone(document.querySelector(".hero-phone, .phone-frame"));

// The docs' sidebar, contents and search, only on docs pages.
if (document.querySelector(".docs-page")) import("./docs.js");
