# Strings

> [中文版](./zh/strings.html)

```rua
{{#include ../../examples/strings.rua}}
```

Output:

```text
3
2
Rua!
RUA
["a", "b", "c"]
3
12
None
42
```

## Length counts characters, not bytes

`"汉字".len()` is **2**, not 6 — two characters, six bytes of UTF-8.

The same holds across the whole string API: the start of `substr` and the index returned by `index_of` are both character offsets. The reason is that a script sees text; leaking UTF-8 byte offsets only produces off-by-N bugs on non-ASCII input.

## Interpolation

```rua
let name = "Rua";
print("hello, {name}!");      // hello, Rua!
print("1 + 2 = {1 + 2}");     // 1 + 2 = 3
```

What sits inside the braces is an **expression**, not just a variable name. This is the only formatting facility — there is no `format!`.

## Methods

| Method | Returns | Notes |
| --- | --- | --- |
| `len()` | `int` | character count |
| `substr(start, len)` | `string` | slices by character |
| `split(sep)` | `array<string>` | |
| `trim()` | `string` | strips whitespace at both ends |
| `to_upper()` / `to_lower()` | `string` | |
| `replace(from, to)` | `string` | |
| `repeat(n)` | `string` | |
| `contains(part)` | `bool` | |
| `starts_with(p)` / `ends_with(p)` | `bool` | |
| `index_of(part)` | `int` | **-1** when absent |
| `count(part)` | `int` | number of occurrences, no allocation |
| `parse_int()` | `int?` | |
| `parse_float()` | `float?` | |

## A failed parse gives None

```rua
"12".parse_int()      // 12
"abc".parse_int()     // None
```

This is **not** a runtime error. Bad user input or a wrong file content is a data problem, not a broken program — the same line drawn in [Errors](./errors.md).

## `+` only concatenates strings

```rua
"a" + 1               // compile error
```

```text
error: `+` cannot be used with string and int
```

Write `"a" + (1).to_string()`. The restriction keeps `+` fully predictable: no implicit conversion that depends on operand order.

## No mutable strings

`acc = acc + "x"` allocates a new string every time. Measured in a hot loop, memory grows linearly at **about 3.7KB per iteration** — you hit the memory wall before the CPU one.

To join a lot of text, collect the pieces in an array and `join` at the end.

## Next

Strings and numbers are values. Operators decide how values combine.
