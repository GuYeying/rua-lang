# Error Handling

> [中文版](./zh/errors.html)

Rua splits "something went wrong" into two classes that are handled in completely different ways:

| Class | Examples | Handling |
| --- | --- | --- |
| the program is wrong | out of bounds, division by zero, overflow, failed assertion | runtime error, script stops, with row and column |
| the data is not what was expected | failed parse, lookup miss | `Result` or `None`, the script decides |

The dividing line is: **can this error be reasonably handled?** With an out-of-bounds index the program no longer has a correct state to continue from, and carrying on only spreads the damage; "the user typed something that is not a number" is an ordinary business branch.

## Result is an ordinary enum

`std::result` is just an enum, with no syntactic privileges:

```rua
{{#include ../../examples/errors.rua}}
```

Output:

```text
ok 12
err 不是数字
```

Two things to notice:

- `Ok` / `Err` are **variants**, not built-in keywords. So they can be `match`ed, `print`ed, and given a `Display`
- `match` needs a `_ =>` catch-all. `Result<T, E>` is a static annotation; at runtime it is still "an enum whose payload is `any`", and the static layer does not consider `Ok` / `Err` to cover everything

The second point feels odd at first, but it is the price of `Result<T, E>`: the two type parameters are only annotations and do not change the runtime shape.

## Passing errors outward: `match` plus `return`

Rua **has no** `?` for propagating `Result`. Raising an error upward is written out in full:

```rua
fn get(s: string) -> Result<int, string> {
    return match parse(s) {
        Ok(n) => Ok(n + 1),
        Err(e) => Err(e),
        _ => Err("未知"),
    };
}
```

It looks verbose. The trade-off: once `?` takes over `Result`, every reader has to carry one more piece of implicit control flow. Rua's place is the editable layer inside a host, where readability beats writing a few characters fewer.

## `?` only deals with None

The meaning of `e?` is: **if `e` is empty, the whole function returns `None`; otherwise take the value inside**. It only works with nullable annotations (`T?` / `any?`).

```rua
{{#include ../../examples/optional.rua}}
```

Output:

```text
4
None
```

`twice` returns `int?`; as soon as `find(...)?` gets `None`, it hands `None` straight to the caller — `v * 2` never runs.

So `?` sits exactly opposite to Rust's: Rust's `?` propagates `Err`, Rua's `?` propagates `None`. Using `?` inside `fn f() -> Result<int, string>` is rejected at compile time:

```text
compilation failed: `?` is only allowed in functions whose return type is nullable (`T?` / `any?`)
```

## Why out-of-bounds never becomes a Result

Out of bounds, division by zero, and overflow mean **the program is wrong**. Making them `Result` would turn every index access into a `match`, and the script would stop being readable.

This matches Rust: an out-of-bounds index there is a panic too, not an `Option`.

A real error looks like this:

```text
runtime error: index out of bounds (4:12): index 100000 is out of bounds (length 1)
```

Row and column included, exit code 1.

## Next

Beyond `Result` and `?`, what remains is how code is split across files: modules.
