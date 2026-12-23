import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { HERO } from "../lib/app-scenes.js";
import { NAMED_THEMES, contrast, defaultAccents, onPane, renderHeroWindow, renderThemeShowcase, terminalPalettes, themes } from "../lib/themes.js";

const settings = readFileSync(new URL("../../crates/cagents-settings/src/lib.rs", import.meta.url), "utf8");

test("the showcase reads every palette it draws from the app's terminal themes", () => {
  const palettes = terminalPalettes();
  for (const name of ["Dark", "Light", ...NAMED_THEMES.map(([, , variant]) => variant)]) {
    assert.ok(palettes[name], `theme.rs lost the ${name} palette`);
    assert.match(palettes[name].bg, /^#[0-9a-f]{6}$/i);
  }
  assert.equal(palettes.Dracula.bg, "#282a36");
  assert.equal(palettes.Dracula.ansi[4], "#bd93f9");
});

test("the showcase offers exactly the app's themes, in the settings' order", () => {
  // AppTheme's variants after System, with the TerminalTheme each resolves through.
  const variants = [...settings.matchAll(/Self::(\w+) => Some\(TerminalTheme::(\w+)\),/g)].map(([, app, terminal]) => [app, terminal]);
  assert.deepEqual(variants, NAMED_THEMES.map(([, , variant]) => [variant, variant]));
  for (const [key] of NAMED_THEMES) assert.match(settings, new RegExp(`=> "${key}"`), `settings.rs has no ${key} theme`);
  assert.deepEqual(themes().map(({ key }) => key).slice(0, 2), ["dark", "light"]);
});

test("Dark and Light take the app's default accent, and it reads on their surfaces", () => {
  const accents = defaultAccents();
  const [dark, light] = themes();
  assert.equal(dark.colours.accent, accents.dark);
  assert.equal(light.colours.accent, accents.light);
  for (const { name, colours } of [dark, light]) {
    for (const ground of [colours.bg, colours.surface, colours.selected]) {
      assert.ok(contrast(colours.accent, ground) >= 4.5, `${name}'s accent is illegible on ${ground}`);
    }
  }
  assert.throws(() => defaultAccents("const OTHER: (u8, u8, u8) = (0, 0, 0);"), /DEFAULT_ACCENT_ON_DARK/);
});

test("every gauge sweeps in the accent and every footer names its account", () => {
  const html = renderHeroWindow();
  assert.doesNotMatch(html, /a-ring [^"]/, "a gauge drawn in another colour");
  const footers = [...html.matchAll(/<div class="a-chips">([\s\S]*?)<\/div><\/div>/g)];
  assert.ok(footers.length > 0);
  for (const footer of footers) {
    assert.match(footer[1], /^<span class="a-who">[\s\S]*?<span class="a-owner">[^<]+<\/span>/);
  }
});

test("one window previews every palette in settings order, with one initial choice", () => {
  const html = renderThemeShowcase("<header></header>");
  const choices = [...html.matchAll(/type="radio" name="preview-theme" value="([^"]+)"( checked)?/g)];
  assert.deepEqual(choices.map(([, key]) => key), themes().map(({ key }) => key));
  assert.deepEqual(choices.filter(([, , checked]) => checked).map(([, key]) => key), ["catppuccin_mocha"]);
  assert.equal(html.match(/class="a-window"/g).length, 1);
  assert.match(html, /<legend[^>]*>Preview an app theme<\/legend>/);
  for (const { key, name, colours } of themes()) {
    assert.ok(html.includes(`<span class="theme-palette"></span>${name}</span>`));
    assert.ok(html.includes(`.theme-showcase:has(input[value="${key}"]:checked) .theme-frame {--t-bg:${colours.bg};`));
  }
  assert.doesNotMatch(html, /<button|tabindex|aria-live/);
  // The hero carries the sprite both windows draw from.
  const sprite = renderHeroWindow();
  for (const [, icon] of `${html}${sprite}`.matchAll(/<use href="#app-icon-([\w-]+)"/g)) assert.match(sprite, new RegExp(`<symbol id="app-icon-${icon}"`));
});

test("every channel in the hero opens its own panes and tabs", () => {
  const html = renderHeroWindow();
  const channels = Object.keys(HERO.channels);
  const rows = [...html.matchAll(/<button type="button" class="a-row[^"]*" data-channel="([\w-]+)"/g)].map(([, key]) => key);
  assert.deepEqual(rows.toSorted(), channels.toSorted(), "one sidebar row per channel");
  for (const key of channels) {
    const sets = [...html.matchAll(new RegExp(`data-set="${key}"`, "g"))];
    assert.equal(sets.length, 2, `${key} has a strip and a row of tabs`);
  }
  assert.equal([...html.matchAll(/aria-current="true"/g)].length, 1 + channels.length, "one current row, and one current tab per channel");
  assert.doesNotMatch(html, /class="a-window" aria-hidden/, "the hero is reachable");
});

test("each of the hero's pickers checks exactly the current choice", () => {
  const html = renderHeroWindow();
  const menus = [...html.matchAll(/<div class="a-menu" role="menu"[\s\S]*?<\/div>/g)].map(([menu]) => menu);
  const chats = Object.values(HERO.channels).flatMap(({ panes }) => panes).filter(({ kind }) => kind === "chat");
  // A started chat keeps its account: only its model and permissions are pickers.
  assert.equal(menus.length, 2 * chats.length);
  assert.doesNotMatch(html, /data-menu="account"[^>]*class="a-chip"|class="a-chip"[^>]*data-menu="account"/);
  for (const menu of menus) assert.equal([...menu.matchAll(/aria-checked="true"/g)].length, 1, menu);
});

test("Dark and Light terminals take the pane's colours as the app derives them", () => {
  // The expectations of theme.rs's own test of TerminalPalette::on_pane.
  const source = readFileSync(new URL("../../crates/cagents-settings/src/theme.rs", import.meta.url), "utf8");
  const body = source.slice(source.indexOf("fn presets_on_cosmic_panes_keep_their_colors_as_readable_as_designed"));
  const cases = [...body.matchAll(/TerminalTheme::(\w+)\s*\.palette\(\)\s*\.on_pane\(pane\(0x(\w{6}), 0x(\w{6})\)\);\s*assert_eq!\(\s*\w+\.ansi\.map\(\|color\| color\.0\),\s*\[([^\]]+)\]/g)].slice(0, 2);
  assert.equal(cases.length, 2, "theme.rs's on_pane test moved");
  const palettes = terminalPalettes();
  for (const [, name, bg, fg, expected] of cases) {
    const ansi = expected.split(",").map((value) => value.trim()).filter(Boolean).map((value) => `#${value.slice(2)}`);
    assert.deepEqual(onPane(palettes[name], { bg: `#${bg}`, fg: `#${fg}` }).ansi, ansi, name);
  }
  const [dark, light] = themes();
  assert.equal(dark.colours["term-bg"], dark.colours.bg);
  assert.equal(light.colours["term-red"], "#a31822");
});

test("the hero draws only what the app does", () => {
  const html = renderHeroWindow();
  // A channel's badge counts its agents and terminals.
  assert.match(html, /data-channel="webhooks"[^>]*aria-label="Retry failed webhook deliveries, 3 members/);
  // An approval has no default answer, and refusing comes first.
  const approval = html.match(/<div class="a-request a-approval">[\s\S]*?<\/div><\/div>/)[0];
  assert.doesNotMatch(approval, /a-primary/);
  assert.deepEqual([...approval.matchAll(/data-answer="([^"]+)"/g)].map(([, name]) => name), ["Deny", "Allow once", "Allow for session"]);
  assert.match(approval, /Working directory: \//);
  // An account named for its provider is said once.
  assert.doesNotMatch(html, /aria-label="Muse, Muse/);
  // Allowances reset on a 24-hour clock.
  assert.doesNotMatch(html, /\d (AM|PM)/);
});

test("every answer in the hero plays an outcome, and the showcase offers none", () => {
  const html = renderHeroWindow();
  const buttons = [...html.matchAll(/<button type="button" class="a-button[^"]*" data-answer="([^"]+)">/g)].map(([, name]) => name);
  const outcomes = [...html.matchAll(/<template data-answer="([^"]+)"/g)].map(([, name]) => name);
  assert.ok(buttons.length >= 6);
  assert.deepEqual(buttons.toSorted(), outcomes.toSorted());
  assert.doesNotMatch(renderThemeShowcase("<header></header>"), /<button[^>]*data-answer|<template/);
});
