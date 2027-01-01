# Blood backend

Emits one `.blood` file from SIR: a Blood package source for
[`anomalyco/blood`](https://github.com/anomalyco/blood), the systems language from
Anomaly (the OpenCode company). Written against **Blood v0.0.30** (2026-12-28).

Blood is pre-alpha: no backward compatibility before 1.0, and breaking changes between
patch releases. `.github/workflows/blood.yml` pins the release archive by SHA-256, and
`blood check` runs over the emitted file for every program in `examples/` that the
backend accepts. A Blood release that changes the syntax is a commit to this crate.

```bash
nova-compiler emit examples/fibonacci.nova --target blood > main.blood
```

**The subset is B1–B4 and nothing more:** `int`, `bool`, `float` and `string` values,
`print`, arithmetic, `if`, `while`, functions, recursion, structs and tuples, `for` over
a range, `match`, block expressions of `let`/expression statements, and `int` arrays as
locals and as parameters. Everything else is refused by `validate`,
by name, and the list is in `COMPATIBILITY.md`.

Two Blood facts shape the emitter:

- **Effects are checked at the call site.** `print` is `std.sys.Stdio.write_out`, which
  is `needs { std.sys.Stdio } fails { std.sys.IoError }`. A function that can reach
  `print` — directly or through a call — carries the same pair, and a call to such a
  function is written with `?`. A function that cannot reach `print` carries neither.
- **An integer literal has no type of its own.** `let x = 0` is refused
  (`untyped_literal`), so every binding is emitted with its type: `let x: i64 = 0`.

`main` returns `()` or a `u8` exit status in Blood, so NOVA's `main` becomes
`__nova_main` and a generated `pub fn main() -> u8` calls it and converts with
`.to_u8()`.

Three more facts the later constructs rest on: an array is a `Vec<i64>` with no literal
form, so `[1, 2]` is a one-line block expression that builds one; an index is a `u64`,
so a NOVA `int` index is written `.to_u64()`; and a top-level `let` is a `const`, so a
global is not a value.

**A global is a stateful service.** Blood has no mutable top-level value and a `const`
cannot hold interior mutability, so the emitter writes `service __NovaGlobals` with a
`get_<name>`/`set_<name>` pair per global, a `layer __NovaGlobals.Live` holding one
`std.sync.Shared<std.sync.Mutex<i64>>` per global, `needs { __NovaGlobals }` on every
function that touches one (transitively), and `provide { __NovaGlobals.Live }` around
`main`'s body. Only `int` globals: the state is one `i64`.

**A float is an `f64`, and a whole number keeps its point.** Blood has no literal suffix
and no `as`, and `2` in a float slot is still an integer literal (`untyped_literal`), so
`2.0` is written `2.0`.

**`print` of a float is `printf("%g")`, written in Blood.** `std.text.show` for an `f64` is
the shortest text that reads back as the value (`100.0` as `100.0`, `1000000.0` as
`1000000`), so the prelude's `__nova_g` formats with six significant digits, scientific
notation below 1e-4 and at 1e6 and above, and trailing zeros stripped — on top of
`std.text.fmt_f64_sci` and `std.text.push_f64_trimmed`. `tests/parity/floats.nova` compares
it against the C reference.

**Closures stay refused, and this is what was measured before saying so.** Blood stores a
function value only as a `fn(T) -> R` function pointer that captures nothing; a field typed
`(Env0, i64) -> i64` is refused (`unsupported closure`), while `fn(Env0, i64) -> i64` is
accepted and callable through a local binding. A closure could therefore be a struct
holding its environment and such a pointer — but NOVA's closure type `fn(int) -> int` is
shared by closures with different environment types, and Blood has no way to name that
union (no `dyn`).

One enum per signature was tried, emitted, and reverted: an enum variant carries the
environment struct and the code pointer, and a call is a `match` over the variants. Three
Blood refusals stopped it — an environment constructor returning the struct moves out of
its read parameters (`moved_read_param`); a lifted closure that declares `needs { ... }`
cannot be stored as a code pointer (`second_class_closure`, which asks for a closure
literal wrapper instead); and one lifted closure returned `()` where its signature says
`i64`. All three were answered, and then a fourth appeared that cannot be: a closure
literal wrapper cannot use `std.sys.Stdio` either — `service_wiring`: *`fn` values capture
no environment or ambient services* — and `tests/parity/closures.nova` has `|s| print(s)`.
So a NOVA closure that prints has no representation here at all. Closures stay refused by
name.

**What Blood does allow**, checked against two real Blood packages
(`TomasVotruba/php-parser-in-blood`, `djgrant/blood-html5`, both MIT): neither stores a
closure, and Blood's rule is that a *capturing* closure goes straight into a call whose
parameter is written `f: T -> R`. So the one shape a NOVA closure could take here is a
closure literal in an argument position — not a stored, returned or compared value, and
not one whose body prints (`service_wiring`: a `fn` callback holds no services). That is now emitted: `fn(int) -> int` parameters become `i64 -> i64`, a closure literal in
that argument becomes `{ n => lifted(env, n) }`, a call through a parameter is `f(x)` and a
captured variable is `__env.field`. A closure that captures nothing **and prints nothing**
can also be stored: its binding type is `fn(i64) -> i64` (probed with `blood check`: the
same with `i64 -> i64` is refused). One that captures, or prints, is still refused —
`closures.nova` stays refused for that reason.

**An array parameter is a borrow Blood makes explicit at both ends.** A function that
writes through one is `fn bump(mut xs: Vec<i64>)` and the call is `bump(mut a)`; one that
only reads it is `fn len(xs: Vec<i64>)` and the call is `len(a)`. Which one a function is
comes from `mutated_params`, computed over the call graph — a parameter handed to a
function that mutates it is mutated too.

## What CI checks

`.github/workflows/blood.yml` runs two steps over `examples/**/*.nova`:

1. `blood check` over `examples/` and `tests/parity/` — 11 programs check, 5 are refused by name
   and counted as held.
2. `blood build`, run, and diff stdout and exit status against the C reference — all twelve
   programs agree.

`print` ends a line, so the helpers write the newline too; the parity run is what noticed it
was missing.

## Checking the output without a Blood toolchain

`blood check` is the acceptance check and needs no C compiler:

```bash
blood check        # typecheck and ownership, in the emitted package directory
```
