# ADR-030 推导是暂定，标注才是契约；`any` 是非空任意值

- 状态：已采纳（已实施）
- 日期：2026-12-05
- 影响面：`rua-analysis`、文档、测试

## 1. 背景

两个问题在同一处交汇：**`let` 推出来的类型被当成了契约**，以及 **`any` 的空性是自相矛盾的**。

### 1.1 推导被当契约

`doc/02` 写着"半强类型：标注了管，不标注也有类型"，设计文档 §3.1 第 3 条更明确：
"只有标注过的变量才验赋值，未标注不参与强检查"。实现里也确实有 `annotated` 这个参数：

```rust
fn define(&mut self, name: String, ty: TyRef, annotated: bool, span: Span) {
    let _ = (annotated, span);        // ← 丢掉了
    ...
}
```

`annotated` 没被保存，赋值检查只能退回一个近似判据：

```rust
if !declared.is_dynamic() {           // "类型不是 any" ≈ "标注过"
    self.check_value(&v, &declared, value.span, "赋值");
}
```

于是 `let x = "s"` 推出 `string`，非 `Dynamic`，就被当成标注过：

```rua
let x = "s";
x = 1;        // 赋值类型不匹配：期望 string，实际 int
x = None;     // 赋值类型不匹配：期望 string，实际 None
```

脚本作者想写个多态变量就得跟检查器博弈，这在脚本语言里是不能接受的；但反过来
"未标注一律 `any`"又会让推导白做 —— `let p = Point { x: 1 }; p.x` 都不查了，
Rua 的静态检查只剩标注处，等于退化成纯动态。

关键认识：**冲突不在"要不要推导"，而在"推导结果算不算契约"**。Rust 的 `let` 之所以
不难受，是因为 Rust 程序员接受静态类型；脚本作者不接受。把推导降级为"暂定"，
两边都能留。

### 1.2 `any` 的空性

`Ty::Dynamic` 配一个 `nullable` 标记，但两处用法互相打脸：

| 写法 | 行为 | 读作 |
| --- | --- | --- |
| `fn f() -> any { return None; }` | 通过 | `any` 含 `None` |
| `fn f() -> any { let v = n()?; }` | 报错 | `any` 不含 `None` |
| `let x: any = 1; x = None;` | 通过 | `any` 含 `None` |
| `take_none(x: int?)` 传 `any` | 放行 | — |

根因是 `check_value` 里两处放行：`want == Dynamic` 无条件 `return`，以及
`if want.nullable || got.nullable { return; }` —— 后者让"任何可空值"都能塞进非空位置。
`?` 只看 `nullable`，于是同一个 `any` 在 `?` 那里是"非空"、在赋值那里是"含 None"。

## 2. 决策

### 2.1 四条档次

| 写法 | 类型的含义 | 检查强度 |
| --- | --- | --- |
| `T`（`int` / `Point` …） | 具体类型，非空 | 强：类型 + 空性都验 |
| `T?` / `any?` | 具体类型或 `any`，可空 | 强：类型 + 空性都验 |
| `any` | 任意**非空**值 | 强到空性：给 `None` 就报错 |
| 不写 | "我什么都没说"（`Dynamic` + `nullable`） | 最松：不参与强检查，`?` 也可用 |

一句话：**越写越严，越不写越松。**

### 2.2 `let` 的推导是暂定类型

- 未标注的 `let` 仍按初值推类型，并用它做**读**的检查（`p.x`、`take(c)` 都能报）。
- **赋值是拓宽点**：未标注变量被赋了不匹配的值，不报错，而是把变量类型放宽。
  - 同类型 → 不变（任一方可空则沾上可空）
  - 一方是 `None` → 另一边加 `?`（`string` + `None` → `string?`）
  - 跨类型 → `any?`（`string` + `int` → `any?`）
- 标注过的变量赋值照样严格报错。

为什么放宽成 `any?` 而不是 `any`：`any` 是非空的，给它是自相矛盾 —— 一个脚本里最松的
变量反而写不了 `x?`。`any?` 才能继续用 `?`。

### 2.3 空性只有一条规则

`None`（以及任何可空值）只能进可空位置。这一条**对所有期望类型生效，包括 `any`**。
可空位置不再豁免类型检查 —— `int?` 依旧不收 `string`。

## 3. 理由

1. **把已经写下的设计补齐，而不是新增概念。** 设计文档 §3.1 第 3 条就是这个意思，
   `annotated` 参数也一直在，只是没保存。补上之后"标了才管"在全语言一致：参数、返回、
   变量同一套。
2. **赋值只让检查变弱，永不新增报错。** 所以脚本作者不会被"放宽"打断，只会在真正
   写了标注的地方被拦 —— 那正是他自己要的契约。
3. **`any` 必须是"非空"才有意义。** 它一旦含 `None`，`any?` 就是纯装饰，`?` 的后缀规则
   在 `any` 这一档失效，`int`/`int?` 的二分破例；而且 AOT 那条线（ADR-028 的动机之一）
   靠 `nullable` 决定要不要插判空，`any` 含 `None` 就把这块信息丢了。
4. **第三档（不写）保住脚本体验。** 未标注是 `Dynamic + nullable`，什么都不查，
   `?` 也能用 —— 不写标注的人得到 Python 式的自由。

## 4. 实现要点

- `TyRef::unannotated()`：`Dynamic` + `nullable`，代表"未标注"。
- `Infer::resolve_opt(None)` 返回它（原来返回 `TyRef::new(Dynamic)`，即非空）。
- `FnScope.scopes` 从 `HashMap<String, TyRef>` 改成 `HashMap<String, (TyRef, bool)>`，
  `define` 终于保存了 `annotated`；新增 `is_annotated` / `widen_local`。
- `join_ty(a, b)`：上面 2.2 的三条规则，纯函数。
- 赋值分支：`is_annotated(name)` 为真走 `check_value`，为假走 `widen_local`。
- `check_value`：
  - 容器递归之后加空性守卫：`!want.nullable && got.may_be_none()` → 报错；
  - 紧接着 `if got.ty == Ty::None { return; }`（此时 `want` 必可空，`None` 合法）；
  - 删掉旧的 `if want.nullable || got.nullable { return; }`。
- 未标注函数的 `?` 自动可用：`ret_try_ok` 看 `nullable`，未标注现在是可空的。
- 标注分支补 `record_local(.., true, ..)`，`LocalTy.annotated` 不再恒为 `false`
  （AOT 纯度报告要区分"用户放弃"和"编译器没推出来"）。

## 5. 验证

- `cargo test -q --workspace`：**381** 全过（ADR-029 后是 370）。
- 新用例（e2e）：`unannotated_var_accepts_a_different_type`、
  `unannotated_var_accepts_none`、`widening_to_nullable_keeps_try_usable`、
  `widening_drops_further_static_checks`、`annotated_var_still_rejects_other_types`、
  `inference_still_reports_at_first_use`、`any_rejects_none_return`、
  `any_nullable_accepts_none_return`、`none_into_non_nullable_param_is_rejected`、
  `annotated_any_cannot_take_none`、`unannotated_function_may_use_try`。
- 手工：`fn f() -> any { return None; }` 报"期望 动态（非空），实际可能为 None"；
  `fn f() -> any? { return None; }` 通过；`take(None)` 报参数不匹配；
  `let x: any = 1; x = None;` 报赋值不匹配；`let x = "s"; x = 1; x = None;` 全通过。
- 全部 `examples/*.rua` 通过，`doc/examples/all.rua` 输出不变。
- 两处既有测试按新语义改了返回标注（`-> any` → `-> any?`）：
  `as_nullable_passes_none`、`none_merges_into_nullable` —— 它们本来就是"`any` 装 None"
  的写法，正是这次要收掉的。

## 6. 影响与遗留

- `doc/02` §2 补了推导/赋值两段，类型表拆出 `any` / `any?` 两行，§12 补了三种 `any` 档位表。
- `doc/05` 的 `let` 行注明"暂定"。
- 遗留：`TyRef::from_opt` 仍返回非空 `Dynamic`（函数签名形状那条路径），它与
  `resolve_opt` 的口径要不要统一，等有具体用例再定。
- 遗留：`widen_local` 是顺序敏感的（按源码顺序拓宽），不支持"先赋 `int` 后读回 `string`"的
  流程分析；这是半强类型能接受的上限。

## 7. 补记：`match` 对 `T?` 的收窄与分支合并（ADR-079 同期）

写"解析 + 提前返回"时撞到两处，都是本节规则漏掉的一半：

1. **`None` 臂之后的绑定臂没收窄**。`match string::parse_int(s) { None => return Err(..), v => Ok(v) }`
   里 `v` 仍按 `int?` 绑，于是 `Ok(v)` 报"载荷类型可能为 None"，唯一的出路是写
   `v as int`。已改成：`None` 臂**之后**的绑定臂按非空类型绑。顺序是有意的 ——
   `match q { v => .., None => .. }` 的第一个 `v` 拿到的可能还是 `None`，收窄就是撒谎。
2. **分支合并只合并 `Ty`，把可空性丢了**。`match q { None => None, v => .. }` 直接报
   "分支类型不一致：None / string"——"把缺失原样传出去"这种最常见的写法反而写不出来。
   现在按 `(类型, 有没有哪支给了 None)` 合并：`None` 与具体类型合并 = 那个类型 + 可空，
   `never`（`return` / `break` / `panic`）不参与合并。

这条不影响运行期：收窄是静态信息，值还是那个值。
测试：`match_narrows_the_arm_after_none`、`a_none_arm_merges_into_an_optional_type`。
