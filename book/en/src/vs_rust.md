# Differences from Rust

> [中文版](./zh/vs_rust.html)

Coming from Rust, read this page first.

## Cheat sheet

| Topic | Rust | Rua |
| --- | --- | --- |
| mutability | `let` is immutable, needs `mut` | `let` is assignable, no `mut` |
| types | hard compile-time constraint | annotation is a contract, inference is provisional |
| unannotated parameter | not allowed | it is `any` |
| empty value | `Option<T>` | `None` plus `T?`; `any` excludes `None` |
| errors | `Result<T, E>` + `?` | same shape, but `?` only handles a missing value |
| generics | yes | no (only `array<T>` / `dict<K,V>` / `Result<T,E>`) |
| lifetimes / borrows | yes | no, the GC handles it |
| `Drop` | yes | no |
| overloading | no | no |
| default parameters | no | no |
| macros | yes | no |
| `async` | yes (trait + executor) | yes (built-in coroutines, driven by the VM) |
| inheritance | no | no |
| top-level statements | no (need `fn main`) | same |
| constants | `const` / `static` | compile-time `const` only, no `static` |
| integer overflow | panic in debug / wrap in release | always a runtime error |

## The ones most likely to trip you

1. **`let` is assignable.** `let a = 1; a = 2;` is legal. Expressing "immutable" is down to naming and tests.
2. **Inference loosens.** `let x = 1; x = "s";` is accepted, but `x` is `any?` from then on and every later check goes through `as`.
3. **Empty containers need an annotation.** `[]` infers no element type.
4. **`any` does not accept `None`.** A parameter typed `any` cannot take `None`; use `any?`.
5. **`..` only belongs to `for`.** `let r = 0..5` is invalid.
6. **A file is a module.** The file name is the module name; there is no `crate::`.
7. **`+` does not mix types.** `"a" + 1` is an error; write an explicit `to_string()`.
8. **String concatenation is expensive.** Do not `acc = acc + x` in a hot loop.

## Porting your code

- delete `mut`, lifetimes, `&` / `&mut` (values are passed by value; objects are GC references)
- turn generic functions into unannotated ones, or split them into concrete functions
- replace `impl Trait` with the trait name
- do not write `Clone`: a `Value` is 16 bytes, so assignment copies it; arrays, dicts, and structs hold GC references inside the `Value`

## Two things often stated wrongly

- **String concatenation is not O(n²)**. It is linear with a large constant: measured at roughly 3.7 KB of memory growth per append, 40,000 appends take 816 ms and 147 MB. So you hit the memory wall first, but growth is still linear
- **`?` propagates `None`, not `Err`**: `e?` makes the function return `None` when `e` is empty. Propagating a `Result` error outward only works with `match` + `return`
