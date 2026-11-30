// Runs in every frame before the page's own scripts. `bridge` is native and
// stays in this closure: bridge('copy', text, selection) puts text on the
// system clipboard, selection saying it is the page's selection rather than
// text the page chose; bridge('paste') asks for the system clipboard's text and
// returns a token the returned function is later called with.
(function (bridge) {
  'use strict';
  const view = globalThis;
  const doc = view.document;
  const addListener = EventTarget.prototype.addEventListener;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const hasFocus = Document.prototype.hasFocus;
  const execCommand = Document.prototype.execCommand;
  const getSelection = view.getSelection;
  const setTimer = view.setTimeout;
  const defineProperty = Object.defineProperty;
  const listen = (type, listener) => addListener.call(view, type, listener, true);

  // The focused element, inside open shadow roots too.
  const activeElement = () => {
    let element = doc.activeElement;
    while (element && element.shadowRoot && element.shadowRoot.activeElement) {
      element = element.shadowRoot.activeElement;
    }
    return element;
  };

  // What a copy or cut takes when the page leaves it to the browser: a text
  // field's own selection, or the document's. Password fields give nothing.
  const selectedText = () => {
    const element = activeElement();
    const tag = element && element.localName;
    if (tag === 'input' || tag === 'textarea') {
      if (tag === 'input' && element.type === 'password') return '';
      let start = null;
      let end = null;
      try {
        start = element.selectionStart;
        end = element.selectionEnd;
      } catch (_) {}
      if (typeof start === 'number' && typeof end === 'number') {
        return element.value.slice(start, end);
      }
    }
    const selection = getSelection.call(view);
    return selection ? selection.toString() : '';
  };

  const plain = (type) => {
    const kind = String(type).toLowerCase();
    return kind === 'text' || kind === 'text/plain';
  };

  // Copy and cut: once the page's listeners have run, the page's own text if
  // it cancelled the event, else the selection. A copy reads it then, as the
  // listeners may have selected something; a cut has removed it by then, so
  // it is read first.
  const onCopy = (event) => {
    if (!event.isTrusted) return;
    const record = { selection: selectedText(), set: null };
    const cut = event.type === 'cut';
    const data = event.clipboardData;
    if (data) {
      const setData = data.setData;
      const clearData = data.clearData;
      // On this event's data only, which no longer reads back once the
      // event is over.
      defineProperty(data, 'setData', {
        configurable: true,
        value: function setData_(type, value) {
          const result = setData.apply(this, arguments);
          if (plain(type)) record.set = String(value);
          return result;
        },
      });
      defineProperty(data, 'clearData', {
        configurable: true,
        value: function clearData_(type) {
          const result = clearData.apply(this, arguments);
          if (type === undefined || plain(type)) record.set = null;
          return result;
        },
      });
    }
    setTimer(() => {
      if (event.defaultPrevented) {
        if (record.set) bridge('copy', record.set, false);
        return;
      }
      const text = (!cut && selectedText()) || record.selection;
      if (text) bridge('copy', text, true);
    }, 0);
  };
  listen('copy', onCopy);
  listen('cut', onCopy);

  // Paste: Chromium's own paste event carries Chromium's clipboard, not the
  // system's, so it stops here and a paste with the system's text follows.
  // A middle click pastes the primary selection, which Chromium keeps.
  const pastes = new Map();
  let middleClick = false;
  listen('mouseup', (event) => {
    if (event.isTrusted && event.button === 1) {
      middleClick = true;
      setTimer(() => {
        middleClick = false;
      }, 0);
    }
  });
  listen('paste', (event) => {
    if (!event.isTrusted || middleClick) return;
    event.stopImmediatePropagation();
    event.preventDefault();
    const token = bridge('paste');
    if (typeof token === 'number') {
      const path = event.composedPath();
      pastes.set(token, { target: path[0] || event.target, focus: activeElement() });
    }
  });

  // navigator.clipboard writes text the same way, from a focused document as
  // Chromium requires. Other kinds of content can't reach the system.
  const clipboard = view.navigator && view.navigator.clipboard;
  if (clipboard) {
    const refuse = (message) => Promise.reject(new DOMException(message, 'NotAllowedError'));
    const focused = () => {
      try {
        return hasFocus.call(doc);
      } catch (_) {
        return false;
      }
    };
    // An iframe writes only where its embedder allows it.
    const policy = doc.permissionsPolicy || doc.featurePolicy;
    const allowed = () => {
      try {
        return !policy || policy.allowsFeature('clipboard-write');
      } catch (_) {
        return true;
      }
    };
    const permitted = () => {
      if (!allowed()) return 'Writing to the clipboard is not allowed here.';
      if (!focused()) return 'Document is not focused.';
      return null;
    };
    const define = (name, value) =>
      defineProperty(clipboard, name, { configurable: true, writable: true, value });
    define('writeText', function writeText(text) {
      if (arguments.length < 1) {
        return Promise.reject(new TypeError('writeText needs the text to write.'));
      }
      const refusal = permitted();
      if (refusal) return refuse(refusal);
      bridge('copy', String(text), false);
      return Promise.resolve();
    });
    define('write', function write(items) {
      const refusal = permitted();
      if (refusal) return refuse(refusal);
      const item = items && items[0];
      const types = (item && item.types) || [];
      if (!Array.prototype.includes.call(types, 'text/plain')) {
        return refuse('Only text can be copied from this page.');
      }
      return Promise.resolve(item.getType('text/plain'))
        .then((blob) => (typeof blob === 'string' ? blob : blob.text()))
        .then((text) => {
          bridge('copy', String(text), false);
        });
    });
  }

  // Finishes a paste with the system clipboard's text, or null for none.
  return function finishPaste(token, text) {
    const paste = pastes.get(token);
    pastes.delete(token);
    if (!paste || typeof text !== 'string' || !paste.target.isConnected) return;
    const data = new DataTransfer();
    data.setData('text/plain', text);
    const event = new ClipboardEvent('paste', {
      clipboardData: data,
      bubbles: true,
      cancelable: true,
      composed: true,
    });
    // Inserted only where the paste started: focus may have moved on.
    if (dispatch.call(paste.target, event) && activeElement() === paste.focus) {
      execCommand.call(doc, 'insertText', false, text);
    }
  };
})
