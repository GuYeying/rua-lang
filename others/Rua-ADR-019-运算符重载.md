# ADR-019：运算符重载

- 状态：已采纳（2026-12）
- 依赖：ADR-016（trait 契约）、ADR-018（`has`）

## 1. 背景：能写、能校验、不生效

`impl Add for Vec2` 从 ADR-016 起就能写，`check_one_impl` 还会校验 `add` 的
参数类型和返回类型。但 emit 里 `Binary` 分支是：

```rust
let o = bin_op(*op);
self.emit(Instr::three(o, dst, l, r), e.span);
```

`+` 永远编译成 `Op::Add`，VM 的 `bin_op` 只认 `Int` / `Float` / `Str`，遇到
`Object` 直接 `TypeMismatch`。所以 trait 声明是一份"许愿"，没有任何代码会读它。

## 2. 决定：emit 层静态特化

`a + b` 在编译期就能判断要不要走重载：

1. 左操作数的静态类型是 `Ty::Named(X)`；
2. 本模块函数表里有 `X::add`（即 `impl Add for X` 的方法）。

两条都成立就发 `Call X::add`，否则退回 `Op::Add`。

这和 ADR-009 的 Display 特化是同一个形状：`print(p)` 静态类型有 `fmt` 就调
`fmt`，否则走内建渲染。**零新指令，VM 不知道有重载这回事**。

## 3. 调用窗口

`add(self, other)` 的 `self` 占第一个实参位，所以窗口是：

```
dst     返回值
dst+1   self
dst+2   other
```

`method_call` 用的是同一套约定（接收者在 `dst+1`）。两处都要处理同一个坑：

- 求 `lhs` 的临时槽可能落在 `dst+1`；
- 求 `rhs` 时水位已经越过 `dst+2`。

处理：先把 `lhs` 搬到 `dst+1`，`free_to(dst + 2)` 压水位，再补一次
`if self.next < dst + 2 { self.next = dst + 2 }` —— `free_to` 只能降不能升，
而 `lhs` 是纯变量时水位可能还没到 `dst+2`。

## 4. 链式：类型从槽上取

`a + b + b` 解析成 `(a + b) + b`。外层左操作数是 `Binary`，`static_ty_of`
不认它（只认单段变量名、struct 字面量、数字字面量）。

做法是求值之后再判：`expr_tys.get(&l)` 优先，落空才用 `static_ty_of`。
内层特化成功时把结果类型写回 `expr_tys[dst]`，外层就能接上。

## 5. `+=` 也走同一条路

`v += w` 在 `ExprKind::Assign` 里原本是"读改写同一槽 + `assign_op`"。同样要特化，
否则 `impl Add` 的对象用内建 `Op::Add` 一样崩。

`assign_op` 只返回 `Op`，所以新增 `assign_binop`（`AssignOp` → `BinOp`）给
`op_impl_index` 用。

**顺序很关键**：必须先 `Move dst+1, slot` 再求 `value`。反过来写会得到
`v + v` —— `value` 从 `dst+1` 起分配，把刚放好的 `self` 覆盖掉。（第一版就是这么错的，
`a += b` 输出 `{x: 2, y: 4}`。）

## 6. 判据只看左边

`v + 1` 里 `1` 的类型不参与判断：`impl Add for Vec2` 说明 `Vec2 + ?` 走 `add`，
右边交给 `add` 的形参。半强类型不在这里兜底 —— 想限制就在 `add` 的形参上标类型，
运行期传错由方法体自己炸。

反过来 `1 + v` 不会走重载（左边是 `int`），这是有意的：`impl Add for i32` 这种
孤儿实现不该被支持。

## 7. 已知偏差

1. **同名类型按末段比**。找方法用的键是模块内的 `Type::method`，两个模块各有一个
   `Vec2` 时会命中模块名最小的那个 `add`。和 ADR-018 比 trait 名是同一个口径
   （"trait 名、类型名都只认最后一段"）。
2. **比较运算符没有重载**。`==` / `<` 走 `comparable` + `Op::Eq` / `Op::Lt`，
   `builtin_trait` 里也没有 `Eq` / `Ord`。要做需要先定"相等"对 struct 意味着什么。
3. **不返回自身也能编过**。`fn add(self, other: Vec2) -> int` 是合法的 `impl`，
   `a + b` 的结果静态类型会被推成 `Vec2`（analysis 只看"有 impl"），后续取字段就错位。
   返回类型写对是使用者的责任，工具链不拦。
4. **一元 `-` 没有特化**。`Neg` 在 `builtin_trait` 里有，但 `Unary` 的 emit 还是
   硬编码 `Op::Neg`。

## 8. 跨模块

`impl` 写在哪个模块都算数 —— 这一条是必须的，否则 trait 就只是同文件内的语法糖。

两处查找因此都不能只看本模块：

- **emit**：`index.methods` 只装本模块的 `Type::method`，未命中再扫全图的
  `by_module`（键同样是 `Type::method`）。本模块优先，其余按模块名取最小。
- **analysis**：`self.owner.symbols.impls` 只有本模块，改用 `self.owner.impls` ——
  全图的 `(trait, target)` 对，`impl_bound` 用的就是它。签名早就由
  `check_one_impl` 按 trait 契约比过了，这里只认名字对。

## 9. 测试

`crates/rua/tests/e2e.rs`（+6，125 → 131）：

- `op_overload_add_uses_impl`
- `op_overload_mul_with_scalar`
- `op_overload_chains` —— `(a + b) + b`
- `op_overload_add_assign` —— `a += b`
- `builtin_arithmetic_still_works` —— `1 + 2 * 3` 不被波及
- `op_overload_across_modules` —— `impl` 在 `geo`，`+` 在 `main`
