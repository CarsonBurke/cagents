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


// The theme showcase (lib/themes.js). On wide screens that allow motion, the
// section pins and the page's scroll moves through a stack of windows, each
// theme holding still for a moment before the next turns in. Elsewhere the
// windows are a row. The swatches move to a theme in either.
function setUpThemeShowcase(showcase) {
  if (!showcase) return;
  const track = showcase.querySelector(".theme-track");
  const cards = [...track.children];
  const frames = cards.map((card) => card.querySelector(".theme-frame"));
  const names = frames.map((frame) => frame.getAttribute("aria-label").replace(/^cagents in the (.*) theme$/, "$1"));
  const picks = [...showcase.querySelectorAll(".theme-picks button")];
  const name = showcase.querySelector(".theme-name");
  const announce = showcase.querySelector("[aria-live]");
  const pin = showcase.querySelector(".theme-pin");
  const count = cards.length;
  const wide = window.matchMedia("(min-width: 900px) and (min-height: 620px) and (prefers-reduced-motion: no-preference)");
  const calm = window.matchMedia("(prefers-reduced-motion: reduce)");

  // Where typed calc() division is missing, each window's scale comes from here.
  if (!CSS.supports("transform", "scale(calc(1px / 1px))")) {
    const resize = new ResizeObserver((entries) => {
      for (const { target, contentRect } of entries) {
        target.querySelector(".a-window").style.setProperty("--scale", contentRect.width / 1360);
      }
    });
    for (const frame of frames) resize.observe(frame);
  }

  // Animations run only while the section is on screen.
  new IntersectionObserver(([entry]) => showcase.classList.toggle("is-visible", entry.isIntersecting)).observe(showcase);

  let active = 0;
  let frame = 0;
  let settle = 0;
  const layers = new Map();

  const select = (index) => {
    if (index === active) return;
    cards[active].removeAttribute("data-active");
    picks[active].setAttribute("aria-pressed", "false");
    picks[active].tabIndex = -1;
    active = index;
    cards[active].setAttribute("data-active", "");
    picks[active].setAttribute("aria-pressed", "true");
    // The swatches' one tab stop is always the theme on show.
    picks[active].tabIndex = 0;
    name.textContent = names[active];
    const colours = getComputedStyle(frames[active]);
    pin.style.setProperty("--glow-color", colours.getPropertyValue("--t-accent"));
    pin.style.setProperty("--glow-bg", colours.getPropertyValue("--t-bg"));
    // Screen readers hear the theme once the scroll settles, not every theme
    // a long scroll passes, and only while the section is on screen.
    clearTimeout(settle);
    if (showcase.classList.contains("is-visible")) settle = setTimeout(() => (announce.textContent = names[active]), 400);
  };

  // Pinned: where in the stack the page's scroll is, from 0 to count - 1,
  // eased so each theme holds before the next turns in.
  const travel = () => showcase.offsetHeight - window.innerHeight;
  const position = () => {
    const raw = Math.min(Math.max(-showcase.getBoundingClientRect().top / travel(), 0), 1) * (count - 1);
    const whole = Math.floor(raw);
    const part = Math.min(Math.max((raw - whole - 0.25) / 0.5, 0), 1);
    return whole + part * part * (3 - 2 * part);
  };

  const place = () => {
    frame = 0;
    if (!wide.matches) return;
    const at = position();
    for (const [index, card] of cards.entries()) {
      const offset = index - at;
      const distance = Math.abs(offset);
      const side = Math.sign(offset);
      const near = Math.min(distance, 1);
      const hidden = distance > 2.4;
      const layer = { hidden, z: 100 - Math.round(distance * 10) };
      const last = layers.get(card);
      if (!last || last.hidden !== hidden) card.style.visibility = hidden ? "hidden" : "";
      if (!last || last.z !== layer.z) card.style.zIndex = String(layer.z);
      layers.set(card, layer);
      if (hidden) continue;
      const x = side * (near * 60 + Math.max(distance - 1, 0) * 16);
      const depth = -near * 280 - Math.max(distance - 1, 0) * 160;
      card.style.transform = `translateX(${x}%) translateZ(${depth}px) rotateY(${-side * near * 36}deg)`;
      card.style.opacity = String(Math.min(1, 2.4 - distance));
      frames[index].style.setProperty("--shade", (near * 0.4 + Math.max(distance - 1, 0) * 0.15).toFixed(3));
    }
    select(Math.round(at));
  };
  const schedule = () => {
    frame ||= requestAnimationFrame(place);
  };

  // The page offset at which the pinned stack shows a theme.
  const stop = (index) => window.scrollY + showcase.getBoundingClientRect().top + (travel() * index) / (count - 1);

  const show = (index, behavior = calm.matches ? "instant" : "smooth") => {
    if (wide.matches) {
      window.scrollTo({ top: stop(index), behavior });
    } else {
      track.scrollTo({ left: cards[index].offsetLeft - (track.clientWidth - cards[index].offsetWidth) / 2, behavior });
      select(index);
    }
  };

  // The swatches are one tab stop; arrows move between them and show the theme.
  for (const [index, pick] of picks.entries()) {
    pick.addEventListener("click", () => show(index));
    pick.addEventListener("keydown", (event) => {
      const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
      const target = event.key === "Home" ? 0 : event.key === "End" ? count - 1 : step && Math.min(Math.max(index + step, 0), count - 1);
      if (target === undefined) return;
      event.preventDefault();
      if (target === index) return;
      picks[target].focus({ preventScroll: true });
      show(target);
    });
  }

  // The row follows a swipe.
  const rowObserver = new IntersectionObserver(
    (entries) => {
      if (wide.matches) return;
      const seen = entries.filter((entry) => entry.isIntersecting).sort((a, b) => b.intersectionRatio - a.intersectionRatio)[0];
      if (seen) select(cards.indexOf(seen.target));
    },
    { root: track, threshold: [0.6, 0.9] },
  );
  for (const card of cards) rowObserver.observe(card);

  const apply = () => {
    const keep = active;
    cancelAnimationFrame(frame);
    frame = 0;
    layers.clear();
    const pinned = wide.matches;
    showcase.classList.toggle("is-pinned", pinned);
    if (pinned) {
      window.addEventListener("scroll", schedule, { passive: true });
      window.addEventListener("resize", schedule);
    } else {
      window.removeEventListener("scroll", schedule);
      window.removeEventListener("resize", schedule);
      for (const card of cards) card.removeAttribute("style");
      for (const frame of frames) frame.style.removeProperty("--shade");
      pin.style.removeProperty("--glow-color");
      pin.style.removeProperty("--glow-bg");
    }
    return keep;
  };

  // Crossing the breakpoint keeps the reader on the theme they were looking at,
  // if the section filled a good part of the screen. Reflow above it while
  // narrow can leave it well off centre, so the middle alone is too strict.
  wide.addEventListener("change", () => {
    const box = showcase.getBoundingClientRect();
    const inside = box.top < window.innerHeight * 0.75 && box.bottom > window.innerHeight * 0.25;
    const keep = apply();
    if (inside) {
      if (wide.matches) window.scrollTo({ top: stop(keep), behavior: "instant" });
      else showcase.scrollIntoView({ block: "center", behavior: "instant" });
      show(keep, "instant");
    }
    if (wide.matches) place();
  });

  apply();
  if (wide.matches) place();
  // Open on the theme that matches the page, when the reader hasn't scrolled to one.
  else if (window.matchMedia("(prefers-color-scheme: light)").matches) show(1, "instant");
}

setUpThemeShowcase(document.querySelector(".theme-showcase"));
