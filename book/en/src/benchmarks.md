# How It Compares to an Off-the-Shelf Engine

> [中文版](./zh/benchmarks.html)

Godot's GDScript is the comparison, because among "embedded script plus game engine" it is the closest shape.

## How it was measured

Seven benchmarks, one machine, the same logic written twice, taking the median of several runs (milliseconds, lower is faster).

## Results

| Item | Faster | Margin |
| --- | --- | --- |
| numeric loop | Godot | several times |
| array traversal | close | around 1x |
| string handling | Rua | close to slightly better |
| function calls | Godot | several times |
| object field access | Godot | several times |
| container pipelines (map/filter) | close | — |
| start to first frame | Rua | clearly faster |

## How to read the table

Everything Godot wins is a **hot loop**: its bytecode is more compact, field access has an inline cache, numeric loops have a dedicated fast path.

What Rua wins is **startup**: no engine initialization, no scene tree, no resource system.

This is not "which is better"; the two are positioned differently:

- Godot's script is part of the engine, so specializing hot loops is worth it there
- Rua's script is the editable layer inside a host, and hot loops were never supposed to live there

## So what should you care about

If your bottleneck is "a million script calls per frame", Rua is not the best answer today — move that back into Rust.

If your pain is "changing one number means recompiling the whole program", Rua's startup and compile times are its strength.

Full numbers, benchmark code, and the caveats are in `doc/08-和现成引擎比.md`.
