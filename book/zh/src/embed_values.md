# 传参与取值

> [English](../embed_values.html)

## 构造参数

```rust
vm.run(&unit, idx, vec![
    Value::Int(1),
    Value::Float(1.5),
    Value::Str("x".to_string()),
    Value::Bool(true),
    Value::None,
])?;
```

`Value` 是 16 字节的标签联合（tag 在偏移 0，payload 在偏移 8）。所以**复制一个 `Value` 很便宜**，深拷贝才贵。

数组、字典、struct 实例在 `Value` 里存的是 `GcRef`（一个 64 位索引 + 代数），不是数据本身。

## 取返回值

```rust
let v = vm.call(&unit, "main")?;
match v {
    Value::Int(n) => println!("{n}"),
    other => println!("{}", vm.display_value(&other)),
}
```

`vm.display_value(&v)` 用的是 `print` 那套格式，日志和调试用它最省事。

## 取值助手

```rust
v.as_int();      // Option<i64>
v.as_float();    // Option<f64>
v.as_bool();     // Option<bool>
```

名字对不上返回 `Option::None`，不 panic。

## 注意

- 脚本里返回的 `None` 对应 `Value::None`
- 传进去的数组/字典是 GC 对象，脚本改了宿主能看到（同一个对象）
- 但 `Vm` 的 GC 会在调用之间回收**没人引用**的对象；要长期持有，得在宿主侧保住引用（`GcRef` 存活规则见[执行模型](./execution_model.md)）