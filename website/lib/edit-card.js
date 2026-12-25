// A file's edit card, as the app's transcript draws it
// (crates/cagents-ui-transcript/src/chat_ui/edit_card.rs): a heading with the
// path, what happened to the file and its counts, then its first changed
// lines in their syntax's colours on the diff's row tints, with only the
// words a replaced line changed picked out, as the repository diff
// (crates/cagents-ui-kit/src/diff_view.rs) draws them. A new file's lines are
// plain code, and a deleted file's card is its heading alone.
//
// Replaced lines are paired as diff_view's replacement_changes pairs them in a
// hunk of up to 2304 line pairs (removed times added); the app first splits a
// larger one at the lines that differ only in indentation, which this doesn't.
// Their changed words come from a longest common subsequence of their
// tokens, which agrees with the app's histogram diff on lines like these. The tokens are
// told apart by a small Rust tokenizer, into the scopes syntect's Rust
// grammar gives them, which lib/themes.js colours per theme, as each
// theme's syntax palette does.
import { escapeHtml } from "./html.js";

// --- Replaced lines and their changed words (diff_view.rs) -----------------

const isWordChar = (character) => /[\p{L}\p{N}_]/u.test(character);
const isAlphanumeric = (character) => /[\p{L}\p{N}]/u.test(character);

// A line's words, sorted, for telling which removed line an added line
// replaced: runs of letters, digits and underscores with a letter or digit.
const lineWords = (text) => text.split(/[^\p{L}\p{N}_]/u).filter((word) => [...word].some(isAlphanumeric)).sort();

// Dice overlap of the words' bytes, a word counted only as often as it is on
// both sides; under 30% shared, none at all.
function similarity(before, after) {
  const total = [...before, ...after].reduce((sum, word) => sum + word.length, 0);
  if (total === 0) return 0;
  let shared = 0;
  for (let old = 0, now = 0; old < before.length && now < after.length;) {
    if (before[old] < after[now]) old += 1;
    else if (before[old] > after[now]) now += 1;
    else {
      shared += before[old].length;
      old += 1;
      now += 1;
    }
  }
  return shared * 10 < total * 3 ? 0 : Math.floor((shared * 2000) / total);
}

// Which removed line each added line replaced, as [removed, added] index
// pairs in order: the monotonic alignment with the most similarity.
export function replacementMatches(removed, added) {
  if (!removed.length || !added.length) return [];
  const columns = added.length + 1;
  const oldWords = removed.map(lineWords);
  const newWords = added.map(lineWords);
  const scores = new Array((removed.length + 1) * columns).fill(0);
  const directions = new Array(scores.length).fill(0);
  oldWords.forEach((before, old) => newWords.forEach((after, now) => {
    const score = similarity(before, after);
    const cell = (old + 1) * columns + now + 1;
    const above = scores[cell - columns];
    const left = scores[cell - 1];
    const paired = scores[cell - columns - 1] + score;
    if (score !== 0 && paired >= Math.max(above, left)) [scores[cell], directions[cell]] = [paired, 1];
    else if (above >= left) [scores[cell], directions[cell]] = [above, 2];
    else [scores[cell], directions[cell]] = [left, 3];
  }));
  const matches = [];
  for (let old = removed.length, now = added.length; old && now;) {
    const direction = directions[old * columns + now];
    if (direction === 1) matches.push([(old -= 1), (now -= 1)]);
    else if (direction === 2) old -= 1;
    else now -= 1;
  }
  return matches.reverse();
}

// A line as tokens: runs of word characters, runs of whitespace, and each
// other character alone, as [start, end] offsets.
export function wordRanges(text) {
  const ranges = [];
  let previous = 0;
  for (let at = 0; at < text.length;) {
    const character = String.fromCodePoint(text.codePointAt(at));
    const kind = /\s/u.test(character) ? 1 : isWordChar(character) ? 2 : 0;
    const end = at + character.length;
    if (kind !== 0 && kind === previous) ranges.at(-1)[1] = end;
    else ranges.push([at, end]);
    previous = kind;
    at = end;
  }
  return ranges;
}

// The tokens of `before` and `after` that a longest common subsequence
// leaves out, as runs [beforeStart, beforeEnd, afterStart, afterEnd] of token
// indices: the hunks a token diff finds.
function tokenHunks(before, after) {
  const rows = before.length + 1;
  const columns = after.length + 1;
  const common = Array.from({ length: rows }, () => new Array(columns).fill(0));
  for (let old = before.length - 1; old >= 0; old -= 1) {
    for (let now = after.length - 1; now >= 0; now -= 1) {
      common[old][now] = before[old] === after[now] ? common[old + 1][now + 1] + 1 : Math.max(common[old + 1][now], common[old][now + 1]);
    }
  }
  // Walk the alignment, gathering each run of unmatched tokens between two
  // matched ones into a hunk.
  const hunks = [];
  let hunk = null;
  let old = 0;
  let now = 0;
  while (old < before.length || now < after.length) {
    if (old < before.length && now < after.length && before[old] === after[now]) {
      if (hunk) hunks.push(hunk);
      hunk = null;
      old += 1;
      now += 1;
      continue;
    }
    hunk ??= [old, old, now, now];
    if (now < after.length && (old === before.length || common[old][now + 1] >= common[old + 1][now])) now += 1;
    else old += 1;
    [hunk[1], hunk[3]] = [old, now];
  }
  if (hunk) hunks.push(hunk);
  return hunks;
}

const wholeLine = (text) => (text ? [[0, text.length]] : []);

// The changed stretches of a replaced line and of its replacement, as
// character ranges of each.
export function intralineChanges(before, after) {
  if (before === after) return [[], []];
  if (!before || !after) return [wholeLine(before), wholeLine(after)];
  const oldTokens = wordRanges(before);
  const newTokens = wordRanges(after);
  const text = (line, tokens) => tokens.map(([start, end]) => line.slice(start, end));
  const oldChanged = [];
  const newChanged = [];
  for (const hunk of tokenHunks(text(before, oldTokens), text(after, newTokens))) {
    const [oldStart, oldEnd, newStart, newEnd] = hunk;
    if (oldEnd > oldStart) oldChanged.push([oldTokens[oldStart][0], oldTokens[oldEnd - 1][1]]);
    if (newEnd > newStart) newChanged.push([newTokens[newStart][0], newTokens[newEnd - 1][1]]);
  }
  return [oldChanged, newChanged];
}

// Each removed and added line's changed stretches: words, for a line paired
// with the one that replaced it, and otherwise the whole line.
export function replacementChanges(removed, added) {
  const before = removed.map(wholeLine);
  const after = added.map(wholeLine);
  for (const [old, now] of replacementMatches(removed, added)) {
    [before[old], after[now]] = intralineChanges(removed[old], added[now]);
  }
  return [before, after];
}

// --- Rust tokens ----------------------------------------------------------
//
// The scopes syntect's Rust grammar gives the tokens these cards show, by
// the names lib/themes.js colours them under; a token with none is drawn in
// the theme's text colour. Words the grammar leaves unscoped, such as
// `async`, `await`, most type names and a path's function, stay plain here
// too, as they do in the app.

const STORAGE = new Set(["let", "fn", "pub", "mut", "const", "static", "struct", "enum", "impl", "trait", "type", "mod", "use", "crate", "move", "ref", "dyn", "unsafe", "extern", "where"]);
const KEYWORDS = new Set(["if", "else", "match", "for", "while", "loop", "return", "break", "continue", "in", "as"]);
const LANGUAGE = new Set(["self", "Self"]);
// The standard library's types and variants, which the grammar scopes as
// support.type.
const BUILTINS = new Set(["Result", "Option", "Ok", "Err", "Some", "None", "String", "Vec", "Box"]);

const RUST = new RegExp([
  String.raw`(?<comment>//.*)`,
  String.raw`(?<string>"(?:\\.|[^"\\])*")`,
  String.raw`(?<number>\b\d[\d_]*(?:\.\d[\d_]*)?(?:[iu](?:8|16|32|64|128|size)|f32|f64)?\b)`,
  String.raw`(?<attribute>#!?\[[^\]]*\])`,
  String.raw`(?<word>[A-Za-z_][A-Za-z0-9_]*)`,
  // Paths, arrows and a generic's angle brackets are punctuation, drawn
  // plain; the rest are operators.
  String.raw`(?<punctuation>::|->|<(?!=)|>(?!=))`,
  String.raw`(?<operator>=>|[<>=!]=|&&|\|\||[-+*/%^!=&|?]|\.\.=?)`,
  String.raw`(?<other>\s+|.)`,
].join("|"), "gu");

// The line's tokens as [text, scope] pairs, scope null for plain text.
export function rustTokens(line) {
  const tokens = [];
  const signature = /\bfn\b/.test(line);
  for (const match of line.matchAll(RUST)) {
    const [text] = match;
    const { comment, string, number, attribute, word, operator } = match.groups;
    const rest = line.slice(match.index + text.length);
    const before = line.slice(0, match.index);
    if (comment !== undefined) tokens.push([text, "comment"]);
    // The quotes are punctuation, which some palettes draw apart.
    else if (string !== undefined) tokens.push(['"', "quote"], [text.slice(1, -1), "string"], ['"', "quote"]);
    else if (number !== undefined) tokens.push([text, "number"]);
    // An attribute's words, between plain marks.
    else if (attribute !== undefined) for (const [part] of text.matchAll(/[A-Za-z_]\w*|[^A-Za-z_]+/g)) tokens.push([part, /^\w/.test(part) ? "attribute" : null]);
    else if (operator !== undefined || text === "_") tokens.push([text, "operator"]);
    else if (word !== undefined) {
      let scope = null;
      if (STORAGE.has(word)) scope = "storage";
      else if (KEYWORDS.has(word)) scope = "keyword";
      else if (LANGUAGE.has(word)) scope = "self";
      else if (BUILTINS.has(word)) scope = "builtin";
      else if (/^\s*\(/.test(rest) && /\bfn\s+$/.test(before)) scope = "definition";
      else if (/^\s*\(/.test(rest) && /\.\s*$/.test(before)) scope = "method";
      else if (signature && /^\s*:(?!:)/.test(rest) && before.includes("(")) scope = "parameter";
      tokens.push([text, scope]);
    } else tokens.push([text, null]);
  }
  return tokens;
}

// --- The card ------------------------------------------------------------

// What happened to a file, as the heading names it, and its icon.
const CHANGES = {
  edited: { icon: "diff" },
  added: { icon: "added-file", label: "New file" },
  deleted: { icon: "delete", label: "Deleted" },
};

// Leading spaces a hunk's non-blank lines share, which the card leaves off.
function cuts(lines) {
  const indent = (text) => text.length - text.replace(/^ +/, "").length;
  const indents = lines.filter(([, text]) => text.trim()).map(([, text]) => indent(text));
  const common = indents.length ? Math.min(...indents) : 0;
  return lines.map(([, text]) => Math.min(common, indent(text)));
}

// The stretches a line is drawn in from character `cut` on: its tokens,
// split where a changed stretch starts or ends, as [text, scope, emphasised].
function stretches(text, cut, changed) {
  const emphasised = changed.length === 1 && changed[0][0] === 0 && changed[0][1] === text.length ? [] : changed;
  const pieces = [];
  let at = 0;
  for (const [token, scope] of rustTokens(text)) {
    const end = at + token.length;
    const bounds = new Set([at, end]);
    for (const [start, stop] of emphasised) for (const edge of [start, stop]) if (edge > at && edge < end) bounds.add(edge);
    const edges = [...bounds].sort((a, b) => a - b);
    for (let index = 0; index + 1 < edges.length; index += 1) {
      const [start, stop] = [Math.max(edges[index], cut), edges[index + 1]];
      if (stop <= start) continue;
      const marked = emphasised.some(([from, to]) => start >= from && stop <= to);
      const last = pieces.at(-1);
      if (last && last[1] === scope && last[2] === marked) last[0] += text.slice(start, stop);
      else pieces.push([text.slice(start, stop), scope, marked]);
    }
    at = end;
  }
  return pieces;
}

const lineHtml = (kind, text, cut, changed) => {
  const marker = { add: "+", del: "−", plain: "" }[kind];
  const code = stretches(text, cut, changed).map(([piece, scope, marked]) => {
    return `<span class="s-${scope ?? "plain"}${marked ? " a-em" : ""}">${escapeHtml(piece)}</span>`;
  }).join("");
  return `<div class="a-line a-${kind}"><span class="a-sign">${marker}</span><span class="a-text">${code}</span></div>`;
};

const counts = (added, removed) => [added && `<span class="a-plus">+${added}</span>`, removed && `<span class="a-minus">−${removed}</span>`].filter(Boolean).join("");

// `lines` are [sign, text] pairs, "-" for a removed line and "+" for an
// added one, in the patch's order, with ["@@"] where the next hunk starts.
// The card shows them under a heading counting `added` and `removed` lines,
// with a note of how many more it leaves out.
export function editCard(file, { change = "edited", added = 0, removed = 0, lines = [], icon } = {}) {
  const { icon: changeIcon, label } = CHANGES[change];
  const head = `<div class="a-diff-head">${icon(changeIcon)}<span class="a-path">${escapeHtml(file)}</span>${label ? `<small>${label}</small>` : ""}${counts(added, removed)}</div>`;
  if (change === "deleted") return `<div class="a-diff">${head}</div>`;
  const hunks = [[]];
  for (const line of lines) {
    if (line[0] === "@@") hunks.push([]);
    else hunks.at(-1).push(line);
  }
  const rows = hunks.filter((hunk) => hunk.length).map((hunk) => {
    const side = (sign) => hunk.filter(([mark]) => mark === sign).map(([, text]) => text);
    const [before, after] = replacementChanges(side("-"), side("+"));
    const cut = cuts(hunk);
    const changed = { "-": before, "+": after };
    const taken = { "-": 0, "+": 0 };
    // A new file's lines are all added: drawn as the code they are.
    const kind = (sign) => (change === "added" ? "plain" : sign === "+" ? "add" : "del");
    return hunk.map(([sign, text], index) => lineHtml(kind(sign), text, cut[index], changed[sign][taken[sign]++])).join("");
  });
  const shown = lines.filter(([sign]) => sign !== "@@").length;
  const hidden = added + removed - shown;
  const more = hidden > 0 ? `<div class="a-more">${hidden} more ${hidden === 1 ? "line" : "lines"}</div>` : "";
  return `<div class="a-diff">${head}${rows.join(`<div class="a-hunk"></div>`)}${more}</div>`;
}
