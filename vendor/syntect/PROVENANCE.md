# syntect 5.3.0 that asks only the patterns that can match

Base: the crates.io `syntect` 5.3.0 source archive, package checksum
`656b45c05d95a5704399aeef6bd0ddec7b2b3531b7c9e900abbf7c4d2190c925`, made from
upstream commit [`e4670846ecf16d8832db6c43d531bec466214e27`](https://github.com/trishume/syntect/tree/e4670846ecf16d8832db6c43d531bec466214e27).
Its `src/`, default themes, `Readme.md` and `LICENSE.txt` are retained. Left out
are its grammars, since the application takes them from `two-face`, and what
only syntect's own development needs, such as its examples and tests.

## Why

At each step through a line, the published parser searches the rest of the line
for every pattern of the current context and takes the match that comes first.
Most patterns aren't in the line, and finding that out for one after another was
most of the work of preparing a chat's messages (#11988). This version goes
through the line once. At each place it asks only the patterns that can match
there, which it tells from the character that follows and the one before.

Contexts of a grammar can also `set` each other or themselves at one place of a
line without reading any of it, and the published parser then never returns. Two
grammars in `two-face` are known to do so:

- JavaScript, at many block comments after an expression, `return`, `throw` or
  `export default` without a semicolon. The comment is on the same line, as in
  `x = 1 /* why */`, or indented on a later one.
- Command Help, at an empty first line.

## What differs

- `src/parsing/plan.rs` (new) works out which patterns of a context can match at
  a place.
- `src/parsing/spaces.rs` (new) identifies patterns whose first repeat could
  have taken any preceding spaces or tabs. On long lines a miss of one of
  those patterns rules out the rest of that run, even when a lookahead
  prevents the engine from searching for it in linear time.
- `src/parsing/parser.rs`: `parse_line` goes by it. The published loop remains
  for contexts with `\G` or `\K` in a pattern and, as `parse_line_searching`,
  for tests to compare with.
  After 33 pushes and sets at one place that read nothing, the parser skips one
  character and reads on, for up to 256 characters of a line. The count is
  Sublime Text's and upstream's, in
  [`debf8875e6ce86e5c807536e336892135688a444`](https://github.com/trishume/syntect/pull/705),
  which is in no release yet. Both leave the rest of the line unread instead. If
  a comment starts there and goes on over the next lines, they read those as
  code, and the slash that closes it usually begins a regular expression that
  goes on to a later slash.
- `src/parsing/syntax_set.rs` keeps what was worked out beside each context.
- `src/parsing/spelling.rs` (new) rewrites patterns for the engine. One rewrite
  keeps the meaning that flags in the middle of a branch had before fancy-regex
  0.22. The other gives a pattern a second form for lines that are ASCII, without
  the tables of Unicode, which take most of the time and memory of compiling it.
- `src/parsing/regex.rs` has the engine try one place, for a limited number of
  steps, and keeps a form of each pattern for that and one for searching.
- `src/lib.rs` has Cargo build the crate again when worktrees share artifacts.
- `Cargo.toml` asks for fancy-regex 0.22 instead of 0.16, which tells what
  characters a match can begin with, and leaves out what isn't kept here and the
  Oniguruma engine, which nothing uses.

Lines that the published crate gets to the end of have the same scopes as there,
with two exceptions:

- The engine gives up on a search after a million steps, and the pattern then
  has no match in the rest of the line. The published loop searches for every
  pattern. This one searches only where 1,024 steps at one place weren't enough,
  and from there on, so it finds matches the other gives up on. On long lines it
  also searches for patterns that take no steps, which always comes to an end.
- With 100 contexts open, no pattern may open another. The published loop goes
  without such patterns, but drops the rest of the line if it had found a match
  of one before it got that deep. Both loops here only go without them.

## Checking a change

The crate is no member of the workspace, so its tests are in
`crates/cagents-ui-kit/src/grammar_tests.rs`:

```sh
mise run test:lib -- ui-kit --prefix grammar_tests::
```

Upstream has more: its unit tests, and `examples/syntest.rs`, which runs the
tests that come with Sublime's grammars. Both work in a copy of upstream's
repository with this `src/` in it.

Remove this Cargo patch when `two-face` and `iced_highlighter` take a syntect
release that comes to the end of such lines, reads the comments after them and
colors code about as fast.
