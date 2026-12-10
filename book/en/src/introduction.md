# Introduction

> [中文版](./zh/introduction.html)

Rua is a dynamic scripting language that embeds in Rust programs.

The host is a Rust program, and Rua covers the part that needs to change without a recompile: decision rules in designer config, thresholds that ops wants to tune, automations written by users, scenario descriptions in test cases.

Scripts compile to compact bytecode and run on a stack-based VM inside the host process. No child process, no compiler in the release package, nothing for users to install.

```rua
{{#include ../../examples/hello.rua}}
```

Save that as `hello.rua`, then:

```text
$> rua run hello.rua
Hello, Rua
```

## Rust-shaped

`struct`, `enum`, `trait`, `impl`, `match`, closures, `?`, `use` are all Rust shapes. Someone coming from Rust barely needs to relearn syntax.

But these are **absent**: generics, lifetimes, borrow checking, `Drop`, macros, inheritance. That is not "unfinished" — [Limits](./limits.md) explains item by item why. Async is the exception: it exists, and it is not sugar — it is a real VM-driven coroutine, see [Async](./async.md).

## Types exist, with a different status

Annotations do not play the role they play in Rust. Rust's annotations are input to the compiler; Rua's are **a contract for the static checker**:

- With `fn f(a: int) -> int`, passing a string is a compile-time error.
- With `let x = 1`, `x` is only "currently seen as `int`"; assign it a string later and it steps aside.

The rule in one sentence: **an annotation is a contract, inference is provisional**. Details in [Types](./typing.md).

## Conventions in this book

The code for each chapter lives under `book/src/examples/`; listings are not copied into the markdown but pulled in with mdbook's include directive, so the code in the docs and the code that runs are the same file.

Every output shown was really produced. If yours differs, that is a bug.
