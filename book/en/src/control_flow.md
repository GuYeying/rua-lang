# Control Flow

> [中文版](./zh/control_flow.html)

```rua
{{#include ../../examples/control_flow.rua}}
```

Output:

```text
正
正
3
0
1
2
10
20
0
```

## `if` is an expression

`if` produces a value, so there is no need for a ternary operator:

```rua
let s = if n > 0 { "正" } else { "负" };
```

The requirement is that **both branches have the same type**. When they do not, the static checker rejects it instead of quietly degrading to `any`.

## Only three loops

`while`, `loop`, `for` — no `do-while`.

`for` walks ranges and arrays:

```rua
for k in 0..3 { }        // 0, 1, 2
for x in [10, 20] { }    // the elements
```

`0..3` is a range with **no runtime representation** — `..` is syntax that only belongs to `for`, so `let r = 0..3;` is an error. This differs from Rust because there is no `Range` type worth having here.

## `break` takes no value

This one gets its own section because it differs from Rust:

```rua
let v = loop { break 7; };      // compile error
```

```text
error: a loop cannot produce a value: `break` takes no value (`for` / `while` / `loop` only break out)
```

In Rust, `loop { break 7 }` is an `i32`. Rua rejects it because at runtime the `7` in `break 7` is evaluated and then dropped, while the static layer would believe `v` is an `int` — a **silent error**. Rather than keep a pit that looks like it carries a value, it stops you on the spot.

To get a value out of a loop, use a variable:

```rua
let found = -1;
for x in xs {
    if x > 100 {
        found = x;
        break;
    }
}
```

## No labeled loops

`break` and `continue` only affect the innermost loop. When two levels of nesting need to break out, use a flag or extract a function — the point is that the control-flow graph always stays readable at a glance.

## Next

Control flow gives code branches; next, how to gather logic into reusable units: functions.
