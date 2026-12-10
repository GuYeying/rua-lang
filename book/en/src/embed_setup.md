# Putting Rua Inside a Rust Program

> [中文版](./zh/embed_setup.html)

The whole pipeline is three steps: **analyze → compile → run**.

## Add the dependency

```toml
[dependencies]
rua = { path = "path/to/rua/crates/rua" }
```

`rua` is the facade; it already re-exports `syntax` / `analysis` / `bytecode` / `compile` / `vm` / `core`. You normally do not need to depend on the other crates directly.

## Three objects

| Object | What it is | Lifetime |
| --- | --- | --- |
| `AnalyzedProgram` | analysis result: AST + module graph + diagnostics | can be dropped once compiled |
| `Arc<Unit>` | compiled artifact: function table + constant pool + type table | **reusable**, one copy can run many times |
| `Vm` | execution state: stack, frames, GC heap | **stateful**, one instance can run repeatedly |

`Unit` is wrapped in `Arc`, meaning **compile once, share across threads** (each thread gets its own `Vm`).

That split decides how you integrate:

- scripts change often → re-analyze and recompile on each change, reuse the `Vm`
- scripts stay fixed → compile once, keep the `Arc<Unit>`, swap or reuse a `Vm` per call

## A complete example

There is a runnable version in the repository:

```powershell
cd Rua
cargo run -p rua --example embed
```
