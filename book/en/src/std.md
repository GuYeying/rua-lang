# The Standard Library

> [中文版](./zh/std.html)

```rua
{{#include ../../examples/std.rua}}
```

Output:

```text
7
2
1
5
true
```

## What is in it

| Module | Contents |
| --- | --- |
| `std::math` | `abs` / `min` / `max` / `clamp` and friends |
| `std::string` | `split` / `trim` / `replace` / `parse_int` … |
| `std::time` | `now_ms` and friends |
| `std::env` | `args` / environment variables |
| `std::path` | path joining and tests |
| `std::process` | `exit` |
| `std::thread` | thread helpers |
| `std::result` | `Result` / `Ok` / `Err` |
| `std::io` | file I/O (**feature gated**) |

## Two call forms

Functions in `std::math` can be called through the module, while functions in `std::string` also have a method form:

```rua
use std::math;
math::abs(-7)          // module form

"a,b".split(",")       // method form, same as string::split("a,b", ",")
n.clamp(0, 5)          // likewise
```

The rule: when the first parameter is a `string` or a number, the call can be written as a method. It is sugar — the same call is emitted either way.

## Number methods

| Method | Effect |
| --- | --- |
| `abs()` | absolute value |
| `clamp(lo, hi)` | pin into a range |
| `to_string()` | convert to string |
| `min` / `max` | use `math::min(a, b)` |

## Boundaries

The standard library is positioned as "the minimal set for an embedded language", not "everything you might need":

- no file, network, or process access by default — `std::io` requires an explicit feature
- no random numbers (they would break reproducibility)
- no regex, JSON, or date formatting

When you need those, hand in host functions; see [Embedding](./embed_setup.md).

## Next

Beyond the standard library there are a few language-level builtins that do not belong to any module. The next chapter lists them all.
