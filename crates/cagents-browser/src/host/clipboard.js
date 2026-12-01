// Runs in every frame before the page's own scripts. `bridge` is native and
// stays in this closure: bridge('copy', text, selection) puts text on the
// system clipboard, selection saying it is the page's selection rather than
// text the page chose; bridge('paste') asks for the system clipboard's text
// and returns a token the returned function is later called with.
//
// The page runs after this and may replace any built-in, so everything used
// later is taken now and called through `apply`.
(function (bridge) {
  'use strict';
  const view = globalThis;
  const apply = Reflect.apply;
  const defineProperty = Object.defineProperty;
  const create = Object.create;
  const getter = (prototype, name) => {
    for (let object = prototype; object; object = Object.getPrototypeOf(object)) {
      const descriptor = Object.getOwnPropertyDescriptor(object, name);
      if (descriptor && descriptor.get) return descriptor.get;
    }
    return () => undefined;
  };
  const get = (object, read) => apply(read, object, []);
  // The window outlives its first document when that navigates within its
  // origin, so the document is looked up each time.
  const documentOf = getter(view, 'document');
  const currentDocument = () => get(view, documentOf);

  const addListener = EventTarget.prototype.addEventListener;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const stopImmediatePropagation = Event.prototype.stopImmediatePropagation;
  const preventDefault = Event.prototype.preventDefault;
  const composedPath = Event.prototype.composedPath;
  const defaultPrevented = getter(Event.prototype, 'defaultPrevented');
  const eventTarget = getter(Event.prototype, 'target');
  const eventType = getter(Event.prototype, 'type');
  const button = getter(MouseEvent.prototype, 'button');
  const clipboardData = getter(ClipboardEvent.prototype, 'clipboardData');
  const hasFocus = Document.prototype.hasFocus;
  const execCommand = Document.prototype.execCommand;
  const queryCommandEnabled = Document.prototype.queryCommandEnabled;
  const documentActiveElement = getter(Document.prototype, 'activeElement');
  const shadowActiveElement = getter(ShadowRoot.prototype, 'activeElement');
  const shadowRoot = getter(Element.prototype, 'shadowRoot');
  const localName = getter(Element.prototype, 'localName');
  const isConnected = getter(Node.prototype, 'isConnected');
  const inputType = getter(HTMLInputElement.prototype, 'type');
  const inputValue = getter(HTMLInputElement.prototype, 'value');
  const inputStart = getter(HTMLInputElement.prototype, 'selectionStart');
  const inputEnd = getter(HTMLInputElement.prototype, 'selectionEnd');
  const areaValue = getter(HTMLTextAreaElement.prototype, 'value');
  const areaStart = getter(HTMLTextAreaElement.prototype, 'selectionStart');
  const areaEnd = getter(HTMLTextAreaElement.prototype, 'selectionEnd');
  const getSelection = view.getSelection;
  const selectionText = Selection.prototype.toString;
  const slice = String.prototype.slice;
  const includes = Array.prototype.includes;
  const setData = DataTransfer.prototype.setData;
  const getData = DataTransfer.prototype.getData;
  const blobText = Blob.prototype.text;
  const then = Promise.prototype.then;
  const resolve = Promise.resolve.bind(Promise);
  const reject = Promise.reject.bind(Promise);
  const setTimer = view.setTimeout;
  const toString = String;
  const DataTransferClass = DataTransfer;
  const ClipboardEventClass = ClipboardEvent;
  const Exception = DOMException;
  const ArgumentError = TypeError;
  const policyOf = getter(Document.prototype, 'permissionsPolicy');
  const featurePolicyOf = getter(Document.prototype, 'featurePolicy');
  const Policy = view.PermissionsPolicy || view.FeaturePolicy;
  const allowsFeature = Policy && Policy.prototype.allowsFeature;
  const listen = (type, listener, capture) => apply(addListener, view, [type, listener, capture]);

  // The focused element, inside open shadow roots too.
  const activeElement = () => {
    let element = get(currentDocument(), documentActiveElement);
    for (;;) {
      const root = element && get(element, shadowRoot);
      const inner = root && get(root, shadowActiveElement);
      if (!inner) return element;
      element = inner;
    }
  };

  // What a copy or cut takes when the page leaves it to the browser: a text
  // field's own selection, or the document's. Password fields give nothing.
  const selectedText = () => {
    const element = activeElement();
    const tag = element && get(element, localName);
    if (tag === 'input' || tag === 'textarea') {
      const input = tag === 'input';
      if (input && get(element, inputType) === 'password') return '';
      let start = null;
      let end = null;
      try {
        start = get(element, input ? inputStart : areaStart);
        end = get(element, input ? inputEnd : areaEnd);
      } catch (_) {}
      if (typeof start === 'number' && typeof end === 'number') {
        return apply(slice, get(element, input ? inputValue : areaValue), [start, end]);
      }
    }
    const selection = apply(getSelection, view, []);
    return selection ? apply(selectionText, selection, []) : '';
  };

  // Copy and cut. Chromium's own clipboard is the whole browser's, read by
  // any page's native paste, so nothing a page copies may reach it: the
  // browser's event stops here, before the page's listeners, and the page
  // gets one of its own with data only it holds. Its text then goes to the
  // system clipboard: the page's own if it cancelled the event, else what
  // was selected once the page's listeners ran, which may have changed the
  // selection on the way.
  const onCopy = (event) => {
    if (!event.isTrusted) return;
    apply(stopImmediatePropagation, event, []);
    apply(preventDefault, event, []);
    const kind = get(event, eventType);
    // Chromium writes the cancelled event's data, left empty here, in place
    // of whatever its clipboard held.
    const own = get(event, clipboardData);
    if (own) {
      try {
        apply(setData, own, ['text/plain', '']);
      } catch (_) {}
    }
    const path = apply(composedPath, event, []);
    const target = path[0] || get(event, eventTarget);
    const data = new DataTransferClass();
    const copy = new ClipboardEventClass(kind, {
      clipboardData: data,
      bubbles: true,
      cancelable: true,
      composed: true,
    });
    if (!apply(dispatch, target, [copy])) {
      const text = apply(getData, data, ['text/plain']);
      if (text) bridge('copy', text, false);
      return;
    }
    // A cut the page left to the browser takes only a selection it can
    // edit, and removes it.
    const cut = kind === 'cut';
    if (cut && !apply(queryCommandEnabled, currentDocument(), ['delete'])) return;
    const text = selectedText();
    if (!text) return;
    bridge('copy', text, true);
    if (cut) apply(execCommand, currentDocument(), ['delete', false]);
  };
  listen('copy', onCopy, true);
  listen('cut', onCopy, true);

  // Paste: Chromium's own paste event carries Chromium's clipboard, not the
  // system's, so it stops here and a paste with the system's text follows.
  // A middle click pastes Chromium's selection buffer, which the whole
  // browser would share, so that paste is refused outright.
  const pastes = create(null);
  let middleClick = false;
  listen(
    'mouseup',
    (event) => {
      if (event.isTrusted && get(event, button) === 1) {
        middleClick = true;
        apply(setTimer, view, [
          () => {
            middleClick = false;
          },
          0,
        ]);
      }
    },
    true,
  );
  listen(
    'paste',
    (event) => {
      if (!event.isTrusted) return;
      apply(stopImmediatePropagation, event, []);
      apply(preventDefault, event, []);
      if (middleClick) return;
      const token = bridge('paste');
      if (typeof token === 'number') {
        const path = apply(composedPath, event, []);
        pastes[token] = { target: path[0] || get(event, eventTarget), focus: activeElement() };
      }
    },
    true,
  );

  // navigator.clipboard writes text the same way, from a focused document
  // the permissions policy lets write, as Chromium requires. Other kinds of
  // content can't reach the system, and the clipboard isn't read.
  // The methods go on the instance: Blink fills in the clipboard's prototype
  // after this runs. Its own methods, still on the prototype, reach only
  // Chromium's clipboard, never the system's.
  const clipboard = view.navigator && view.navigator.clipboard;
  if (clipboard) {
    const refuse = (message) => reject(new Exception(message, 'NotAllowedError'));
    const focused = () => {
      try {
        return apply(hasFocus, currentDocument(), []);
      } catch (_) {
        return false;
      }
    };
    const allowed = () => {
      try {
        const doc = currentDocument();
        const policy = get(doc, policyOf) || get(doc, featurePolicyOf);
        return !policy || !allowsFeature || apply(allowsFeature, policy, ['clipboard-write']);
      } catch (_) {
        return false;
      }
    };
    const refusal = () => {
      if (!allowed()) return 'Writing to the clipboard is not allowed here.';
      if (!focused()) return 'Document is not focused.';
      return null;
    };
    const define = (name, value) =>
      defineProperty(clipboard, name, { configurable: true, writable: true, value });
    define('writeText', function writeText(text) {
      if (arguments.length < 1) {
        return reject(new ArgumentError('writeText needs the text to write.'));
      }
      const refused = refusal();
      if (refused) return refuse(refused);
      bridge('copy', toString(text), false);
      return resolve();
    });
    define('write', function write(items) {
      const refused = refusal();
      if (refused) return refuse(refused);
      const item = items && items[0];
      const types = (item && item.types) || [];
      if (!apply(includes, types, ['text/plain'])) {
        return refuse('Only text can be copied from this page.');
      }
      const blob = resolve(item.getType('text/plain'));
      const text = apply(then, blob, [(blob) => (typeof blob === 'string' ? blob : apply(blobText, blob, []))]);
      return apply(then, text, [
        (text) => {
          // The page may have lost focus while its text was read.
          const refused = refusal();
          if (refused) throw new Exception(refused, 'NotAllowedError');
          bridge('copy', toString(text), false);
        },
      ]);
    });
    const unreadable = () => refuse('This page cannot read the clipboard.');
    define('readText', function readText() {
      return unreadable();
    });
    define('read', function read() {
      return unreadable();
    });
  }

  // Whether this window's document runs listeners, these included. One that
  // may not run scripts, such as a sandboxed frame without allow-scripts
  // that its parent reached into, or a document that replaced such a
  // frame's first one in the same window, runs none; the browser then does
  // its copies and pastes instead. The renderer asks again as the document
  // or its focus changes.
  const EventTargetClass = EventTarget;
  const EventClass = Event;
  const live = () => {
    let ran = false;
    const probe = new EventTargetClass();
    apply(addListener, probe, [
      'probe',
      () => {
        ran = true;
      },
    ]);
    apply(dispatch, probe, [new EventClass('probe')]);
    return ran;
  };
  if (!live()) return null;

  // Finishes a paste with the system clipboard's text, or null for none.
  const finishPaste = function (token, text) {
    const paste = pastes[token];
    delete pastes[token];
    if (!paste || typeof text !== 'string' || !get(paste.target, isConnected)) return;
    const data = new DataTransferClass();
    apply(setData, data, ['text/plain', text]);
    const event = new ClipboardEventClass('paste', {
      clipboardData: data,
      bubbles: true,
      cancelable: true,
      composed: true,
    });
    // Inserted only where the paste started: focus may have moved on.
    if (apply(dispatch, paste.target, [event]) && activeElement() === paste.focus) {
      apply(execCommand, currentDocument(), ['insertText', false, text]);
    }
  };
  defineProperty(finishPaste, 'live', { value: live });
  return finishPaste;
})
