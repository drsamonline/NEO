# ADR 0025 — a fifth backend for Blood, pinned by version, bounded by a subset

- **Status:** accepted (2026-12-29)
- **Date:** 2026-12-29
- **Related:** [DEV_PLAN.md](../../DEV_PLAN.md) → Stage 8, [BACKEND_API.md](../../BACKEND_API.md),
  [COMPATIBILITY.md](../../COMPATIBILITY.md) → "What each backend refuses"

## Context

`DEV_PLAN.md` says **stop adding backends**: four is already more than can be kept equal, and
C is the reference the other three are measured against.

Blood (`anomalyco/blood`, MIT) went public on 2026-12-22 as a systems language with a
self-hosting compiler, and v0.0.30 was published on 2026-12-28. It is early pre-alpha: the
README says it will change a lot, with no backward compatibility before 1.0, and one patch
release (0.0.23 → 0.0.24) shipped 135 migration rules.

So this is a decision to break a rule on purpose, which is the kind of decision that needs
to be written down rather than absorbed.

## Decision

Add `backends/blood` as a fifth target, `nova-compiler emit --target blood`, and bound it
exactly the way the other three are bounded:

1. **The subset is what `validate` accepts.** Everything else is refused by name, never
   emitted as a placeholder.
2. **The Blood release is pinned** — v0.0.30, linux-x86_64, by SHA-256, in
   `.github/workflows/blood.yml`. A version bump is its own commit.
3. **The acceptance check is `blood check`** over every program in `examples/` the backend
   accepts. A refusal is counted as *held*, not as a pass.
4. **It starts smaller than the others and says so** in `COMPATIBILITY.md`.

## The invariant

A program the Blood backend accepts type-checks under `blood check`; a program it cannot
express is refused with a message naming the construct. No third state.

## What this is not

- **Not in `test --parity`.** The harness compares C, JavaScript, Rust and WebAssembly;
  Blood's parity lives in `blood.yml`, which builds with `blood build` and diffs stdout and
  exit status against the C reference for the five examples the backend accepts. Putting it
  in the harness would report INCOMPLETE on the five parity programs Blood refuses by name
  (`blocks`, `closures`, `float_closure`, `float_closure_inferred`, `statics`), and a
  refusal is a documented limit, not an unanswered question about the toolchain.
- **Not a claim that Blood is stable.** The pin is a date, not a promise.
- **Not an exception for the next language.** The reason is reach — a compiler that is
  public and runnable — and the next one has to make the same case again.

## What Blood forced

Each of these was measured with `blood check` before it was emitted:

| NOVA | Blood |
|---|---|
| `print(x)` | `std.sys.Stdio.write_out(std.bytes.of_str(...))?` in a function declaring `needs { std.sys.Stdio } fails { std.sys.IoError }`, with `?` at every call that can reach it |
| `let x = 0` | `let x: i64 = 0` — `untyped_literal` otherwise |
| reassignment | no `let mut`; locals are mutable until borrowed |
| `[1, 2]` | no literal form: a block expression over `Vec.new<i64>()` and `.push()` |
| `a[i]` | an index is a `u64`, so `.to_u64()` |
| array parameter | `mut v: Vec<i64>` when written through, and `mut x` at the call site |
| `static x: int` | a stateful service: `service __NovaGlobals` + `layer` holding one `Shared<Mutex<i64>>` per global, `needs { __NovaGlobals }` on every function that touches one, `provide` in `main` |
| closure | refused — a stored `fn(T) -> R` cannot capture; a struct of environment + `fn(Env, T) -> R` type-checks, but NOVA's `fn(int) -> int` unifies closures with different environments and Blood has no `dyn` to name that union |

## Consequences

- The repository now has five targets and a workflow that downloads a 144 MB archive.
- `COMPATIBILITY.md` carries a second refusal table.
- A NOVA program using a global or a closure is still refused on Blood, so the Blood subset
  is narrower than the other three.

## Next steps

1. ~~stdout parity: build with `blood build` (needs Clang on the runner), run, diff against
   the C reference.~~ ✅ `blood.yml` does this; five of five examples agree.
2. ~~A rule for float printing before any float parity claim.~~ ✅ `__nova_g` writes `%g` in
   Blood; `floats.nova` compares equal to the C reference.
3. Re-check the subset against each Blood release; the pin is the place that changes.
