# Arguments and Return Values

> [中文版](./zh/embed_values.html)

## Building arguments

```rust
vm.run(&unit, idx, vec![
    Value::Int(1),
    Value::Float(1.5),
    Value::Str("x".to_string()),
    Value::Bool(true),
    Value::None,
])?;
```

`Value` is a 16-byte tagged union (tag at offset 0, payload at offset 8). So **copying a `Value` is cheap**; only deep copies are expensive.

Arrays, dicts, and struct instances store a `GcRef` inside the `Value` (a 64-bit index plus a generation), not the data itself.

## Reading the result

```rust
let v = vm.call(&unit, "main")?;
match v {
    Value::Int(n) => println!("{n}"),
    other => println!("{}", vm.display_value(&other)),
}
```

`vm.display_value(&v)` uses the same format as `print`, which is the least effort for logs and debugging.

## Accessor helpers

```rust
v.as_int();      // Option<i64>
v.as_float();    // Option<f64>
v.as_bool();     // Option<bool>
```

A mismatched name gives `Option::None`; it does not panic.

## Notes

- a `None` returned from the script arrives as `Value::None`
- arrays and dicts passed in are GC objects; changes made by the script are visible to the host (same object)
- but the `Vm`'s GC may reclaim objects **nobody references** between calls; to hold one for longer, keep the reference alive on the host side (see the liveness rules in [Execution Model](./execution_model.md))
