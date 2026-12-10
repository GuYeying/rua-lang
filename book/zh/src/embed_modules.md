# 多模块与错误

> [English](../embed_modules.html)

## MemoryLoader

`MemoryLoader` 是"按模块名给源码"的实现：

```rust
let loader = MemoryLoader::new(vec![
    ("util".to_string(), "pub fn twice(x: int) -> int { x * 2 }".to_string()),
]);
```

它接收 `(模块名, 源码)` 列表，自己算依赖顺序。

生产环境换成读文件、读数据库、读网络的 loader——只要实现 `ModuleLoader` trait。

## 错误处理

三层都要处理：

```rust
// 1. 分析期
let program = analyze_source(src);
if !program.is_clean() {
    for d in &program.diagnostics { /* d.severity / d.message / d.span */ }
}

// 2. 编译期
let unit = cc.compile(&program)?;     // 宿主函数未声明、模块找不到

// 3. 运行期
let v = vm.call(&unit, "main")?;      // 越界、断言失败、未注册
```

三层的错误**不能混着报**：分析期是"脚本写错了"，编译期是"接线没接对"，运行期是"数据不对"。混在一起用户没法定位。

## 建议

- 分析期的诊断原样展示给用户（带行列号，它已经排好序）
- 编译期错误是宿主自己的 bug，记日志 + 别把脚本加载进来
- 运行期错误要能映射回脚本位置，`RuaError` 里带 span