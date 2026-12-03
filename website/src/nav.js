// The Features menu opens on hover, on keyboard focus, and on a click or tap,
// as a disclosure: a button that shows and hides the panel of links. A mouse
// opens it once the pointer settles on "Features", so a pointer crossing it on
// the way to another link doesn't flash the panel open. It closes a moment
// after the pointer leaves, so crossing to the panel doesn't close it. A click
// while it is open from hover keeps it open rather than closing it under the
// pointer.
const SETTLE_INTERVAL = 90;
const SETTLE_DISTANCE = 8;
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
  let suppressFocusOpen = false;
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

  // Where the pointer is, and where it was at the last settle check.
  let pointer;
  let checked;
  const settle = () => {
    if (Math.hypot(pointer.x - checked.x, pointer.y - checked.y) < SETTLE_DISTANCE) set(true, "hover");
    else {
      checked = pointer;
      later(settle, SETTLE_INTERVAL);
    }
  };
  item.addEventListener("pointerenter", (event) => {
    if (event.pointerType !== "mouse") return;
    pointer = checked = { x: event.clientX, y: event.clientY };
    if (isOpen()) clearTimeout(timer);
    else later(settle, SETTLE_INTERVAL);
  });
  item.addEventListener("pointermove", (event) => {
    if (event.pointerType === "mouse") pointer = { x: event.clientX, y: event.clientY };
  });
  item.addEventListener("pointerleave", (event) => {
    if (event.pointerType !== "mouse") return;
    if (!isOpen()) clearTimeout(timer);
    // Focus inside the panel keeps it open: closing it would drop focus
    // onto the page.
    else if (openedBy === "hover" && !item.contains(document.activeElement)) later(() => set(false), CLOSE_DELAY);
  });

  button.addEventListener("click", () => {
    if (isOpen() && openedBy === "hover") openedBy = "click";
    else set(!isOpen(), "click");
  });

  // Keyboard focus opens the panel. A mouse or touch press that focuses the
  // button doesn't match :focus-visible, so the click handler alone decides.
  button.addEventListener("focus", () => {
    if (!suppressFocusOpen && button.matches(":focus-visible") && !isOpen()) set(true, "focus");
  });
  // Once focus is inside, the panel stays until focus leaves it.
  // A mouse press focuses what it presses too, but leaves that to the click.
  item.addEventListener("focusin", (event) => {
    if (isOpen() && openedBy === "hover" && event.target.matches(":focus-visible")) openedBy = "focus";
  });
  item.addEventListener("focusout", (event) => {
    if (!item.contains(event.relatedTarget) && openedBy !== "hover") set(false);
  });

  // Escape closes the panel however it opened, with focus anywhere. Focus
  // returns to the button only from inside the panel, and without reopening
  // it: focus() from a script after a key press matches :focus-visible.
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || !isOpen()) return;
    const inside = item.contains(document.activeElement);
    set(false);
    if (inside && document.activeElement !== button) {
      suppressFocusOpen = true;
      button.focus({ preventScroll: true });
      suppressFocusOpen = false;
    }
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
    // The button is hidden once the window is wide enough for the header.
    if (button.checkVisibility()) button.focus({ preventScroll: true });
  });
  // The sheet fills the screen, so it has no backdrop to tap. A link within
  // the page closes it, so the page can scroll to the link.
  sheet.addEventListener("click", (event) => {
    if (event.target.closest('a[href*="#"]')) sheet.close();
  });
  // The sheet is for small screens; widening the window closes it.
  matchMedia("(min-width: 48rem)").addEventListener("change", (event) => {
    if (event.matches && sheet.open) sheet.close();
  });
}
