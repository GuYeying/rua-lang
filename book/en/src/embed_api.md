# Host API

> [中文版](./zh/embed_api.html)

## Analysis

```rust
let program = rua::analyze_source(src);     // single file
program.is_clean();                         // any errors? (warnings do not count)
program.diagnostics;                        // Vec<Diagnostic> { severity, message, span }
```

For multiple files use `load_module_graph(...)` with a `ModuleLoader` implementation (see [Multiple Modules](./embed_modules.md)).

## Compilation

```rust
let unit = Compiler::new(Box::new(loader)).compile(&program)?;
```

When the script calls host functions, the compiler has to be told the names **before** compiling, otherwise call sites cannot be resolved:

```rust
let cc = Compiler::new(Box::new(loader))
    .with_host("__host_twice", 1)      // one free function: name + arity
    .with_hosts(HOSTS)                 // a whole list
    .with_type_method("Point", "len"); // one type method
let unit = cc.compile_graph(&graph)?;
```

This is a **two-track** arrangement: declared at compile time, registered at runtime, with names that must match.

- declared but never registered → a runtime "host function not registered"
- registered but never declared → a compile-time "unknown name"

The friction is deliberate: it makes "what a script can reach" an auditable list.

## Execution

```rust
vm.call(&unit, "main")?;                              // by name, no arguments
vm.run(&unit, idx, vec![Value::Int(1)])?;             // by index, with arguments
Vm::find(&unit, "add");                               // name -> index
vm.steps();                                           // cumulative instruction count
vm.gc_runs();                                         // how many GC rounds have run
vm.display_value(&v);                                 // to string, in print's format
```

## Registering host functions

```rust
vm.register("__host_twice", |vm: &mut Vm, args: &[Value]| {
    let n = args[0].as_int().unwrap_or(0);
    Ok(Value::Int(n * 2))
});
```

The signature is `Rc<dyn Fn(&mut Vm, &[Value]) -> Result<Value, RuaError>>`. That `Rc` is exactly why `Vm` is not `Send` — **a `Vm` stays on one thread**.

## Replacing output

`print` writes into an `OutputSink`, which the host can swap for a log, a buffer, or a console in the UI.
