(() => {
  const out = [];
  const walk = (n) => {
    if (n.shadowRoot) walk(n.shadowRoot);
    for (const c of n.childNodes) {
      if (c.nodeType === 3) { const t = c.textContent.trim(); if (t) out.push(t); } else walk(c);
    }
  };
  walk(document.body);
  console.log('SPIKE_DUMP\n' + out.join('\n'));
})();
