// External agent for the #5557 CDP spike: Playwright attached over CEF's
// remote debugging port, driving pane "a" while the app's in-process session
// drives it too. Writes one JSON object to PW_OUT.
const { chromium } = require(process.env.PW_MODULE);
const fs = require('fs');
const port = process.env.CDP_PORT;
const seconds = Number(process.env.PW_SECONDS || 15);
const now = () => Number(process.hrtime.bigint() / 1000n) / 1000;
const r = { errors: [] };
const lat = {};
const time = async (name, f) => {
  const t = now();
  try {
    const v = await f();
    (lat[name] ||= []).push(now() - t);
    return v;
  } catch (e) {
    r.errors.push(`${name}: ${String(e).split('\n')[0].slice(0, 200)}`);
  }
};
const stats = (v) => {
  v = [...v].sort((a, b) => a - b);
  const q = (p) => Math.round(v[Math.round((v.length - 1) * p)] * 100) / 100;
  return { n: v.length, p50: q(0.5), p95: q(0.95), max: q(1) };
};
(async () => {
  const t0 = now();
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 15000 });
  r.connect_ms = Math.round(now() - t0);
  r.version = browser.version();
  const contexts = browser.contexts();
  r.contexts = contexts.length;
  r.pages = contexts.flatMap((c) => c.pages()).map((p) => p.url().replace(/^.*\//, ''));
  const page = contexts.flatMap((c) => c.pages()).find((p) => p.url().endsWith('#a'));
  const console_texts = [];
  page.on('console', (m) => console_texts.push(m.text()));
  const t_start = now();
  let i = 0, reloaded = false, snapshot = false;
  while (now() - t_start < seconds * 1000) {
    i++;
    await time('click', () => page.click('#btn', { timeout: 5000 }));
    await time('fill', () => page.fill('#inp', `pw-${i}`, { timeout: 5000 }));
    await time('evaluate', () => page.evaluate(() => window.__clicks));
    if (i % 5 === 0) {
      const png = await time('screenshot', () => page.screenshot({ timeout: 10000 }));
      if (png) r.screenshot_bytes = png.length;
    }
    if (!snapshot && now() - t_start > seconds * 300) {
      snapshot = true;
      const s = await time('aria_snapshot', () => page.locator('body').ariaSnapshot({ timeout: 5000 }));
      r.aria_snapshot = s;
    }
    if (!reloaded && now() - t_start > seconds * 600) {
      reloaded = true;
      await time('reload', () => page.reload({ timeout: 10000 }));
    }
  }
  r.iterations = i;
  r.final_clicks = await page.evaluate(() => window.__clicks).catch((e) => String(e));
  r.final_value = await page.inputValue('#inp').catch((e) => String(e));
  r.console_seen = console_texts.length;
  // Can an external client open a page in the embedder?
  const t_new = now();
  try {
    const p2 = await contexts[0].newPage();
    r.new_page = { ok: true, ms: Math.round(now() - t_new), url: p2.url() };
    await p2.close();
  } catch (e) {
    r.new_page = { ok: false, ms: Math.round(now() - t_new), error: String(e).split('\n')[0].slice(0, 300) };
  }
  try {
    const c2 = await browser.newContext();
    r.new_context = { ok: true };
    await c2.close();
  } catch (e) {
    r.new_context = { ok: false, error: String(e).split('\n')[0].slice(0, 300) };
  }
  // The same requests at the protocol level, on a browser-wide session.
  const cdp = await browser.newBrowserCDPSession();
  try {
    const t = await cdp.send('Target.createTarget', { url: 'about:blank#pw' });
    await new Promise((res) => setTimeout(res, 1000));
    const targets = (await cdp.send('Target.getTargets')).targetInfos;
    r.raw_create_target = { ok: true, targetId: t.targetId, listed: targets.some((x) => x.targetId === t.targetId), types: targets.map((x) => x.type + ' ' + x.url.replace(/^.*\//, '')) };
  } catch (e) {
    r.raw_create_target = { ok: false, error: String(e).split('\n')[0].slice(0, 300) };
  }
  r.latency_ms = Object.fromEntries(Object.entries(lat).map(([k, v]) => [k, stats(v)]));
  // PW_CLOSE=1: what Playwright's browser.close() does to the embedding app.
  if (process.env.PW_CLOSE === '1') {
    const t = now();
    await browser.close().catch((e) => r.errors.push(`close: ${e}`));
    r.close_ms = Math.round(now() - t);
  } else if (process.env.PW_CLOSE === 'raw') {
    const t = now();
    r.raw_browser_close = await cdp.send('Browser.close').then(() => 'ok', (e) => 'error: ' + String(e).split('\n')[0].slice(0, 200));
    r.close_ms = Math.round(now() - t);
  }
  fs.writeFileSync(process.env.PW_OUT, JSON.stringify(r));
  process.exit(0);
})().catch((e) => {
  r.fatal = String(e).slice(0, 500);
  fs.writeFileSync(process.env.PW_OUT, JSON.stringify(r));
  process.exit(1);
});
