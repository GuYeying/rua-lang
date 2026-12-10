# Execution Model

> [中文版](./zh/execution_model.html)

In one sentence: **the hot part lives in Rust, the changing part lives in script, and only data crosses the boundary.**

## Three places

In a game or any real-time host, script code usually lands in three places:

| Place | Who runs it | Suited to |
| --- | --- | --- |
| Rust in parallel | Rayon / thread pool | heavy work hitting hundreds of thousands of times per frame, needing every core |
| Script in batches | one `vm.run` handling a batch | hundreds to tens of thousands of times, logic a designer may change |
| Script at points | a single call | event callbacks, state transitions, condition checks |

The criterion is not "which is faster", it is **how often this piece of logic changes**. What changes often moves to script; what does not change and runs hot moves to Rust.

## Data has three shapes

| Shape | Lives in | Owns the lifetime |
| --- | --- | --- |
| Rust structs | the host | the host |
| `Value` | stack / registers | duration of the call |
| script objects (array, dict, struct) | the VM's GC heap | the GC |

What crosses the boundary is a `Value`. When a `Value` holds a `GcRef`, it points at an object on the VM heap — so **never stash a `GcRef` in long-lived host structures**; the GC does not know you are holding it.

To keep data longer, deep-copy it into Rust structs, or keep a host-side reference table.

## The life of one frame

```text
Rust computes the input (Vec<f64> or a few Values)
        ↓
vm.run(&unit, idx, args)      // one call, entering the script
        ↓
the script runs its logic (may allocate, may call host functions)
        ↓
returns Value or Result<Value>
        ↓
Rust deep-copies into its own structs
```

The key convention: **one call should do one thing**. Turning "1000 calls per frame" into "one call handling 1000 elements" changes the overhead by an order of magnitude — every `vm.run` pays a fixed entry and exit cost.

## When not to use this model

- millions of elements per frame → write Rust; the script only passes parameters in and reads results out
- lots of asynchronous I/O → there is `async` / `await`, but who waits and when it is driven is up to the host (the VM is single-threaded and does not poll I/O itself)
- sharing mutable state across threads → `Vm` is not `Send`; one VM per thread, communicate by message passing

## More

The full reasoning behind the three places, frame budgets, and the comparison with Godot are in `doc/07-执行模型.md`.
