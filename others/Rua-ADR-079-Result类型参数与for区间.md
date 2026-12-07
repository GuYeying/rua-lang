# ADR-079：`Result<T, E>` 与 `for` 区间 —— 两处"静态信息缺一块"的补法

状态：**已落地**（2026-12）
前序：ADR-007（错误处理）、ADR-026（类型参数拒绝）、ADR-028（enum）、ADR-036（`for` 动态派发）、ADR-052（泛型处理原则）

> 修订（同日）：第一版做的是**单参数** `Result<T>`（只有 `Ok` 侧有类型），
> 被用户指出"理论上是两个类型"。判断成立：`Err` 侧要不要类型化不是"收益问题"，
> 而是**对称性问题** —— `Ok` 能标、`Err` 不能标，等于告诉使用者"错误只有一半能
> 说清"。改成 `Result<T, E>`，`E` 可省略（= `any`）。下面 §1 是改后的版本，
> §1.5 记着被推翻的那一版。

---

## 1. `Result<T, E>`：两个载荷各自的类型

### 问题

`std/result.rua` 里 `Result` 是普通 enum：`pub enum Result { Ok(any), Err(any) }`。
两个载荷静态都是 `any`，于是"往外送一个带类型的结果"这件事在静态层断了：

```rua
fn half(a: int) -> Result {
    if a % 2 == 0 { Ok(a / 2) } else { Err("odd") }
}

fn main() -> int {
    let r = half(2);
    match r { Ok(v) => v + 1, Err(_) => 0 }    // v 是 any
}
```

上面的写法报 `函数返回值类型未知：这里推不出类型，要传进 int 得写 as int 断言`。
先试过的折中 —— `let r: Result = Ok(3)` 加标注 —— **不成立**：标注只约束"整值是
`Result`"，`Ok` 的载荷是 `any`，`v + 1` 照样推不出来。注解改不了载荷。

### 选项

| | 做法 | 判定 |
| --- | --- | --- |
| A | `Result<T, E>`，`E` 可省略 | **选这个** |
| B | `Result<T>` 单参数，只管 `Ok` | 被推翻（见 §1.5） |
| C | 不动，让用户 `as int` | 否（这就是要修的那件事） |
| D | 引入真泛型 | 否（ADR-052：泛型不做） |

A 的理由：`dict<K, V>` 已经证明了"两个参数"不是泛型的门槛，只是两个静态事实。
载荷恰好两个（`Ok` / `Err`），就该有地方各写一个 —— 只标一半是不对称的，
而"`E` 未知"这件事本身用 `any`（省略参数）表达就够了。

`E` 省略的语法：`Result<int>` == `Result<int, any>`。理由是多数函数的错误就是
"什么都往上报"（`Err("boom")`、`Err(#{code: 404})` 混着传），强制写
`Result<int, any>` 只是噪音；真要精确就写两个参数。

### 实现要点

`<T, E>` 是纯静态标注，和 `array<T>` / `dict<K, V>` 同一条口径（ADR-013）：

- `Ty::ResultOf(Box<Ty>, Box<Ty>)` 新变体；`display()` 打 `Result<int, string>`，
  `E` 未知时省略成 `Result<int>`，两侧都未知打 `Result`。
- `check_type_ref`：`Result` 接 **1 或 2** 个参数，逐个递归验。第三个参数报
  `` `Result` 最多两个类型参数，这里写了 3 个 ``。
- 构造点：`Ok(v)` 推 `ResultOf(v 的类型, 动态)`；`Err(e)` 推
  `ResultOf(动态, e 的类型)`。因此**不标注也能用**：`let r = Ok(3)` 的静态类型
  就是 `Result<int, 动态>`。
- 模式绑定：`Ok(v)` 的 `v` 按 `T` 绑，`Err(e)` 的 `e` 按 `E` 绑 —— 两侧都不用 `as`。
- 穷尽性检查把 `ResultOf` 认成 `Result` 那个 enum（变体集合照旧 `Ok` / `Err`，
  载荷参数不影响穷尽性）；方法查找同理，`Display` 的 `fmt` 挂在 enum 上。
- `emit_check` 遇到 `ResultOf` 直接跳过：运行期只有 `$tag`，查不出载荷是什么，
  发一条 `CheckType` 只会拿 `type_id() = 0` 去比。

### 兼容规则

- `ResultOf(a, b)` 与 `ResultOf(c, d)`：两侧都按协变比（`Result` 只读，写不进去）。
- `ResultOf(..)` 与裸 `Result`（`Named("Result")`）：**双向放行**。
  `fn f() -> Result` 的返回值能装进 `Result<int, string>` 变量（那边可能真是任何
  载荷，只能信调用方）；`Err("x")` 也能装进 `Result<int, string>`（`Ok` 侧未知）。

### 代价与推翻条件

- 标注不查运行期载荷：`fn f() -> Result<int, string>` 里 `return Err(1)` 现在会
  报（`E` 是 string），但跨过一道 `any` 边界之后就查不到了。和 `array<int>` 一样，
  它是标注不是不变式。
- `E` 没有层级：`Err(#{kind: "io"})` 与 `Err("io")` 是两种互不相关的 `E`，
  想统一只能都写 `any`，或自己定一个错误 struct。
- **推翻条件**：如果以后 `?` 要按错误类型传播（Rust 的 `From`），`E` 就要参与
  隐式转换规则，届时"省略 `E` = `any`"这条会变成逃逸口，需要重新规定。

### 1.5 被推翻的第一版：单参数 `Result<T>`

第一版只参数化 `Ok` 侧，`Err` 保持 `any`，理由是"错误载荷形状是约定
（`Err("boom")` / `Err(#{code: 404})` 都合法），收窄没有收益"。代价是：

- `match` 的 `Err(e)` 里 `e` 还是 `any`，想调方法要 `as` —— 同一个 `match` 里
  两个分支一个带类型一个不带，读起来莫名其妙。
- `fn f() -> Result<int>` 写不了"我只会 `Err(string)`"这个事实。

用户一句"理论上是两个数值类型吧"点破了：`Ok` 的能量在 `Err` 侧同样成立，
差别只是"要不要强迫使用者写第二个参数"，而那件事用"可省略"解决，不该用
"不支持"解决。代码随之从 `ResultOf(Box<Ty>)` 改成 `ResultOf(Box<Ty>, Box<Ty>)`。

---

## 2. `for` 区间：区间只是循环语法

### 问题

`0..n` 能解析（`ExprKind::Range`），但静态推成 `any`，emit 直接报
`` `..` 区间暂未接入指令（M3） ``。所以"把区间的元素类型给 `int`"这件事
**单独做没有意义** —— 区间根本跑不起来，给它配一个类型只是给一个不能编译的
写法做了个好看的标注。

顺带纠正一处口径：此前记录过"`for i in 0..3` 能跑但 `i` 是 `any`"，**不准确**。
实测（`rua check`）就是上面那句 emit 报错，一轮都进不去。

### 选项

| | 做法 | 判定 |
| --- | --- | --- |
| A | VM 里加 `Range` 值，`for` 走迭代器协议 | 否 |
| B | emit 里把 `for i in a..b` 编成计数循环 | **选这个** |
| C | 不做，只留 `while` | 否 |

B 的理由：区间的**唯一**用途就是 `for`。做成值（A）要顺带定义比较、相等、
`len`、`ToString`、跨线程 `Wire`、`as` 断言 —— 全是为 `let r = 0..3` 这种
没人写的代码服务的。B 是零运行期成本：起止各求值一次，循环体里只多一条比较。

### 代码形状

```text
cur = a            ; 起点只求值一次
lim = b            ; 终点只求值一次（b 里有函数调用也不会每轮重算）
top: Lt c, cur, lim       ; `a..=b` 用 Le
     JumpIfNot c -> end
     <循环体，i 是 cur 的拷贝>
     Add cur, cur, 1
     Jump -> top
end: LoadNone
```

没有新操作码：`Lt` / `Le` / `Add` / `Jump` / `JumpIfNot` 都是现成的，
AOT / JIT 不需要任何改动。

### 语义

- `a..b` 不含终点，`a..=b` 含终点。
- 起点 ≥ 终点时一轮都不进（`sum_to(-3)` → `0`），与 Rust 一致。
- `break` / `continue` 复用现成的 `LoopCtx`：`continue` 补到自增那条上。
- `0..`（没有终点）当场报错：不知道停在哪，不给静默死循环。
- 区间**当值用**仍然不支持：`let r = 0..3` 报
  `` `..` 区间只能出现在 `for` 里 ``（文案从"暂未接入指令（M3）"改过来，
  理由变了 —— 不是没实现，是刻意不给运行期表示）。
- 静态：`for i in 0..n` 的 `i` 是 `int`。这才是原来那条"区间的元素类型给 `int`"
  真正该做的事，**且必须和 emit 一起做**。

### 代价与推翻条件

- 不能 `map(0..3)`、不能把区间存进变量、不能 `a[0..2]` 切片。
- 终点只在进循环时求值一次（循环体里改 `n` 不影响当前循环）。
- **推翻条件**：如果以后要切片语法或"区间当集合"，就得回到 A 做 `Range` 值；
  届时 B 的计数循环保留作 `for` 的特化路径。

---

## 3. 测试

| 测试 | 钉住什么 |
| --- | --- |
| `e2e::result_payload_type_flows_through_match` | 无标注从 `Ok(3)` 推、两个参数都绑（`Ok(v)` 是 `int`、`Err(e)` 是 `string` 能直接调 `len`）、只写一个参数也行 |
| `e2e::result_payload_type_is_checked` | `Ok("s")` 进 `Result<int, string>` 当场报；`Err(1)` 也当场报；三参数拒 |
| `analysis::result_takes_at_most_two_type_args` | 一个参数照收、两个照收、三个报错 |
| `e2e::for_over_a_range_counts_from_start_to_end` | `0..n` / `1..=3` / 空区间 / `break` / `continue`，累加器保持 `int` |
| `e2e::a_range_as_a_value_is_still_rejected` | 区间当值用报"只能出现在 `for` 里" |

全仓 `cargo test --workspace --all-features`：**552 passed / 6 ignored**（此前 548）。

---

## 4. 被这次推翻的旧结论

- ADR-026 §3："`Result` 不接受类型参数"、"它就是普通字典" —— 前者被
  `Result<T, E>` 推翻（接一到两个），后者在 ADR-028 就已经过时（`Result` 是真的
  enum）。原文保留，作为历史。
- 本文档 §1.5：单参数 `Result<T>`（本次自推翻）。
