# ADR 0025 — `for x in <array>` is lowered once, into an index loop, not four times

- **Status:** **accepted** (2026-12-03)
- **Date:** 2026-12-03
- **Related:** `tests/parity/for_array.nova`, `compiler/tests/stdlib.rs`,
  `compiler/src/lowerer/mod.rs`, `backends/rust/src/lib.rs`, ADR [0003](0003-option-payload.md)

## The question

`for x in [10, 20, 30]` parsed, type-checked, compiled, ran — and iterated zero times. Then it
trapped. It never iterated. Where should the iteration live: in the lowerer, or in each backend?

## What was true before, measured

`Expr::For` survives into SIR as `SirStatement::For { pattern, iterable, body }`. Each backend
decides what an iterable is, and the C backend decides with `range_bounds()`: a `BinOp::Range` or a
`range(a, b)` call becomes `for (int i = a; i < b; i++)`. **Everything else** became

```c
{ nova_unsupported("for over this iterable"); }
```

That line replaced an earlier one that emitted a comment and an empty loop body — so the program
compiled, ran, and answered `0` to a question about a sum. The trap is honest; it is still not an
answer.

The cost of the trap is not the message. It is that `for` is the one loop a reader of the language
spec expects to work on the language's own collection type, and `[int]` is that type.

## Options

**A — teach each backend to iterate `NovaArray`.** Four implementations of one loop: C
(`arr.len`, `arr.data[i]`), JavaScript (`for (const x of arr)`), Rust (`for x in arr.iter()`), and
WebAssembly, where the array is a header in linear memory and the loop has to read `len` at offset
0. Four chances to disagree, and the parity harness only catches the disagreement on a program
somebody wrote.

**B — desugar in the lowerer into SIR that every backend already implements.** One implementation,
four backends that cannot disagree because they never see the construct.

**C — leave the trap and document it.** Cheap, and wrong for the reason above: `for` over the
language's own array type is not an advanced feature.

## Decision

**B.** `lower_for_statement` checks the iterable's type; when it is `[int]`, the loop becomes:

```
{ let __nova_for_arrayN: [int] = <iterable>;      // only for a literal or a call
  let __nova_for_indexN: int = 0;
  while __nova_for_indexN < nova_array_len(__nova_for_arrayN) {
      let <pattern>: int = __nova_for_arrayN[__nova_for_indexN];
      __nova_for_indexN = __nova_for_indexN + 1;   // stepped BEFORE the body
      <body>
  } }
```

Everything in that block already exists in all four backends: `Let`, `While`, `Assign`,
`SirExpr::Index`, and the `nova_array_len` runtime call the standard library's `array_len()` already
emits. No backend changed to support it — the one backend change in this commit is a bug the new
lowering *exposed* (below).

## The invariant

**The index is stepped before the body, and the iterable is evaluated exactly once.**

Both are load-bearing and both are asserted. Stepping after the body makes `continue` skip the
increment and spin forever; re-evaluating the iterable in the `while` condition calls `f()` once per
element in `for x in f()`.

## What this is not

- **Not `for` over any iterable.** The type must be `[int]`. A `String`, a `[float]`, a `[String]` and
  an unannotated `let empty = []` still hit the named trap, because `NovaArray` is
  `{ int *data; len; cap; }` and the other element types are different structs with their own
  accessors (ADR 0003's argument, applied to arrays). Reading an `int` out of a `char *` would be a
  wrong answer, and a wrong answer is the one outcome worse than a refusal.
- **Not a change to range loops.** `a..b` and `range(a, b)` keep `range_bounds()` and the C `for`
  they already produced.
- **Not an iterator protocol.** There is no `Iterator`, no `next()`, no user-defined iterable. Adding
  one is a language decision this ADR does not make.

## Precedent

Rust lowers `for x in iter` to `loop { match iter.next() { ... } }` in `rustc_mir_build`; Go and
Java both compile range-based `for` to an index loop; the C# and Kotlin compilers desugar `foreach`
in the front end rather than in each code generator. The pattern is: one lowering, many backends.

## Consequences

**Buys:** `for x in arr` works, on all four backends, from one implementation; the trap's surface
shrinks to element types that genuinely cannot be represented yet; `tests/parity/for_array.nova`
makes the four backends prove it on every push.

**Does not buy:** iteration over `[float]`, `[String]` or a `String`; a way for user types to opt in.

**Costs:** a generated temporary name (`__nova_for_indexN`) in the emitted C, and one extra block
scope around every array loop.

## Known gaps

- **The Rust backend could not call `nova_array_len` at all.** Its prelude declares
  `fn nova_array_len(array: &Vec<i32>)`, and the emitter passed the value: `expected &Vec<_>, found
  Vec<_>`. Nothing had noticed because the standard library's `array_len()` had never run on that
  backend — the array-`for` lowering is the first caller. Fixed in `backends/rust/src/lib.rs` by
  giving the runtime's two array helpers their receiver (`&` for `len`, `&mut ` for `push`), which is
  also what `nova_array_push` needed.
- **WebAssembly was emitted but not validated here**: `wat2wasm` is not installed in the sandbox this
  was written in, so parity reports `wasm held` rather than `pass`. CI has it.
- **An unannotated empty literal still traps.** `let empty = []; for e in empty` has no element type
  to iterate, so the construct is refused rather than guessed. `let empty: [int] = [];` works.

## Next steps

1. When `[float]` and `[String]` arrays have a representation, widen `array_for_element` — one
   function, one place.
2. Write `docs/language/09_control_flow.md`'s `for` section against the passing test rather than
   from the grammar.
