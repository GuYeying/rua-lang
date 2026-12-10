# Getting Started

> [中文版](./zh/getting_started.html)

## What you need

- A Rust toolchain that can compile edition 2024 (`rustc 1.85` or newer)
- Nothing else — the compiler, the VM, and the CLI all live in one workspace

```powershell
git clone https://github.com/GuYeying/rua-lang
cd rua-lang/Rua
cargo build -p rua-cli --release
```

The artifact is `target/release/rua.exe` (`rua` on Linux and macOS). Below, `rua` refers to it.

## The first program

```rua
{{#include ../../examples/hello.rua}}
```

Save it as `hello.rua`, then:

```text
$> rua run hello.rua
Hello, Rua
```

Unlike Rust, `main` is not required — but **statements are not allowed at the top level**. All code lives in functions and the entry point is `fn main()`; `fn main` may take parameters (used by `rua bench`) and may return a value (`rua run` does not print it).

## Six subcommands

| Command | What it does |
| --- | --- |
| `rua run <file>` | Compile and execute. Options: `--time` prints phase timings, `--profile` prints type feedback points, `--no-check` skips static errors, `--cache` uses the `ruac/` compile cache |
| `rua check <file>` | Front end and static checks only, no execution |
| `rua export <file> -o out.ruab` | Compile to a bytecode image; running it needs neither source nor compiler |
| `rua disasm <file>` | Disassemble and inspect the bytecode |
| `rua bench <file> --n 1000 --iters 10` | Run repeatedly, timing compilation and execution |
| `rua parse <file>` | Parse only and print the AST, for chasing syntax problems |

A `.ruab` is Rua's compiled artifact: `run` accepts both `.rua` and `.ruab`, and the latter skips the compile phase. Use it for distribution that does not expose source.

Exit codes: the return value of `fn main() -> int`, or an explicit `std.process.exit(n)`; a runtime error gives `1`.

## Start with these two samples

```powershell
rua run ..\book\src\examples\variables.rua
```

```rua
{{#include ../../examples/variables.rua}}
```

```text
$> rua run variables.rua
11
2
1
现在它是字符串了
1
[1, 2]
{"k": 1}
```

The Chinese line is data that the script prints — example output is never translated.

There are three differences from Rust in this snippet, taken up one at a time in the next chapter: no `mut`, shadowing creates a new variable, and an inferred type can be loosened by a later assignment.

More samples live under `Rua/examples/` in the repository, each subdirectory with its own README.
