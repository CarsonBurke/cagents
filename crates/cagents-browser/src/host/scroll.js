// Runs in a pane's main frame before the page's own scripts. `report` is
// native and stays in this closure: report(x, y) tells the browser where the
// page is scrolled to, once scrolling pauses, so a pane that closes reopens
// there. The function returned scrolls the page back to (x, y) when it
// reopens: at once if it is long enough, or else each time it grows, until it
// gets there, the person scrolls, clicks or types, or the page has been
// loaded a while.
//
// The page runs after this and may replace any built-in, so everything used
// later is taken now and called through `apply`.
(function (report) {
  'use strict';
  const view = globalThis;
  const apply = Reflect.apply;
  const getter = (object, name) => {
    for (let current = object; current; current = Object.getPrototypeOf(current)) {
      const descriptor = Object.getOwnPropertyDescriptor(current, name);
      if (descriptor && descriptor.get) return descriptor.get;
    }
    return () => undefined;
  };
  const get = (object, read) => apply(read, object, []);
  const documentOf = getter(view, 'document');
  const currentDocument = () => get(view, documentOf);
  const scrollXOf = getter(view, 'scrollX');
  const scrollYOf = getter(view, 'scrollY');
  const scrollTo = view.scrollTo;
  const readyStateOf = getter(Document.prototype, 'readyState');
  const rootOf = getter(Document.prototype, 'documentElement');
  const bodyOf = getter(Document.prototype, 'body');
  const persistedOf = getter(PageTransitionEvent.prototype, 'persisted');
  const eventTarget = getter(Event.prototype, 'target');
  const addListener = EventTarget.prototype.addEventListener;
  const setTimer = view.setTimeout;
  const clearTimer = view.clearTimeout;
  const performance = view.performance;
  const clock = Performance.prototype.now;
  const now = () => apply(clock, performance, []);
  const Observer = view.ResizeObserver;
  const observe = Observer && Observer.prototype.observe;
  const disconnect = Observer && Observer.prototype.disconnect;
  const abs = Math.abs;
  const min = Math.min;
  const listen = (type, listener) =>
    apply(addListener, view, [type, listener, { capture: true, passive: true }]);

  // How long scrolling must pause before the offset is reported, and the
  // longest a report waits while it goes on.
  const QUIET = 300;
  const LONGEST = 1000;
  // How long a restore keeps trying after the page's load event, and at
  // most in all.
  const AFTER_LOAD = 3000;
  const LONGEST_RESTORE = 15000;

  // An object rather than an array: destructuring an array would call the
  // iterator the page may have replaced.
  const position = () => ({ x: get(view, scrollXOf), y: get(view, scrollYOf) });

  // The offset last reported. A new document starts at its top, as the
  // browser already counts it.
  let reportedX = 0;
  let reportedY = 0;
  let timer = 0;
  let waitingSince = 0;

  const send = () => {
    timer = 0;
    const { x, y } = position();
    if (typeof x !== 'number' || typeof y !== 'number') return;
    if (x === reportedX && y === reportedY) return;
    reportedX = x;
    reportedY = y;
    report(x, y);
  };

  // The scroll a restore is bringing the page to, while it tries.
  let restoring = null;

  const scrolled = () => {
    // A restore's own steps say nothing; where it ends is reported.
    if (restoring) return;
    const at = now();
    if (timer) {
      apply(clearTimer, view, [timer]);
    } else {
      waitingSince = at;
    }
    timer = apply(setTimer, view, [send, min(QUIET, waitingSince + LONGEST - at)]);
  };

  const finishRestore = () => {
    if (!restoring) return;
    const { observer, giveUp } = restoring;
    restoring = null;
    if (observer) apply(disconnect, observer, []);
    apply(clearTimer, view, [giveUp]);
    scrolled();
  };

  // The page can scroll further each time it grows. The root and body may
  // not exist yet when a restore starts, so each attempt watches whichever
  // has appeared; a root sized to the viewport never grows, but its body
  // does.
  const watch = () => {
    if (!Observer) return;
    const document = currentDocument();
    // Indexed rather than iterated: the page may have replaced the
    // iterator.
    const reads = [rootOf, bodyOf];
    for (let index = 0; index < 2; index++) {
      const element = get(document, reads[index]);
      if (!element || element === restoring.watched[0] || element === restoring.watched[1]) {
        continue;
      }
      if (!restoring.observer) restoring.observer = new Observer(attempt);
      apply(observe, restoring.observer, [element]);
      restoring.watched[restoring.watched[0] ? 1 : 0] = element;
    }
  };

  const attempt = () => {
    if (!restoring) return;
    watch();
    // Instant even where the page asks for smooth scrolling, which would
    // leave it short of the offset when it is checked.
    apply(scrollTo, view, [{ left: restoring.x, top: restoring.y, behavior: 'instant' }]);
    const { x, y } = position();
    if (abs(x - restoring.x) < 1 && abs(y - restoring.y) < 1) finishRestore();
  };

  const giveUpIn = (delay) => {
    if (!restoring) return;
    apply(clearTimer, view, [restoring.giveUp]);
    restoring.giveUp = apply(setTimer, view, [finishRestore, delay]);
  };

  listen('scroll', (event) => {
    if (get(event, eventTarget) === currentDocument()) scrolled();
  });
  // The person moving the page ends a restore: where they put it stands.
  for (const type of ['wheel', 'keydown', 'pointerdown', 'touchstart']) {
    listen(type, (event) => {
      if (event.isTrusted) finishRestore();
    });
  }
  listen('DOMContentLoaded', (event) => {
    if (get(event, eventTarget) === currentDocument()) attempt();
  });
  // A page brought back from the back-forward cache keeps its offset but
  // fires no scroll for it, and the browser counted it at its top.
  listen('pageshow', (event) => {
    if (!get(event, persistedOf)) return;
    reportedX = 0;
    reportedY = 0;
    send();
  });
  listen('load', (event) => {
    if (restoring && get(event, eventTarget) === currentDocument()) {
      attempt();
      giveUpIn(AFTER_LOAD);
    }
  });
  return function (x, y) {
    if (typeof x !== 'number' || typeof y !== 'number') return;
    finishRestore();
    // The UI already holds (x, y) as this reopened page's scroll; if the
    // restore ends elsewhere — including (0, 0) — send() must report it.
    reportedX = x;
    reportedY = y;
    restoring = { x, y, observer: null, watched: [null, null], giveUp: 0 };
    giveUpIn(get(currentDocument(), readyStateOf) === 'complete' ? AFTER_LOAD : LONGEST_RESTORE);
    attempt();
  };
})
