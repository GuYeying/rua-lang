# Closures

> [中文版](./zh/closures.html)

```rua
{{#include ../../examples/closures.rua}}
```

Output:

```text
6
15
[11, 12, 13]
6
```

## Shape

```rua
|x: int| -> int { x * 2 }
```

Three parts: parameters between the bars, the return type after `->`, the body in braces.

The return type is optional — the static layer infers it from the body:

```rua
let f = |x: int| { x + 1 };      // inferred as int
```

Parameter types are **not** optional. Without them there is no way to know what `x` is, and `x + 1` cannot be pinned down either.

## Capture

A closure can read variables defined outside it:

```rua
let base = 10;
let add_base = |x: int| -> int { x + base };
```

What is captured is **a copy of the value**, not a reference. Change `base` after the closure is created and the closure still holds the old value.

That trade-off is what makes it safe to store closures in arrays and hand them around — nobody can change a variable behind your back.

## With the collection pipeline

```rua
xs.map(|x: int| -> int { x + base });
xs.reduce(0, |acc: int, x: int| -> int { acc + x });
```

`map` / `filter` / `reduce` / `sort(cmp)` all take closures; this is the most common shape in scripts.

## Next

Functions and closures sit on the "behaviour" side. Next comes the "data" side: structs.
