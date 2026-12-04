# ADR-016：trait 契约与 `as` 的静态面

- 状态：已采纳（2026-12）
- 补充：ADR-012（`as` 断言）、ADR-014（静态检查器）

## 1. 背景：什么叫"trait 系统稳定"

做运算符重载之前，先要能信任 trait 本身。盘一遍当时的实际能力：

能做到 | 做不到
--- | ---
`trait Shape { fn area(self) -> int }` 能声明 | 声明里的**参数类型与返回类型不校验**
`impl Shape for Sq` 能写、能查重、能查方法齐不齐 | 实现里改个返回类型，一路绿灯
`impl Shape` 形参能收实现者，非实现者报错 | `s.area()` 的返回类型是 `Dynamic`，白瞎了声明
trait 对象运行期按名字线性分派 | 方法调用**实参**一个都不查
内建 trait（`Display`/`Add`/…）有形状 | `x as Shape` 静默变成 `as any`

最后一条是最严重的，见 §5。

## 2. 决定一：trait 声明是契约

`impl` 的每个方法，参数类型与返回类型都要和 trait 声明对得上：

```
trait Scale { fn mul(self, k: float) -> int }
impl Scale for Sq {
    fn mul(self, k: string) -> int { 0 }   // error: 第 1 个参数类型不符
}
```

一条例外：**一边是 `any`（或没标注）就放行**。半强类型的规则是"标了才管"，
实现比声明写得更宽是允许的（`-> any` 表示这个方法自己不保证类型），写得更窄不行
——那会在调用点按声明放过、运行期拿到别的类型。

实现方式：

- `MethodSig` 新增 `params: Vec<Option<TypeRef>>`（**不含 `self`**，与 `arity` 对齐）
- `check_one_impl` 在 arity 一致时逐个比对，`TyRef::resolve` 展开别名后再比
- 内建 trait 的签名只有形状没有类型，`params` 填 `None`，等于全部放行

## 3. 决定二：`method_sig` 两级查找

原来只查 `symbols.impls`（`impl 目标 { ... }` 的方法）。接收者是 **trait 名**时
（`fn f(s: impl Shape)` 里的 `s`，静态类型是 `Ty::Named("Shape")`），impls 里
没有 target 为 `Shape` 的项，于是只能返回 `Dynamic`。

现在落空后回落查 `symbols.traits` 里那个 trait 的声明：

```rua
trait Shape { fn area(self) -> int }
fn twice(s: impl Shape) -> int { s.area() * 2 }   // s.area() 现在是 int
```

这条同时给了 `MethodCall` 检查实参的依据：没有签名就不知道参数的期望类型。

## 4. 决定三：方法调用检查实参

`ExprKind::MethodCall` 以前只 `expr()` 一遍实参就丢，从不比对。现在：

- 个数：`args.len() != sig.arity` 报错
- 类型：逐个 `check_value`，`impl X` 位置走 `impl_bound`

覆盖面比 trait 更广：固有方法（`impl P { fn plus(self, n: int) }`）也一起检查了，
因为 `method_sig` 先查 impls。

## 5. 决定四：`as` 只放行 `Ty::Dynamic`

**这是个真 bug，不是缺口。** ADR-012 说"`as` 是断言，不符就 panic"，实际上：

```rust
if target.ty.is_dynamic() { 只发一条 Move }
```

而 `Ty::is_dynamic()` 的定义是 `matches!(self, Ty::Dynamic | Ty::Named(_))` ——
它把**具名类型**也算"不确定"。于是 `x as Point` 编译成一条 `Move`，
既不比对也不 panic，等于 `as any`。

`is_dynamic()` 那个语义本身没错，它是给 `compatible()` 用的：两个 `Named`
要不要判不兼容，得靠符号表，`Ty` 这一层没上下文（ADR-012 §4 讨论过）。
问题是 `Cast` 借用了它，而 `Cast` 要的是"是不是用户明确写了 `any`"。

现在只放行 `Ty::Dynamic`：`as any` 仍是 no-op，`as Point` 真的验 `type_id`。

顺带补一条专门错误：目标是 trait 名时，`IsType` 拿到的 `type_id` 会是 0
（trait 不在 `Unit.types` 里），恒假。所以编译期直接拒绝：

```
`as` 不能用于 trait `Shape`：trait 在运行期没有身份。要收 trait 对象用形参标注 `impl Shape`
```

## 6. 决定五：`rua check` 也跑一遍 emit

`check` 原来只做 `load_module_graph_with`（语法 + 语义）。`as` 目标未定义、
嵌套匿名函数这类错误在 emit 阶段才出现，于是 `check` 通过、`run` 报错——
两边语义不一致的裂缝。

现在语义通过后再 `build()` 一次（只编译不执行），成功才打印"检查通过"。
代价是 `check` 会多解析一遍模块图，开发期命令可以接受。

## 7. 已知偏差

1. **未知方法仍然静默放行**：`p.summ()`（拼错）在 `method_sig` 落空后落到
   `Dynamic`，不报错。不敢报的理由是跨模块：`use geo::Point; p.sum()` 里
   `Point` 的 impl 在 `geo` 模块，本模块的 `symbols.impls` 查不到，报了就是假报。
   要好需要一张"全程序类型 → 方法名"的表，那是模块图层的活。
2. **跨模块的实参类型检查**同上：`method_sig` 只看本模块 impls 与 trait 声明。
3. **trait 对象作为返回值**（`fn f() -> impl Shape`）没有专门处理，走 `Ty::Named`。
4. **`impl` 的关联函数**（没有 `self`）能声明，但 `Type::func()` 形式的调用只验证过
   `Sq::area(x)` 这一种写法。

## 8. 测试清单

`crates/rua/tests/e2e.rs`（+8，107 → 115）：

- `as_rejects_wrong_struct_and_panics` —— 回归 §5：`Plane as Point` 必须 panic
- `as_trait_is_rejected_at_compile_time` —— `s as Shape` 编译期拒绝
- `impl_return_type_mismatch_is_rejected`
- `impl_param_type_mismatch_is_rejected`
- `impl_can_widen_its_signature_to_any` —— `-> any` 放行
- `trait_object_method_returns_declared_type` —— `s.area()` 推出 `string`，
  赋给 `int` 返回值报错
- `trait_method_arg_type_is_checked` —— `a.add("x")` 报错
- `inherent_method_arg_type_is_checked` —— 固有方法同样检查
