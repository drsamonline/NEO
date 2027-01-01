# ADR 0026 — `nova fmt` breaks a long line at its own commas

- **Status:** accepted
- **Date:** 2027-01-01
- **Related:** [0001](0001-lossless-syntax-tree.md)

## Context

`compiler/src/fmt.rs` said what it does not do: "break a long line, align arguments,
or reflow an expression — those need to know what the expression *means*, which needs
the lossless tree over every expression". ADR 0001 named `rowan` for that tree, and the
formatter has been waiting on it since.

Two things were treated as one problem:

1. **Where does a break go?** — a layout question.
2. **Where does a comment go?** — a trivia question, and the one that really needs a
   lossless tree.

The formatter is token-based on purpose: it never parses, so it is total and works on a
file that is half-typed. That property is worth keeping.

## Decision

**Add a reflow pass that only breaks at the commas of the outermost bracket group of a
line that is longer than 100 columns**, one element per line, indented one level, the
closing bracket back at the line's own indent.

- It is the layout prettier, biome and prettyplease share: a group that fits stays on
  one line; one that does not is broken at its own separators.
- It works on the token stream, so it still never parses and stays total.
- A line holding a string literal or a comment is left exactly as it is — a comma
  inside a string is not a separator, and a comment would be moved off its line.
- It only adds and removes whitespace, so the invariant holds: the output lexes to the
  same tokens as the input.

**A binary expression is broken too**, when the line has no bracketed list: at its
top-level `+`, `-`, `&&` and `||`, only where the operator has a space on both sides and
depth 0. What is **not** decided here: aligning arguments under the open bracket and
moving a comment — those still need the lossless tree.

## Consequences

- A long call or array literal no longer produces a 300-column line.
- `rowan` is no longer a prerequisite for the whole formatter, only for the rest of the
  layout work — the same split prettier and prettyplease make.
- The tests pin three things: the broken layout, the token stream, and idempotence.
