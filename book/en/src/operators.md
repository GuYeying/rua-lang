# Booleans and Operators

> [中文版](./zh/operators.html)

```rua
{{#include ../../examples/operators.rua}}
```

Output:

```text
true
1
16
false
false
true
```

## Four groups

| Group | Operators |
| --- | --- |
| arithmetic | `+ - * / %` |
| comparison | `== != < <= > >=` |
| logical | `&& \|\| !` |
| bitwise | `& \| ^ << >>` |

`&&` and `||` short-circuit. Bitwise operators work on `int` only.

**There is no bitwise NOT `~`** — writing it reports "unrecognized character". Use `x ^ -1` to flip the bits.

## `==` on structs compares field by field

```rua
struct P { x: int, y: int }
P { x: 1, y: 2 } == P { x: 1, y: 2 }      // true
```

No hand-written implementation needed. Arrays and dicts behave the same way (dicts compare the set of key-value pairs, ignoring order).

## Integer division truncates

`7 / 2` is `3`, not `3.5`. For a fractional result, make at least one side a float: `7.0 / 2`.

## Compound assignment

`+= -= *= /= %=`, plus the bitwise `&= |= ^= <<=`.

```rua
let a = 6;
a &= 3;        // 2
a |= 8;        // 10
```

This is the normal way to accumulate inside a `while` (Rua has no `mut`; variables are assignable by default).

## No ternary operator

`if` is an expression, so use it directly:

```rua
let s = if n > 0 { "正" } else { "负" };
```

## Operator overloading

Implement the matching trait on a type and `+` calls your method. The dispatch criterion is **the static type of the left operand** — so "which `+` does this line call" never needs runtime inspection.

## Next

Single values are covered; next come containers of values: arrays.
