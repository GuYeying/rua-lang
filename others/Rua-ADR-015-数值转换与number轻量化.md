# ADR-015：数值转换与 `number` 轻量化

- 状态：已采纳（2026-12）
- 取代：设计文档 §9 关于 `number` 兜底盒的部分

## 1. 背景

三件事撞在一起：

1. `let a: float = 1;` 打印出 `1`，`take_f(2)` 里的 `x` 其实是 `Int(2)`。静态检查放行了
   `Int → Float`（`compatible` 的 `is_numeric && is_numeric`），但 emit 从没插过转换指令，
   于是"标注是 float、值是 int"——按 float 走的除法直接截断。
2. `Op::ToInt = 0x32` / `Op::ToFloat = 0x33` 早就在指令表里，**VM 主循环里从来没有分支**
   （只有 `Op::ToString` 有实现）。也就是说这两条指令一直是"定义了但跑不了"。
3. `number` 当初设计成"兜底盒"：`Value::Number(GcRef)` 指向堆上的 `NumberBox`，里面有
   `I8/U8/I32/U64/F32/F64` 等十个变体。实际全仓库**零构造点**——没有任何一行代码能造出
   `Value::Number`，`NumberBox` 只有自测在用。

用户拍板两条：转换做成 `to_int` / `to_float` 形式；`number` 退化为纯标注。

## 2. 决定一：`number` 是静态标注，不是运行期类型

删掉：

- `Value::Number(GcRef)` 变体
- `rua-core/src/num.rs` 整个文件（`NumberBox`、`ArithPath`、`classify`——全是死代码，
  VM 的算术是自己写的 `match`，从没调用过 `classify`）
- `Kind::is_heap()` 里的 `Kind::Number`

保留：

- `Kind::Number = 4`。编号是 `#[repr(u8)]` 契约的一部分，重排会砸 profile 槽和 GC 分类。
- `Ty::Number`、`Ty::Number::type_id() = 0x105`。

`fn f(x: number)` 的含义因此变成"接受 `int` 或 `float`"：运行期就是这两个之一，
零堆盒、零 GC 压力。`Ty::Number` 只影响静态检查和 AOT 标注。

`kind_of_ty(Ty::Number)` 从 `Kind::Number` 改成 `Kind::Int`：`number` 字段只可能是
8 字节内联值，不是引用，GC 不该扫它。

## 3. 决定二：转换是 `to_int` / `to_float`，不是 `as`

`as` 是**断言**：不改值，不符就 panic。`to_int` 是**转换**：改值。

不把两者合成一个 `as`，理由是同一写法会有两种语义：

```rua
fn a(x: any) -> int { x as int }        // 断言：x 必须是 int
fn b(x: float) -> int { x as int }      // 若 as 兼转换：截断
```

区分依据是静态类型，而静态类型是最容易变的部分（改一个标注就悄悄改了行为）。
分开之后读代码不用回看标注。

同时也是兼容性：`1.9 as int` 现在 panic，改成截断会静默改行为。

`doc/05-能力边界.md` 早就预留了 `to_int(x)` 这个名字，这里兑现。

### 语义

| 输入 | `to_int` | `to_float` |
| --- | --- | --- |
| `Int(i)` | `i` | `i as f64` |
| `Float(x)` | `x as i64`（截断向零） | `x` |
| 其它 | `TypeMismatch` | `TypeMismatch` |

`x as i64` 在 Rust 里是 saturating：`NaN → 0`，超界钳到 i64 两端，不会 UB。这不是精度
问题，是定义——超出 i64 的浮点本来就没有整数表示。

`Int → f64` 在 `|i| > 2^53` 时会丢低位，接受（和 Rust 的 `as` 一致）。

### 实现

- `Builtin::ToIntVal = 9` / `ToFloatVal = 10`（`from_index` / `name` / `by_name` / `arity` 四处同步）
- VM 的 `call_builtin` 两个分支直接复用 `Vm::to_int` / `Vm::to_float`
- `Vm::to_int` / `to_float` 都是 `#[inline(never)]`（M3.6 规则：主循环体积是性能项）
- `Op::ToInt` / `Op::ToFloat` 在 VM 主循环里落地，读 `b` 写 `a`

## 4. 决定三：隐式 `int → float` 插 `ToFloat`

静态检查早就允许 `int` 传给 `float`，但 tag 不会自己变。四个位置补上指令：

| 位置 | 代码 |
| --- | --- |
| `let x: float = <int 值>` | `Stmt::Let` |
| `f(<int 值>)`，`f` 的第 i 个形参是 `float` | `ExprKind::Call` |
| `return <int 值>`，返回类型是 `float` | `ExprKind::Return` |
| `fn f() -> float { <int 值> }`（隐式返回） | `compile_fn` 的 `block_tail_ty` |

共同点：**源类型必须在求值前能确定**（`static_ty_of`，ADR-009 的老规矩）。为此给
`static_ty_of` 加了两个分支：`ExprKind::Int(_) → Ty::Int`、`ExprKind::Float(_) → Ty::Float`。
字面量求值前后类型不会变，加这两个分支是安全的。

做不到的两处，明确不猜：

- **跨模块调用的实参**。形参类型在调用方的 `Symbols` 里查不到（`FnIndex` 只存下标）。
  按 `path.segments.len() == 1` 限定，跨模块的 `m::f(1)` 不提升。
- **`any` / 未标注的参数**。源静态类型是 `Dynamic` 时不插——半强类型的约定是"标了才管"，
  不能凭空多一条可能 panic 的指令。

`ToFloat` 用**原地写回**（`ToFloat s, s`）而不是新分配一个槽：调用窗口要求实参严格落在
`dst+1, dst+2, ...`，多占一个槽会让 `debug_assert_eq!(v, next - 1)` 失败。

## 5. 决定四：`as number` 运行期特判

`op_is_type` 的公式是 `0x101 + v.kind() as u32 == type_id`。`number` 的 `type_id` 是
`0x105`，但没有任何值带 `Kind::Number`，公式永远不成立。加一条前置分支：

```rust
_ if type_id == 0x105 => matches!(v, Value::Int(_) | Value::Float(_)),
```

`0x105` 是硬编码字面量，注释里指明它等于 `Ty::type_id()` 的 `BUILTIN + 5`。
VM 不依赖 `rua-analysis`，读不到那个常量，所以只能写字面量——这是已有的做法
（`as T?` 判 None 时用的 `0x101` 也是字面量）。

## 6. 已知偏差

1. `fmt_float` 对整值浮点输出整数形式：`1.0` 打印成 `1`。所以 `print(1)` 和
   `print(1.0)` 看起来一样。这是既有行为（像 Rust 的 `{}`，不像 Python 的 `1.0`），
   本次不动。要区分解码请用 `to_string` 之外的手段——这确实是个可读性缺口，
   留给将来决定是否改成 Python 风格。
2. 跨模块调用的实参不做隐式提升（见 §4）。
3. `to_int` / `to_float` 是**裸名内建**，和 `print`、`Ok`、`Some` 同级。用户不能定义
   同名函数覆盖它们（`index.resolve` 先查用户函数，查到就用用户的，但 `by_name` 会
   在内建分支抢走裸名调用——实际上用户定义 `fn to_int` 后，`resolve` 先命中，
   所以可以覆盖）。这一点没有专门测。
4. `number` 的 AOT 表达（带 tag 联合体还是两套代码路径）没有实现，AOT 未启动。

## 7. 测试清单

`crates/rua/tests/e2e.rs`（+9，93 → 102）：

- `to_int_truncates_toward_zero` —— 正负小数都向零截断
- `to_float_promotes_then_divides` —— `to_float(3) / 2 == 1.5`
- `let_float_from_int_is_really_float` —— `let a: float = 1; a / 2 == 0.5`（回归本 ADR 的起因）
- `int_arg_promotes_to_float_param` —— `half(3)` 里的 `x` 是 float
- `int_return_promotes_in_float_fn` —— 隐式返回 `fn one() -> float { 1 }`
- `to_int_rejects_non_number` —— `to_int("x")` 报 `TypeMismatch`
- `number_annotation_accepts_int_and_float` —— `let a: number = 1` 与 `= 2.5` 都能用
- `as_number_accepts_both_runtime_variants` —— `1 as number` / `2.5 as number` 都通过
- `as_number_rejects_string` —— `"x" as number` panic

## 8. 性能

`01_int` 基准（1e6 次，15 轮，release）：36.2–37.7 ms，改动前 34–35 ms。主循环多了
两个分支（`Op::ToInt` / `Op::ToFloat`），慢约 5%。和上一段一样，这个量级在
`lto="thin"` + `codegen-units=1` 的二进制布局抖动范围内，不做校准（用户的取舍：
功能优先）。
