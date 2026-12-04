# ADR-018：`has` —— 能力断言

- 状态：已采纳（2026-12）
- 补充：ADR-012（`as` 是断言）、ADR-016（trait 契约与 `as` 的静态面）、ADR-017（容器元素断言）

## 1. 背景：`as` 碰不了 trait，动态场景无路可走

ADR-016 之后 `x as Shape` 会明确报错，不再静默退化成 `as any`。但报错只说明了
"不行"，没给替代：

```rua
fn area_of(x: any) -> int {
    x.area()        // 按名字线性找，能跑
}
```

上面这段能跑，是因为 `CallMethodDyn` 按 `descriptor.methods` 的名字找。但它**不检查**
`x` 到底实现了 `Shape` 还是只是碰巧有个同名方法。值来自 `any` 时，没有任何办法
在进入这段逻辑之前确认"它能当 Shape 用"。

`as` 干不了这件事，原因不是实现没做，而是语法位置不允许：

- `x as int` 的结果静态类型是 `int`，能赋给 `int` 变量。
- `x as Shape` 的结果静态类型只能是 `Ty::Named("Shape")`。于是 `let s: Shape = x as Shape`
  成立 —— 但 `Shape` 没有字段布局，`s.field` 编译崩，`s.area()` 走哪条分派也说不清。

`as` 要求"目标是一个类型"，trait 不是类型。这是硬约束。

## 2. 决定：`has` 是断言，结果类型 `bool`

```
x has Shape
```

- `Shape` 只出现在**被查的位置**，不进类型系统。
- 结果是 `bool`，能参与 `if`、`&&`、赋值。
- **不符就 `panic`** —— 和 `as` 一样是断言，不是查询。

三个写法分工：

| 写法 | 问什么 | 结果 | 不符时 |
| --- | --- | --- | --- |
| `x as T` | 你是 `T` 吗（身份） | `T` | panic |
| `x has Shape` | 你能当 `Shape` 用吗（能力） | `bool` | panic |
| `reflect::implements(x, "Shape")` | 同上 | `bool` | `false` |

多 trait 用 `&&`，不引入 `(A, B)` 括号形式：Python 的 `isinstance(x, (A, B))` 是 **OR**，
括号形式在跨语言阅读时容易读反。`&&` 已经存在（emit 用 `JumpIfNot` 拼短路），
`has` 的优先级放进比较运算符那一档，parser 零改动。

## 3. 实现：零新指令

`x has Shape` 编译成"一次内建调用 + 一句 `Panic`"：

```
LoadConst   a1, "Shape"          ; Const::Str
Call        base, argc=2         ; Builtin::Implements，实参 base+1 / base+2
JumpIf      base -> ok
LoadConst   m, "`has` 断言失败：…"
Panic       m
ok:
Move        dst, base
```

`Op` 一个字节没加。理由还是 M3.6 那两条实证（`TryPropagate` 内联 35→46 ms、
`IsType` 内联 35→45 ms）：**主循环体积是性能项**，为一条冷路径加分支不值。
本来准备加 `Op::HasTrait = 0x37`，这个分工让它不必存在。

代价是走一趟 `call_builtin`（`argc` 检查 + 分派），比专用指令贵。`has` 是冷路径，
且和 `reflect::implements` 共用同一份实现 —— 不会出现"断言说实现了、查询说没有"。

## 4. `ClassDescriptor.traits` 终于填上了

`rua-core/src/descriptor.rs` 里 `traits: &'static [TraitImpl]`、`trait_impl()`、
`implements()` 早就写好了，`TraitImpl` 里甚至留着 `vtbl: &'static [FuncRef]`。
但从 ADR-005 到现在，`rua-compile/src/types.rs` 给每个 descriptor 一律填 `NO_TRAITS`，
**全仓库没有一处往里写过一条**。地基挖了、钢筋埋了、混凝土没浇。

这次改动：

- `TraitImpl.trait_id: TypeId` → `trait_sym: SymbolId`。trait 不在 `Unit.types` 里，
  拿不到 `TypeId`；`SymbolId` 天然全局唯一，`Unit::symbol()` 能取回名字，而 `has`
  本来就要比名字。
- 删 `vtbl`。ADR-005 定的是"无 vtbl、按 `CallMethodDyn` 名字线性找"，留一个永远空的
  字段只会让人以为有分派表。
- `types::build` 在第二遍建 descriptor 时按 struct 末段名查表填 `traits`。

## 5. 模块：全图 impl 表在哪建

`impl Shape for Sq` 可以写在任意模块，包括只 `use` 了 `Sq` 的模块。而 descriptor 是
`Box::leak` 的 `&'static` —— 编到模块 B 的 `Sq` 时，模块 A 里的 impl 已经写不进去了。

结论是**不必额外考虑**：`types::build` 拿到的 `modules` 就是全图的
`&[(&str, &Symbols)]`，它已经在同一遍扫描里建 `methods` 表（`impl` 方法 → `MethodDesc`），
用的就是 `symbols.impls` 和 target 末段。给 trait 建表只是同一个循环里再加一张表，
顺序天然正确：表先建完，descriptor 后建。

所以不需要改 `compile_graph`，也不需要两阶段编译。

## 6. trait 名的可见性

`has` 的 trait 名在 analysis 阶段校验，但跨模块可见性做不干净：

- `use a;` 只绑定模块名，`a` 里的 trait **不进** `known.traits`（这是既定语义）。
  所以在 `main` 里写 `x has a::Shape`，编译期查不到 `Shape`。
- 但用户写了全路径，已经表达了"这是外部模块的"。

处理：**单段名必须在编译期查得到**（`known.traits`、内建 trait、或本模块写过
同名的 `impl`），**带 `::` 的路径直接放行**，交给运行期。

```rua
x has Shpae       // 编译错误：未定义的 trait `Shpae`
x has a::Shape    // 放行，运行期按末段 "Shape" 查
```

拼错的多半是单段名，这条规则把最可能出错的情况挡住了，又不制造跨模块假报。

## 7. 已知偏差

1. **按末段名比**。`a::Shape` 和 `b::Shape` 在运行期是同一个名字。两个模块都定义了
   `Shape` 且都有 `impl` 时，`has` 分不开。要和 `impl` / `as` 的短名规则一致，
   就得先让 `KnownTypes` 保存模块归属（这是一项独立工作）。
2. **跨模块重复 impl 不报错**。模块 A 和 B 各自 `impl Shape for Sq` 都能过（`check_one_impl`
   只查本模块），表里会合并成一条（建表时按末段去重）。
3. **宿主 opaque 类型恒 `false`**。`.ruai` 声明的类型没有 descriptor，`has` 永远失败。
4. **`has` 不改变静态类型**。`if x has Shape { ... }` 里面 `x` 还是 `any`，方法调用
   仍走 `CallMethodDyn`。这是刻意的：改类型需要流敏感分析，而 `has` 的价值是
   "失败点前移"，不是类型收窄。

## 8. 测试

`crates/rua/tests/e2e.rs`（+6，119 → 125）：

- `has_trait_is_true_for_implementer`
- `has_trait_rejects_other_type` —— panic 消息含"没有实现 Shape"
- `has_trait_unknown_name_is_compile_error` —— 单段名拼错
- `reflect_implements_is_false_for_non_object` —— `int` / `array` 返回 false
- `has_trait_works_across_modules` —— impl 在 `b`、消费在 `main`
- `dict_has_method_is_not_has_syntax` —— `m.has("k")` 不被断言语法抢走
