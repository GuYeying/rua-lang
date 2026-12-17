# Program Structure

> [中文版](./zh/structure.html)

One `.rua` file is one module. The entry point is `fn main()`.

```rua
fn main() {
    print("hello");
}
```

`main` may take parameters (used by `rua bench`) and may return a value (`rua run` does not print it):

```rua
fn main(n: int) -> int {
    return n * 2;
}
```

## Only declarations at the top level

`fn`, `struct`, `trait`, `impl`, `use`, `const` — that is the whole list (plus `mod` / `type`). **Statements are not allowed**: there is no top-level code, all code lives in functions.

`const NAME: T = expr;` declares a compile-time constant with a required type annotation; it is evaluated at compile time and inlined at each use. Only scalars and pure operators are allowed (no function calls, container/object literals or control flow). `pub const` is visible across modules. There is **no `static`** (no mutable global state).

```rua
fn max_retries() -> int { 3 }
```

## One file, one module

A module's name comes from its file name. `struct Entity` in `game/entity.rua` is referenced elsewhere as `entity::Entity` (or after a `use`).

The rules for loading multiple modules are in [Modules](./modules.md).

## Semicolons

Statements are separated by semicolons. Block expressions (`if`, `match`, `{}`) need no trailing semicolon — the block's value is the expression's value.

```rua
let a = if true { 1 } else { 2 };   // the block's value
print(a);                            // 1
```
