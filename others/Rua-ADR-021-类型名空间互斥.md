# ADR-021：类型名空间互斥

- 状态：已采纳（2026-12）
- 相关：ADR-014（类型别名）

## 1. 背景：只有一半的检查

`type` 别名收集时查的是"四者互斥"：

```rust
if self.symbols.structs.contains_key(&t.name)
    || self.symbols.enums.contains_key(&t.name)
    || self.symbols.traits.contains_key(&t.name)
    || self.symbols.aliases.contains_key(&t.name) { 报错 }
```

但 `struct` / `enum` / `trait` 各自只查自己那张表：

```rust
if self.symbols.structs.contains_key(&s.name) { 报错 }   // 只查 structs
```

于是下面这段是合法的：

```rua
enum E { A }
struct E { x: int }     // 不报
```

两张表各存一份，`Ty::from_name("E")` 返回 `Named("E")`，谁都不是"E"的
唯一解释。建 descriptor 时按名字取，取到哪张表取决于遍历顺序 —— 这是
不确定行为，不是"后定义覆盖"。

## 2. 决定

`struct` / `enum` / `trait` / `type` 四者共用一个类型名空间，撞名一律报
"重复定义"，并保留第一次定义（后面的跳过，不级联）：

```rust
fn declare_type_name(&mut self, name: &str, span: Span) -> bool
```

报错文案指出"前面已经有一个 X 叫这个名字"，`X` 是 `struct` / `enum` /
`trait` / `类型别名`。

**`fn` 不参与**。Rust 里值空间和类型空间分开，`struct Foo` 与 `fn Foo`
共存不冲突；Rua 也一样 —— 类型注解位置只认类型名，表达式位置只认值和函数，
语法就分开了。函数之间仍然互斥（`collect_fn` 里那张表）。

## 3. 跨模块

检查在**模块内**做：每个模块有自己的 `Symbols`，`declared` 天然是按模块的。
所以

```rua
// a.rua
struct Vec2 { x: int, y: int }

// b.rua
struct Vec2 { x: int, y: int }
```

合法 —— 两个 `Vec2` 是两个不同的类型，各自的模块看得见自己的那个。

**但现在还区分不出来**：`Ty::Named` 存的是短名 `"Vec2"`，analysis 的
`KnownTypes`、`emit` 的类型表、`descriptor` 查找全按末段比。所以两个模块的
`Vec2` 在编译器眼里是同一个，`a + b` 拿到别家的 `add` 也能编过（ADR-019 §7.1）。

彻底解决要动类型身份：`Named` 存限定名（或全局 `TypeId`），`reflect` 输出时
再折回短名。那是单独一轮的重构，不在本 ADR 范围内。

## 4. 测试

`rua-analysis/tests/` 里补：`struct` 两次、`enum` → `struct` 撞名、
`trait` → `enum` 撞名、`type` → `struct` 撞名，各报一条且不级联。
