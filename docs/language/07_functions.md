# Functions

A function is the only unit of behaviour. There are no lambdas at the syntax level
beyond closures, no methods outside `impl`, and no top-level statements — a bare
expression at the top of a file becomes a synthetic `fn __main()`.

The grammar:

```
function       = "fn" identifier [ generic_params ] "(" [ param { "," param } ] ")"
                 [ "->" type_expr ] ( block | ";" ) ;
generic_params = "<" identifier { "," identifier } ">" ;
param          = [ "&" ] [ "mut" ] identifier [ ":" type_expr ] ;
```

## Declaring

```nova
fn add(a: int, b: int) -> int {
    return a + b;
}
```

- **The return type is optional.** Without `-> T` the function returns `unit`, and a
  `return` inside it must be bare. `return 0;` in a `unit` function is `E0308`.
- **A body may be `;` instead of a block.** `fn f(x: int) -> int;` declares without
  defining — the form the standard library uses to introduce a builtin.
- **A block's final expression is its value** when it has no semicolon. So `add` above
  can also be written `fn add(a: int, b: int) -> int { a + b }`, and mixing the two is
  an `E0308` if the final expression's type disagrees with the declared one.
- **`pub`** may prefix a function; it is accepted and does not yet change visibility.

## Parameters

| Form | Meaning | Status |
|---|---|---|
| `x: int` | by value | works |
| `arr: &mut [T]` | a reference to an array header, so a push inside is visible outside | works |
| `file: &mut File` | a reference to a struct — emitted as `File*` | works |
| `&x` in an expression | an address-of; borrowing something already a reference is that same pointer | works — [ADR 0005](../../docs/adr/0005-references.md) |
| `x` with no type | inferred | accepted, typed `int` |
| `self` in an `impl` block | the receiver, emitted as a pointer | works |

## Generics

```nova
fn id<T>(value: T) -> T {
    return value;
}
```

Generics are **monomorphised from the call site**: `id(3)` produces the `int`
instantiation and `id("x")` the `string` one. A type parameter with no concrete call
site falls back to `int`, which is a documented limitation rather than a design.

`Option<T>` returned from a generic function is checked at the instantiation, not at
the declaration — see [types](06_types.md).

## Closures

`|params| body` is a closure. Its parameters may be annotated, and the type of the closure is a
`fn(...) -> ...` like any other function's.

```
fn main() -> int {
    let scale = 2.5;
    let twice = |x: float| x * scale;
    print(twice(2.0));

    // The annotation is optional when the body says what the parameter must be.
    let half = |x| x * 0.5;
    print(half(3.0));
    return 0;
}
```

**A parameter's type comes from its annotation, or from its body when the body says so.** A parameter
used against a float literal is a `float`; one rule decides that, and both the analyser and the
lowerer apply it, so the type that is checked is the type that is emitted.

**An unannotated parameter is `int`, and a float body is refused:**

```
error[E0308]: closure parameter `x` has no type, and the body is a `float`
help: write `|x: float| ...`: an unannotated parameter is typed `int`, and a float argument to it truncates
```

That is the case `|x| ratio` falls into — a float body that says nothing about `x`. It is a refusal
rather than a guess, because the alternative was four different answers from four backends: C
truncating, JavaScript right by accident, Rust not compiling, WebAssembly refusing the module.

**Calling a closure with an argument its parameter cannot accept is `E0308`**, the same code a named
function gets:

```
error[E0308]: argument 1 of `twice` is `float`, but the closure's parameter is `int`
```

A closure that captures nothing and a closure that captures a value are the same construct to a
caller; the capture is an environment the compiler builds, described in
[chapter 23](23_glossary.md) and [chapter 20](20_sir_intro.md).

## Recursion and the entry point

`main` is the entry point and is emitted as C `main`. It may return `int` or `unit`.
Recursion is unrestricted; there is no tail-call guarantee.

## Calling

```nova
let total = add(1, 2);
```

Arguments are checked for count (`E0061`) and type (`E0308`). `int` → `float` is the
only implicit conversion.

**A function whose name belongs to the C library is emitted with a `nova_fn_` prefix.**
Without that, a NOVA `fn floor(x: float) -> int` becomes a definition of libm's `floor`,
and the runtime's call to `floor` recurses into it until the stack runs out.

## What is missing

- **No mutability checking.** `&mut T` is spelling, not a capability: the language has no
  borrow checker, so a `&mut` parameter can be called with a `&` and nothing objects.
- **No `&&T`.** Borrowing a reference yields the same pointer rather than a pointer to a
  pointer, deliberately — every by-address parameter would otherwise need two spellings.
- **No default arguments, no overloading, no named arguments.**
- **No `async`, no `await`, and no concurrency.** The runtime crate that once held futures and
  channels was deleted ([ADR 0021](../adr/0021-delete-runtime-crate.md)); [chapter 13](13_concurrency.md)
  records why the absence is chosen rather than pending.
- **No visibility enforcement.** `pub` is parsed and ignored.
- **No `impl` for generic types beyond monomorphisation from concrete call sites.**

## Where this is tested

`compiler/tests/end_to_end.rs` compiles, links and runs programs that use every form
above; `tests/diagnostics/` covers `E0061` and the four `E0308` shapes.
