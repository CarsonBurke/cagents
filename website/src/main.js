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
