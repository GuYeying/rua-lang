# Multiple Modules and Errors

> [中文版](./zh/embed_modules.html)

## MemoryLoader

`MemoryLoader` implements "hand over source by module name":

```rust
let loader = MemoryLoader::new(vec![
    ("util".to_string(), "pub fn twice(x: int) -> int { x * 2 }".to_string()),
]);
```

It takes a list of `(module name, source)` and works out the dependency order itself.

In production, swap in a loader that reads files, a database, or the network — all it has to do is implement the `ModuleLoader` trait.

## Error handling

All three layers need handling:

```rust
// 1. analysis
let program = analyze_source(src);
if !program.is_clean() {
    for d in &program.diagnostics { /* d.severity / d.message / d.span */ }
}

// 2. compilation
let unit = cc.compile(&program)?;     // undeclared host function, missing module

// 3. execution
let v = vm.call(&unit, "main")?;      // out of bounds, failed assertion, unregistered
```

The three layers **must not be reported as one bucket**: an analysis error means "the script is wrong", a compile error means "the wiring is wrong", a runtime error means "the data is wrong". Merged together, the user cannot locate anything.

## Recommendations

- show analysis diagnostics verbatim (they carry row and column and are already ordered)
- treat compile errors as the host's own bug: log them and do not load the script
- runtime errors must map back to a script position; `RuaError` carries a span
