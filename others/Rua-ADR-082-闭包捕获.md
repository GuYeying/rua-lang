# ADR-082 闭包捕获（按值快照）

- 状态：已接受（**部分推翻 ADR-008 §3 的"限制"、ADR-002 第 9 节的一行**）
- 日期：2026-12-07
- 相关：ADR-008（匿名函数）、ADR-002（地基 §9）、ADR-030（推导与 `any` 的空性）、ADR-046（JIT 支持面）

## 1. 背景

ADR-008 当时的结论是"看不见外层局部变量"，理由是"捕获会引入环境装箱和 GC 负担"，
要带状态就用 `fn call(self)` 的可调用对象。这条在**写真实脚本**时反复被撞到：

```rua
let total = #{ "a": 3.0, "b": 1.0 };
let keys = ["a", "b"];
keys.sort(|x, y| {
    let l = total.get(x as string, 0.0);   // ❌ 未知的名字 `total`
    ...
});
```

比较器必须看外面那张表，而 `sort` 只接受"一个函数值"。绕法只有三种，都不体面：

1. 把表塞进模块级——但顶层只有 `fn`，没有 `let`；
2. 把比较器写成 `fn cmp(a: any, b: any)` 再用别的手段拿到表——同样要全局；
3. 自己写一遍插入排序，把表留在作用域里——等于绕开整个数组方法面。

`sort_by_key` 那类需求（`xs.sort_by(|x| weights[x])`）根本没法用"比较器 + 全局"表达。
所以捕获不是"锦上添花"，而是**把 `map` / `filter` / `sort_by` 从玩具变成能用的唯一办法**。

## 2. 决策：按值快照，不做环境提升

```rua
let base = 10;
let f = |x: int| -> int { x + base };
base = 99;
f(1)                    // 11
```

**建闭包那一刻把值拷进闭包**，之后两边互不影响。

为什么不是"按引用捕获"（共享一个堆上的格子）？

- 共享格要求**逃逸分析 + 堆提升**：被捕获的局部变量要么从帧槽搬进堆，要么整个帧都得
  活得比函数调用还长。这是一整套生命周期分析，代价远大于收益 —— 脚本里的闭包绝大多数
  只活几毫秒（一次 `map`、一次 `sort`）。
- 按值快照**没有新概念**：捕获槽就是普通局部槽，帧布局、GC、`memcpy` 全都照旧，
  ADR-002 §9 那句"帧可整体 memcpy"依然成立。
- 真要共享可变状态，语言里已经有正确的工具：`fn call(self)` 的可调用对象 ——
  状态是对象的字段，谁拿着对象谁看见改动。这两者分工清楚，不互相冒充。

"按值"指的是**值本身**：`int` / `float` / `bool` / `string` 拷一份；`array` / `dict` /
对象拷的是**句柄**，所以改内容两边都看得见。这是 Rust 和大多数脚本语言的一致语义
（"值"里本来就装着引用）。

### 2.1 硬规矩

1. **不能给捕获的变量赋值**（`|| { n = n + 1; n }` 编译报错）。
   按快照语义，赋值只改闭包自己那份，外层毫无变化。这种"写了但什么都没发生"是
   最难查的一类静默行为，必须在编译期拒。要可变副本就在函数体里 `let n = n;` 显式拷。
2. **`self` 也捕获**：方法里的 `|x| self.total + x` 捕的是 `self` 这个句柄，
   对象本身仍是共享的（和上面"容器拷句柄"同一条）。
3. **只做一层**：嵌套匿名函数仍然编译报错，所以不存在"传递捕获"。
4. **只捕存在的名字**：捕获集合在**建闭包这个位置**按词法作用域算 —— 后面才 `let`
   的名字不算捕获，直接"未知的名字"。

## 3. 实现

### 3.1 表示

新增 `Value::Closure(GcRef)`（tag 12，ctypes 删除后空出来的号，**放在枚举末尾**：
前面每个 tag 都写进了 JIT / AOT 的机器码）。它指向 arena 里的

```rust
struct Closure { func: u32, ups: Vec<Value> }
```

**类型面上它是函数**：`Kind::Closure` 是新分类（`is_heap` 认它，GC 要扫），但
`Vm::is_of_type` 里先把它折算成 `function` —— `f as function`、`function` 形参、
`print` 的 `<fn#i>` 都不必知道"闭包"这个词。

### 3.2 调用约定：捕获槽就是参数之后的几格

被调函数（那个隐藏具名函数）的帧布局：

```
[0..p)      参数（self 也算）
[p..p+n)    捕获槽   ← 编译期按同一张表排好
[p+n..)     函数体自己的临时槽
```

调用方（`op_call_dyn` / `run_nested`）拿到的 `ups` 按顺序铺进 `p..p+n`，剩下的格子清
`None`。**两边都不带名字，只靠顺序**，所以 emit 里"排捕获槽"和"建闭包铺窗口"必须用
同一个列表 —— 同一个 `captures_of` 结果，排过序（只为让 `disasm` 可复现）。

不需要 upvalue 指令、不需要 `GetUp`、不需要"当前闭包环境"寄存器：捕获槽就是普通帧槽，
JIT / AOT 读它们的方式和读任何局部变量一模一样。

### 3.3 指令

`Op::Closure`（0x52）从 ADR-008 起就留着没生成过，现在启用：

```
Closure  a=dst  b=捕获窗口起点  c=个数  aux=常量池下标（Const::Func，已回填真下标）
```

- `c == 0`：不建堆对象，直接给 `Value::Func` —— 绝大多数匿名函数（`arr.map(|x| x + 1)`）
  不该为一层空环境白分配一次。
- `c > 0`：把 `b..b+c` 一次拷进 `Closure::ups`。窗口可以就是 `dst`。

配套改了三处：`liveness::access`（以前把它和 `Nop` 归一组，理由是"不生成"；现在它读
`b..b+c`、写 `a`，漏了这个 `await` 前后的闭包会在恢复时变成一堆 `None`）、
`disasm`（打 `r3 #1 捕获 r4..4`）、`codegen::supported`（**不加**：带闭包创建的函数
整块退回解释器，宁可慢也不让机器码猜）。

### 3.4 收集捕获谁：过近似

`capture_names` 走一遍函数体，收**所有出现过的单段名字**（含被调位置的路径、含
`self`），再筛掉自己的参数和"在本函数里找不到的"（模块级函数、`use` 进来的名字）。

过近似的代价不对称：

- 多收一个 → 多一条 `Move`、环境里多一格没人读的值，**语义不变**（函数体里
  `let x = ...` 会开新作用域遮蔽同名的捕获槽）；
- 漏收 → 内层 `lookup` 失败，报"未知的名字"把**合法代码**挡住。

所以宁可多收。这个方向也解释了为什么不做"精确的自由变量分析"：省下的是几条 `Move`，
换来的是一个必须与 emit 的绑定规则逐条对齐的、容易漏的遍历器。

### 3.5 `self` 的类型

`self` 的静态类型原来是从 `fn_name`（`P::double`）切出来的。闭包自己的 `fn_name` 是
`P::double::__lambda_0`，切出来叫 `P::double` —— 字段一个都找不到。改成编译期钉住的
`FnCompiler::self_ty`（`impl` 的 target，闭包继承外层那份）。

## 4. 测试

`crates/rua/tests/e2e.rs`：

- `a_closure_captures_an_enclosing_local`：能读到外层局部变量，且类型跟着走。
- `a_closure_snapshots_scalars_but_shares_containers`：标量快照、容器句柄。
- `closures_per_iteration_keep_their_own_values`：循环里每轮各捕各的（按引用会是 3 3 3）。
- `a_closure_sorts_by_an_outer_dict`：本轮的目标场景。
- `a_closure_sees_self_of_its_method`：`self` 捕获 + `map` 里用 `self.step`。
- `a_closure_is_a_function_value_everywhere`：形参、dict、数组、`as function`。
- `a_closure_survives_gc`：捕获值挂在闭包上，扫两轮之后还在。
- `assigning_to_a_captured_variable_is_rejected`：`=` 与 `+=` 都拒。
- `a_closure_can_shadow_a_captured_name`：函数体里 `let` 同名变量遮蔽捕获槽。
- `jit_calls_a_closure_the_same_way`（`feature = "jit"`）：闭包当参数传进一个**被编成
  机器码**的函数，走 `h_call_dyn` → `op_call_dyn` 的接缝，两种执行方式输出一致。

## 5. 边界（明确不做）

- **共享可变捕获**（`n = n + 1` 改外层）：不做，见 §2。
- **按引用/按生命周期捕获**：不做，见 §2。
- **嵌套匿名函数**：仍报错，所以没有传递捕获。
- **闭包跨线程**：`wire` 里直接报"它捕获的环境挂在这个 Vm 的堆上" —— 环境是这一步
  才有的东西，跨线程要先把 `Value` 序列化，而 `FnRef` 本身就没有跨线程形态。
