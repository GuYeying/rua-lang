# Arrays

> [中文版](./zh/arrays.html)

```rua
{{#include ../../examples/arrays.rua}}
```

Output:

```text
3
[6, 2, 4]
[3, 2]
6
[1, 2, 3]
[1, 2, 3, 4]
1
```

## Basic operations

```rua
let xs = [3, 1, 2];
xs.push(4);
print(xs);            // [3, 1, 2, 4]
print(xs.len());      // 4
print(xs[0]);         // 3
xs[0] = 30;           // indexes are assignable
```

## Methods

| Method | Meaning |
| --- | --- |
| `len()` | length |
| `push(v)` / `pop()` | push and pop at the end; `pop` on an empty array returns `None` |
| `insert(i, v)` / `remove(i)` | insert and remove in the middle; `remove` returns the removed element |
| `contains(v)` | whether the value is present |
| `map(f)` / `filter(f)` / `flat_map(f)` / `reduce(init, f)` | collection pipeline, each returning a new array |
| `sort()` / `sort(cmp)` | sort in place |

## Collection pipeline

```rua
let n = [3, 1, 2];
print(n.map(|x: int| -> int { x * 2 }));      // [6, 2, 4]
print(n.filter(|x: int| -> bool { x > 1 }));  // [3, 2]
print(n.reduce(0, |a: int, b: int| -> int { a + b }));  // 6
```

`map` and `filter` return a **new array** and leave the original alone. `sort` is **in place** — the only method that mutates the array.

`sort(cmp)` takes a comparison function; a negative result means `a` comes first:

```rua
n.sort(|a: int, b: int| -> int { b - a });    // descending
```

## Empty literals

```rua
let xs: array<int> = [];      // element type given
let ys = [];                  // not given: elements stay dynamic
```

The first nails the element type down: `xs.push("a")` reports `expected int, found string` on the spot, and `xs[0]` comes back as `int`, ready for arithmetic.

The second says nothing. Anything may be pushed, and `ys[0]` is dynamic — `ys[0] + 1` still runs (the value decides at runtime), but handing it to something that wants `int` needs an assertion:

```rua
let n: int = ys[0];         // compile error
let n: int = ys[0] as int;  // accepted
```

This is the broken chain from the [Types](./typing.md) chapter: container indexing is one of the break points, and `as` is where it is spliced back. With no element type fixed, the array stays "holds anything".

## Out of bounds is a runtime error

```rua
xs[10]
```

```text
runtime error: index out of bounds (4:12): index 10 is out of bounds (length 3)
```

Row and column included, exit code 1. It **does not return `None`** — unlike dicts: an out-of-bounds array index means the index arithmetic is wrong, and carrying on has no meaning.

## Next

Arrays are read by position; dicts are read by name.
