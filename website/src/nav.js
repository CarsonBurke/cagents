// The Features menu opens on hover, on keyboard focus, and on a click or tap,
// as a disclosure: a button that shows and hides the panel of links. A mouse
// hover opens it after a short pause and closes it a moment after the pointer
// leaves, so crossing to the panel doesn't close it. A click while it is open
// from hover keeps it open rather than closing it under the pointer.
const OPEN_DELAY = 80;
const CLOSE_DELAY = 220;

export function setUpFeaturesMenu(root = document) {
  const item = root.querySelector(".nav-features");
  const link = item?.querySelector(".nav-trigger");
  const panel = item?.querySelector(".mega");
  if (!item || !link || !panel) return;

  const button = document.createElement("button");
  button.type = "button";
  button.className = link.className;
  button.innerHTML = link.innerHTML;
  button.setAttribute("aria-controls", panel.id);
  button.setAttribute("aria-expanded", "false");
  link.replaceWith(button);

  let timer;
  // How the panel was opened: "hover" closes when the pointer leaves;
  // "click" and "focus" stay until dismissed or focus leaves.
  let openedBy = null;

  const set = (open, by = null) => {
    clearTimeout(timer);
    openedBy = open ? by : null;
    item.toggleAttribute("data-open", open);
    button.setAttribute("aria-expanded", String(open));
  };
  const isOpen = () => item.hasAttribute("data-open");
  const later = (callback, delay) => {
    clearTimeout(timer);
    timer = setTimeout(callback, delay);
  };

  item.addEventListener("pointerenter", (event) => {
    if (event.pointerType !== "mouse") return;
    if (isOpen()) clearTimeout(timer);
    else later(() => set(true, "hover"), OPEN_DELAY);
  });
  item.addEventListener("pointerleave", (event) => {
    if (event.pointerType !== "mouse") return;
    if (!isOpen()) clearTimeout(timer);
    else if (openedBy === "hover") later(() => set(false), CLOSE_DELAY);
  });

  button.addEventListener("click", () => {
    if (isOpen() && openedBy === "hover") openedBy = "click";
    else set(!isOpen(), "click");
  });

  // Keyboard focus opens the panel; a mouse or touch press that focuses the
  // button is left to the click handler, so it doesn't open and close at once.
  let pressing = false;
  button.addEventListener("pointerdown", () => { pressing = true; });
  button.addEventListener("focus", () => {
    if (!pressing && !isOpen()) set(true, "focus");
    pressing = false;
  });

  item.addEventListener("focusout", (event) => {
    if (!item.contains(event.relatedTarget) && openedBy !== "hover") set(false);
  });

  item.addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || !isOpen()) return;
    set(false);
    // Returning focus to the button mustn't reopen the panel.
    pressing = true;
    button.focus({ preventScroll: true });
    pressing = false;
  });

  document.addEventListener("pointerdown", (event) => {
    if (isOpen() && !item.contains(event.target)) set(false);
  });
}

// Small screens list the navigation in a modal sheet: the dialog keeps focus
// inside it, makes the page behind it inert and closes on Escape.
export function setUpSiteMenu(root = document) {
  const button = root.querySelector(".nav-menu-button");
  const sheet = root.querySelector(".nav-sheet");
  if (!button || !sheet || typeof sheet.showModal !== "function") return;
  button.hidden = false;
  button.setAttribute("aria-expanded", "false");
  button.addEventListener("click", () => {
    sheet.showModal();
    button.setAttribute("aria-expanded", "true");
  });
  sheet.addEventListener("close", () => {
    button.setAttribute("aria-expanded", "false");
    button.focus({ preventScroll: true });
  });
  // A tap on the backdrop, or on a link within the page, closes the sheet.
  sheet.addEventListener("click", (event) => {
    if (event.target === sheet || event.target.closest('a[href*="#"]')) sheet.close();
  });
  // The sheet is for small screens; widening the window closes it.
  matchMedia("(min-width: 48rem)").addEventListener("change", (event) => {
    if (event.matches && sheet.open) sheet.close();
  });
}
