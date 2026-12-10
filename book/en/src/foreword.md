# Foreword

> [中文版](./zh/foreword.html)

The hardest part of writing a language is not what it can do — it is deciding what it will not do.

Rua is an embeddable scripting language for Rust programs. The host is Rust; the script is the layer that is optional, hot-editable, and written by users, designers, or ops. It compiles to compact bytecode and runs on a stack-based virtual machine inside the host process: no second process, no JIT warm-up, no compiler shipped inside the release package.

Plenty of answers to this need already exist: Lua, Rhai, Rune, Deno, WASM plugins. So it is more useful to say up front where Rua differs than to list features.

## Why build another one

The question I get most: Lua has plenty of users, Rhai and Rune already exist — what is the point.

Two holes.

Rune's objects are reference-counted, so two that point at each other never go away. Scripts are full of exactly that shape: a node holding its parent, a form holding its validator, a state machine holding the cell it goes to next. It is not a mistake in Rune; that is what reference counting does — either you break the cycle yourself with a weak pointer, or the engine carries a cycle detector. Rua marks and sweeps instead: walk down from the roots, and whatever cannot be reached is garbage. Cycles fall out with the rest, and nobody has to think about them.

Rhai runs a call to completion. On the host side an `await` can just let go; Rhai cannot play along, because it has no way to cut a script in half and leave it hanging. In Rua `async fn` and `await` are part of the syntax: a script stopping mid-statement, handing control back, and resuming when the condition is met is ordinary.

On static types — one thing first: this is not an attempt to turn a script language into Rust.

The line "an annotation is a contract" reads too easily as "then how dare you call it a scripting language". The contract is for the compiler. To emit machine code it has to know whether this operand is an integer or a string, which slot this field sits in; without that it can only fall back to the interpreter. So the more you annotate, the more gets compiled — and code that is not annotated still runs, just on the interpreter. Do not take my word for it; the numbers in [Limits](./limits.md) were measured.

If you want to write something down and still refuse to be checked, there is a way: put the annotation in a string.

```rua
fn add(a: int, b: int) -> int { a + b }

fn main() {
    let f: "add — do not write subtract" = add;
    print(f(2, 3));   // 5
}
```

Not one token inside those quotes is parsed. `"function(int, int) -> int"` behaves the same — do not imagine it quietly checks the shape for you, it does not. It is a sticky note you can keep in the code.

The other side of the same coin: fields and methods are counted where they are declared, and they never grow afterwards. A `struct` has the fields it has, a `trait` has the methods it has, and at runtime nobody gets to stick anything new onto an object.

Sounds like overreach. But once a script is live, the painful part is not the typo, it is the typo that stays quiet: one letter missing from a field name reads back as nothing, does not complain, and blows up thirty lines later with a log line saying "this should not be empty" — and you go count lines. With the field set fixed, one missing letter is reported on the spot. Incidentally, field reads and writes become indexed instead of a name scan.

A container you can add keys to whenever you like still exists; it is called `dict`, it has always allowed that, and it does not pretend to be an object.

For classification, "gradually typed" is the most accurate label: the type system is there, whether you write it is up to you, and how hard it checks can be dialled one notch at a time. But I cannot say it that neatly out loud — annotated gets faster, unannotated still runs, and it compiles to machine code. Neither "dynamic scripting language" nor "static language" fits; forcing either one feels wrong.

## Three deliberate trade-offs

**One: Rust-shaped syntax, without Rust's type system.**

Scripts have `struct`, `trait`, `match`, `impl`; people arriving from Rust do not need to relearn syntax. But there are no generics, no lifetimes, no borrow checker, no `Drop`.

Type annotations do exist, with a different status than in Rust: **an annotation is a contract, inference is only provisional** (the [Types](./typing.md) chapter goes into it). Write `fn f(a: int)` and the function really only works on `int`; write `let x = 1` and `x` is merely "currently seen as `int`" — assign a string to it later and the type steps aside.

This is not "not finished yet", it is "not doing it". The value of an embedded scripting layer is that one changed line takes effect. Bring Rust's compile-time proofs over here and you bring the compile time and the mental overhead with them.

**Two: the capability set is minimal, and the boundary is written down in the docs.**

No files, no network, no processes, no time, no random numbers. A script can use exactly what the host hands it.

This is often read as a defect. Look at it from the other side: if a script could read files on its own, the claim "this script is safe" could never hold. Host functions must be registered explicitly, with names aligned on both sides; miss one and you get a runtime "host function not registered" — that friction is deliberate, because it turns "what can this script touch" into an auditable list.

**Three: get the answer right before getting it fast.**

Integer overflow is a runtime error: no wrapping, no clamping. Division by zero is an error, not `inf`. An out-of-bounds index points at the offending line with row and column.

In C-family languages these are performance concessions. But the scripting layer is called far less often than one imagines — the genuinely hot loop belongs on the Rust side. Rua's job is to move decision logic out of Rust, not to rewrite the engine in script.

## Where it stands

Version 0.4.0, a personal project, still early. The full language core, the module system, `enum`, `trait`, pattern matching, and the host embedding API all work; the standard library is a minimal set, with `io`, time, and threads behind optional features.

Everything in this book is **implemented and verified by tests**. What is missing is mostly unsupported on purpose — that is not an omission, it is the [limits](./limits.md).

## How to read this book

- First contact: start with [Introduction](./introduction.md) and [Getting Started](./getting_started.md), get one script running, then read on.
- Coming from Rust: jump straight to [Differences from Rust](./vs_rust.md); that page saves half the stumbling.
- Embedding Rua in your own program: read the [Embedding](./embed_setup.md) group.
- Wondering "can it do this?": check [Limits](./limits.md).

Every chapter's code is a real file under `src/examples/`, and the listings in the text are those very files. Change an example, run it, paste the output back — that is more reliable than maintaining two copies of the code.
