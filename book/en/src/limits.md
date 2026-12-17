# Limits

> [中文版](./zh/limits.html)

This page answers "can it do this?"

## Already available

- the full language core: variables, control flow, functions, closures, `struct`, `enum`, `trait`, pattern matching
- containers: arrays and dicts, with `map` / `filter` / `reduce` / `sort` pipelines
- error handling: `Result`, `?`, runtime errors with row and column
- modules: multiple files, `use`, inline `mod`
- types: annotations, inference, `as` / `has`, container annotations, type aliases
- embedding: the analyze / compile / run API, host functions registered on two tracks
- delivery: `.ruab` bytecode images, AOT, optional JIT
- coroutines: `async fn` / `await`, lazy, nestable, the same handle can be awaited repeatedly

## Decided against

| Not doing | Why |
| --- | --- |
| generics | the scripting layer does not need them; compile time grows faster than the benefit |
| inheritance | traits plus composition are enough |
| macros | debugging cost far outweighs the benefit |
| `Drop` / destructors | the GC owns lifetimes and guarantees no timing |
| associated types | without generics there is nothing to associate |
| `static` (mutable globals) | no runtime global state; use `const` for read-only constants |
| files / network / processes | a script uses only what the host hands it |
| random numbers | same, plus they hurt reproducibility |

## Not yet done

- a complete standard library (currently math / string / container methods)
- a debugger (`--profile` and `disasm` exist; breakpoints do not)
- a package manager (modules rely on directories and `use`)

## The test

A feature is worth adding if three things hold:

1. it does not make "change one line and it takes effect" slower
2. it does not make "what can a script touch" unauditable
3. it cannot be done on the host side instead

Only when all three pass does it go in.

Milestones and the reasoning case by case live in `doc/05-能力边界.md`.
