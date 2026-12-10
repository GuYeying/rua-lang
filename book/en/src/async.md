# Coroutines: async and await

> [中文版](./zh/async.html)

```rua
{{#include ../../examples/async.rua}}
```

Output:

```text
2
2
12
惰性
```

## A call only builds a coroutine, it does not run it

```rua
let h = step(1);
```

Not a single line of `step`'s body has run. This is not "it has not got around to it" — it is the design:

```rua
async fn boom() -> int {
    let a: int = 1 / 0;
    return a;
}

let unused = boom();      // the first line divides by zero, and nothing happens
```

If the implementation ever degraded into "call means run", this snippet would blow up on the division immediately. The `惰性` line in the example exists to check exactly that.

## await takes the value out

`await h` yields the `int` inside the `Future<int>`, not the handle itself.

```rua
print(await one() + 10);   // 11 — await first, then +
```

## The same handle can be awaited repeatedly

```rua
print(await h);    // 2
print(await h);    // 2
```

It does not re-run, and it does not complain that "the task is not finished". That is why coroutine handles can be stored and passed around safely.

## Nesting is driven recursively

```rua
async fn chain(n: int) -> int {
    let a = await step(n);
    let b = await step(a);
    return b;
}
```

`chain` awaits `step`, and `step` may itself await — the driver recurses all the way down.

## await is only allowed inside `async fn`

Writing `await` in an ordinary function is a compile error:

```text
error: `await` is only allowed inside `async fn`: make the enclosing function `async fn`
```

This matches Rust's `async fn`: `await` needs a body that can be suspended and can save its state.

## Entry point: one trap with `async fn main`

`async fn main()` can be the entry point, but `rua run` will **not** await it for you. So there are two cases:

| the body of main | result |
| --- | --- |
| at least one `await` | the coroutine is driven to completion, returns `int`, exit code is normal |
| not a single `await` | `run` gets a `Future`, the exit code is treated as 0, and it prints a note |

```text
rua: `main` returned a Future; only `int` becomes the exit code (treated as 0)
```

To get an exit code, do not write a "purely synchronous async main" — either the body really awaits something, or use a synchronous `fn main`.

## Differences from Rust

| | Rust | Rua |
| --- | --- | --- |
| `Future` | a trait, needs an executor | a built-in object, driven by the VM |
| threads | must be `Send` to cross threads | single-threaded, no `Send` |
| combinators | `join!` / `select!` / `spawn` | none; write awaits in order |
| what `async fn` returns | `impl Future` | `Future<T>`, a runtime object that prints as `<Future#0>` |

The last row matters: `Future` is an ordinary printable value, so while debugging you can see directly that it has not been consumed.

## Next

That completes the language layer. What follows are the details of type annotations: annotation versus inference, nullability, assertions, aliases.
