# syntect 5.3.0 with a limit on steps that read nothing

Base: the crates.io `syntect` 5.3.0 source archive, package checksum
`656b45c05d95a5704399aeef6bd0ddec7b2b3531b7c9e900abbf7c4d2190c925`, made from
upstream commit [`e4670846ecf16d8832db6c43d531bec466214e27`](https://github.com/trishume/syntect/tree/e4670846ecf16d8832db6c43d531bec466214e27).
Its `src/`, default themes, `Readme.md` and `LICENSE.txt` are retained. Left out
are its grammars, since the application takes them from `two-face`, and what
only syntect's own development needs, such as its examples and tests.

## Why

Contexts of a grammar can `set` each other or themselves at one place of a line
without reading any of it, and the published parser then never returns. Two
grammars in `two-face` are known to do so:

- JavaScript, at many block comments after an expression, `return`, `throw` or
  `export default` without a semicolon. The comment is on the same line, as in
  `x = 1 /* why */`, or indented on a later one.
- Command Help, at an empty first line.

## What differs

- `src/parsing/parser.rs`: after 33 pushes and sets at one place that read
  nothing, the parser skips one character and reads on, for up to 256
  characters of a line. The count is Sublime Text's and upstream's, in
  [`debf8875e6ce86e5c807536e336892135688a444`](https://github.com/trishume/syntect/pull/705),
  which is in no release yet. Both leave the rest of the line unread instead. If
  a comment starts there and goes on over the next lines, they read those as
  code, and the slash that closes it usually begins a regular expression that
  goes on to a later slash.
- `src/lib.rs` has Cargo build the crate again when worktrees share artifacts.
- `Cargo.toml` leaves out what isn't kept here, and the Oniguruma engine, which
  nothing uses.

## Checking a change

The crate is no member of the workspace, so its tests are in
`crates/cagents-ui-kit/src/grammar_tests.rs`:

```sh
mise run test:lib -- ui-kit --prefix grammar_tests::
```

Remove this Cargo patch when `two-face` and `iced_highlighter` take a syntect
release with such a limit and the first of these tests passes with it, by a
better JavaScript grammar or by another step at the limit. The second is about
this copy's own step and goes with the patch.
