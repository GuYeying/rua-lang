# An Annotation Is a Contract, Inference Is Provisional

> [中文版](./zh/typing.html)

This is the only rule of Rua's type system you have to remember: **what you write down is hard, what is inferred is soft**.

```rua
{{#include ../../examples/typing.rua}}
```

Output:

```text
3
1
放宽了
30
[]
```

## An annotation is a contract

Once `fn add(a: int, b: int) -> int` is written, a wrong argument is stopped at compile time:

```text
error: argument type mismatch: expected int, found string
   2 | fn main() -> int { print(add("x", "y")); 0 }
                                    ^~~
error: argument type mismatch: expected int, found string
   2 | fn main() -> int { print(add("x", "y")); 0 }
                                         ^~~
check failed: 2 error(s), 0 warning(s), 2 modules
```

One error per argument, pinned down to the column.

## Inference is provisional

Without an annotation, the type is only "the shape currently seen":

```rua
let x = 1;             // currently seen as int
x = "放宽了";          // no error
```

Assigning a value of another type loosens the variable to `any?` automatically — the program does not fail to compile over that line.

The rules for loosening:

| Case | Result |
| --- | --- |
| same type | unchanged |
| `None` added | `T?` |
| another type | `any?` |

## Why it is designed this way

The value of an embedded script is "change one line and it takes effect". If inferred types were hard, a single `x = None` in some branch could break compilation of the whole script — and the person writing the script probably just wanted to clear it.

The cost is that inferred information decays with each assignment. **To keep a type, write an annotation.**

## The chain breaks, `as` is where it is spliced back

A value with no usable inferred type can only enter a typed position through an explicit assertion:

```rua
let v: any = 3;
take_int(v as int);    // accepted, verified once at runtime
take_int(v);           // compile error
```

```text
error: argument type is unknown: it cannot be inferred here — to pass it to `int`, add an `as int` assertion
```

The chain breaks in four places: an unannotated parameter (`fn f(x)` makes `x` an `any`), anything pulled out of an `any`, anything indexed out of a `dict` (keys carry no type), and a function value from another module (a module symbol table only holds its own, so its signature is out of reach).

Broken is not the same as failed. `print(x)` still runs; `x` stays dynamic wherever it goes. It is only when `x` has to enter a position that demands `int` that someone has to vouch for it.

That voucher is `as`, and it covers both ends at once:

```rua
let v: any = 3;
let n = v as int;
print(n + 1);          // 4
```

At compile time `n` is pinned to `int`, and everything after it is checked as `int` — `n.nope` reports "`int` has no field `nope`" right there instead of waiting for runtime. At runtime `as` plays it back itself, and stops if the value is not an `int`:

```text
runtime error: error raised by script (3:13): `as` assertion failed: this value is not int (or its elements are not)
```

## An assertion does not rewrite the variable

`as` is an expression; its scope is that one value. Two assertions of different types on the same variable do not interfere:

```rua
let x = 1;
let _ = x as int;      // vouches for this one use only
x = "abc";             // no violation: x was only "currently int", loosening is allowed
```

The bill is paid in error location. Once the compiler has accepted `int`, every later complaint speaks of `int`, while the real cause sits on the assertion line. They can be lines apart — when reading the error, walk back to the assertion.

## When an annotation is required

- empty containers: `let xs: array<int> = [];`
- keeping a type from being loosened by later assignments
- function parameters (unannotated means `any`)

## Next

The two states of an annotation — "has a value" and "may have none" — deserve their own chapter. Next: `any` and `None`.
