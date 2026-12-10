# Building and Shipping

> [中文版](./zh/building.html)

## Two artifacts

| Form | Command | Needs source | Needs compiler |
| --- | --- | --- | --- |
| `.rua` source | plain `run` | yes | yes |
| `.ruab` bytecode | `rua export x.rua -o x.ruab` | no | no |

A `.ruab` is an image: the function table, constant pool, and type table packed into one file. Running it needs neither source nor compiler — that is the shipping form that does not expose source.

## Compile cache

`--cache` uses a `ruac/` directory, but **nothing is persisted to disk** — it starts empty with each process. Its purpose is to avoid recompiling the same module twice within one run.

## AOT

`rua-aot` lowers bytecode to Rust source and hands it to `rustc`. That is the route for "I want an exe without a VM".

The cost is build time; the payoff is zero warm-up at start and no interpreter overhead.

## JIT

JIT is a **compile-time feature flag**, not a runtime switch:

```powershell
cargo build -p rua-cli --release --features jit-hooks
```

With it on, `run --profile` prints type feedback points ordered by hit count — the way to judge which call sites are worth specializing.

## Platforms

Windows / Linux / macOS are the primary targets; for WASM there is the `rua-wasm` crate, with reduced capability (no host function registration means no I/O).

## Release checklist

1. `cargo test --workspace` is all green
2. `cargo build -p rua-cli --release`
3. run every example under `examples/`, output matching the docs
4. tag, write the CHANGELOG

Details in `doc/06-构建与交付.md`.
