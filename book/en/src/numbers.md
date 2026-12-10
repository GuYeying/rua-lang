# Numbers

> [中文版](./zh/numbers.html)

## 64-bit only

| Type | Underlying | When it shows up |
| --- | --- | --- |
| `int` | `i64` | integer literals |
| `float` | `f64` | literals with a decimal point |
| `number` | boxed | fallback when operand types do not match; you will hardly ever see it |

**There is no `u8` / `u32` / `usize` / `i32`.** Just these two, both 64 bits wide.

This is deliberate: the scripting layer should not fret over bit width. When you need bit operations or fixed-width semantics, that logic belongs on the Rust side.

## Operators

```rua
{{#include ../../examples/numbers.rua}}
```

```text
$> rua run numbers.rua
43
8
2
43.5
7
0
2
3
3
2
42
```

Two things to notice:

- `42 / 5` is **8**: integer division truncates toward zero, it is not 8.4
- `42 + 1.5` is **43.5**: mixed operands promote to `float`

`%` follows the sign of integer division: `-7 % 5` is `-2`, not `3`.

## Overflow is an error

```rua
{{#include ../../examples/overflow.rua}}
```

```text
$> rua run overflow.rua
runtime error: integer overflow (3:11): `9223372036854775807 + 1` is outside the 64-bit integer range
```

No wrapping, and no clamping.

Wrapping is a hereditary disease inherited from C: `balance - price` becomes an astronomical number when the balance is short, that number flows into another module, and the eventual error sits hundreds of lines from the scene. Clamping is worse — it turns the error into a legal number, with no complaint at all.

For a wider range use `float` (at a precision cost), or split big numbers into parts you manage yourself.

Neither division by zero nor overflow goes into `Result`: these are bugs in the program, not data problems.

## Methods

On `int`:

| Method | Returns | Notes |
| --- | --- | --- |
| `abs()` | `int` | taking the absolute value of `i64::MIN` reports overflow, no wrapping |
| `clamp(lo, hi)` | `int` | an error when `lo > hi` |
| `min(x)` / `max(x)` | `int` | |
| `to_string()` | `string` | |
| `to_float()` | `float` | loses precision beyond `f64`'s exact range, without complaint |

On `float`:

| Method | Returns | Notes |
| --- | --- | --- |
| `abs()` / `floor()` / `ceil()` / `round()` | `float` | same implementation as `math::*` |
| `sqrt()` | `float` | a negative input gives `NaN`, not an error |
| `min(x)` / `max(x)` | `float` | `float` only; `x.min(1)` is a compile error |
| `to_int()` | `int` | truncates toward zero; for rounding write `x.round().to_int()` |
| `to_string()` | `string` | a whole value prints as `3`, not `3.0` |

The method form and the `std.math` function form are one implementation, so pick whichever reads better:

```rua
use std::math;

fn main() {
    let n = 7;
    print(math::abs(-n));            // 7, function form, needs use
    print((-n).abs());               // 7, method form, no use needed
    print(n.clamp(0, 5).to_string()); // "5", chaining only reads well as a method
}
```

`pow`, trigonometry, and friends are not part of the language's core, so they remain function-only under `math::*`.
