# ADR-048：容器进 AOT 支持面，与生成质量的四项修补

承接 ADR-047。ADR-047 打通的是"`.ruab` 进、独立 exe 出"，支持面只到标量算符文，
任何碰数组 / 对象 / 字典 / 字符串的函数整段回退解释。这一轮要解决的是**能编什么**
和**编出来快不快**这两件事。

## 1. 问题

拆成三个具体问题。

**一、支持面太窄。** 一个函数只要含一条不支持的指令就整段不编（整函数粒度，ADR-046 定的）。
实测四个容器程序里，`arr.rua` / `obj.rua` 的 `main` 全部回退——因为 `a.push(i)` 编译成
`Move, Move, CallMethodDyn`，`p.x = 5` 编译成 `GetFieldDyn / SetFieldDyn`，几条全在支持面外。

**二、编出来的码质量差。** 即使函数编了，直译式 emit 的效率也低得难看：每条 `Move`
要现算 4 个地址（栈基址 + 槽号 × 16 + 字段偏移），约 16 条 ALU 指令只为了搬一个 16 字节的
`Value`。int 循环 31.3 ms、200 万轮 ≈ 每轮 15.6 ns，而字节码只有 5 条。

**三、编译器的类型知识没被用起来。** `type_meta: Vec<SlotType>`（`slot / type_id / nullable / checked_at`）
和 `profile: Vec<ProfileSlot>` 早就躺在 `.ruab` 里，codegen 一行没读。若要真正接近静态语言，
这是唯一的路——但它是下一轮的事，本轮只做"把已有的直译做对"。

## 2. 决策

1. **容器指令一律走 helper，不在 emit 里展开语义。** 数组 / 字典 / 对象 / 字符串的增删查改、
   方法分派、`to_string`、`is_type`，全部由 `rua_h_*` 承接，emit 只负责取操作数、调、判错。
   理由：这些语义在解释器里已经有唯一实现，抄一遍到 emit 就是两份会漂移的真相。
   对照 ADR-047 的浮点快路径——那几条只有 3–5 条指令，直接展开划得来；容器不是。

2. **语义先抽成 `Vm` 的方法，解释器和 helper 共用。** 这是本轮改动量最大、收益最长远的一步。
   解释器主循环里 `Op::NewArray => {...}` 这类 20–40 行的 arm，抽成
   `Vm::op_new_array(a, b)`、`op_array_push`、`op_get_field`……主循环退化成一行调用，
   helper 也调同一批方法。**指令语义自此只有一份**。

3. **支持面按"编译器会不会生成"来定，不按指令表全铺。** 反汇编四个程序确认
   `LoadModule / LoadGlobal / StoreGlobal / LoadMember / CheckLayout / Closure / TypeOf`
   **编译器从不生成**，不必为它们写 emit。于是 `supported()` 变成
   "除这七条之外全部"。这不是偷懒：如果哪天前端开始生成它们，`can_compile` 会立刻
   把相关函数踢回解释器，不会出错。

4. **生成质量四项按"每条指令的固定开销"排序做**（§3.5），不做类型特化。

## 3. 实现要点

### 3.1 语义抽取的槽号约定（踩了两次）

`method_fast(&mut self, unit, frame_base, a, ...)` 里 `a` 必须是**绝对槽号**。
解释器里 `r!(a)` 已经是 `frame_base + a`，直接传；而 `array_method / dict_method /
builtin_type_method` 这三个内部还要再 `+ frame_base`，所以要先 `let rel = a - frame_base` 还原。

第一版没还原，`arr.rua` 报"数组方法需要 array"、`str.rua` 报"`string.len` 需要 string，拿到 int"。
更麻烦的是 e2e **没覆盖到**——`jit_matches_the_interpreter` 当时只跑标量程序。
现在那个数组里补了 4 条容器程序（数组 push / 下标读写 / len、struct 字段读写、
dict 下标读写、字符串拼接 + len + to_string），专门锁这条线。

### 3.2 helper 的签名一律"8 个 u64 进，1 个 u64 出"

Cranelift 侧只认这一种形状，避免为每个 helper 生成不同的 `Signature`。参数不足补 0。
本轮新增 23 个：`new_array / array_push / array_len / array_get / array_set /
new_dict / dict_len / dict_get / dict_set / dict_entry / new_object / init_field /
get_field / set_field / to_string / to_int / to_float / is_type / check_not_none /
concat_n / panic / call_method / try_propagate`，`HELPERS` 表从 16 项到 **39 项**。
两张表（`rua-vm/src/jit/mod.rs` 与 `rua-codegen/src/lib.rs`）必须同名同步——名字对不上
就是链接期符号缺失。

`CallMethodDyn` 是唯一带控制流的：`h_call_method` 先 `method_fast`（内建接收者，直接返值），
不中则 `resolve_method` + `call_rua_direct_or_interpret`（开一帧，能进 JIT 就进）。
`h_try_propagate` 用返回值编码三分支：`1` 抛错、`2` 已把结果写进 `jit_ret`（emit 侧立刻 ret）、
`0` 继续。

### 3.3 地址计算折进 load / store 位移（最大的一项）

原来每条 `Move`：

```
h_stack_ptr()  → 取栈头
slot*16        → 加偏移
+ FIELD        → 再加字段
load / store
```

改成维护 `sb = stack_ptr + base*16` 这个**值**（Cranelift `Variable`），槽号是编译期常量，
于是 `off!(slot, field) = slot*16 + field` 直接当 `load.i64` / `store.i64` 的常量位移。
`Move` 从 ~16 条 ALU 降到 2 条 load + 2 条 store。

配套：`sb_fresh!()` 只给会 `ensure()` 扩容的调用族（`h_call / h_call_dyn / h_call_method /
h_try_propagate`）在返回后重取一次栈头并 `def_var`；其余指令不碰 `sb`。
`put!` 也顺势从"清零 16 字节 + 写标签 + 写载荷"四条 store 变成**两条 store**——
标签本身是高位全 0 的 i64，一次 8 字节 store 连填充一起写掉。

### 3.4 变量化的两个细节

- **`sp` / `sb` 用 `Variable`，不用栈槽。** 用栈槽会形成"存了马上取"的 store-forwarding
  串行链，每轮多 1 个 store + 1 个 load 的延迟。`cnt`（steps 计数器）同理。
- **可达性预扫描。** Cranelift 不允许"在无前驱的块里 `use_var`"。不可达块（比如 `JumpIf`
  之后那段）必须用 `return_(&[one])` 收尾，不能用正常路径的 `use_var` 收尾。
  于是在 emit 循环开始前扫一遍 `BasicBlock` 前驱表。

### 3.5 四项的判定依据

按"每条指令的固定开销"排，四项都只在**指令数 ≥ 20 的块**里才有意义：

| 项 | 改动 | 影响面 |
| --- | --- | --- |
| A 浮点常量内联 | `Const::Float(v)` 直接 `f64const + put_f64!` | 每轮少 2 次 `h_const` |
| B 栈指针变量化 | `sp` 从栈槽改成 `Variable` | 每块少 2 次内存往返 |
| C 回边 GC 去重 | 回边 `Jump` 的落点或前一条已是 `GcCheck` 就跳过补检 | 每轮回边少 1 次 helper |
| D 地址折位移 | `sb = stack_ptr + base*16`，槽号进位移 | 每条指令少 ~14 条 ALU |

## 4. 验收

### 4.1 正确性

258（默认）/ 260（`jit`）/ 262（`jit,jit-hooks`）/ 2 条 AOT e2e 全绿。
四个数值基准的结果逐一对公式核过：`1999999000000`、`256356.52001409978`、`121393`、`19999900000`。

### 4.2 性能（min-of-N，body-only，AMD Ryzen 7 H 255 / Windows / release）

| 用例 | 解释器 | AOT（S4） | AOT（S5） | Python 3.13 | AOT/解释器 | AOT/Python |
| --- | --- | --- | --- | --- | --- | --- |
| int 200 万 | 71.47 | 31.3 | **11.64** | 104.07 | 6.14× | 8.94× |
| float 50 万 | 28.14 | 23.2 | **4.54** | 25.60 | 6.20× | 5.64× |
| fib(26) | 24.39 | 20.7 | 17.95 | 15.82 | 1.36× | 0.88× |
| call 20 万 | 13.76 | 11.5 | **8.55** | 15.02 | 1.61× | 1.76× |
| arr 30 万 | 48.11 | — | 28.96 | 43.99 | 1.66× | 1.52× |
| obj 200 万 | 234.53 | — | 93.36 | 184.03 | 2.51× | 1.97× |
| dict 20 万 | 52.26 | — | 31.35 | 44.35 | 1.67× | 1.41× |

后三行是本轮新进的容器族（S4 时它们整段回退，没有"AOT"可言）。单机 min-of-N，
跨轮重复测量里 `obj` 落在 93–103 ms（2.33–2.51×），`arr` / `dict` 稳定在 ±2% 内。
`str`（2 万次拼接）AOT 256 ms 而 Python 2.4 ms，**不是 codegen 的问题**：CPython 的
`s = s + "x"` 在引用计数为 1 时原地扩容，Rua 每次都新分配 + 全量拷贝（400 MB 流量）。
要修得加 string builder，与本次无关，单列。

### 4.3 对静态天花板的位置

Rust `-O` 同算法（`static_ceiling.rs`，带 `black_box` 与"不可达提前退出"防闭式化）：
int 0.58 / float 0.86 / fib 0.29 / call 0.29 ms。换算：int 差 20×、float 差 5.3×、
fib 差 62×、call 差 29×。**int / float 已经进入"同数量级但要再挤"的区间**——
差的是 `Value` 的 16 字节搬运和标签判定；fib / call 差在调用协议（§5）。

### 4.4 复现套件

上面这组数字来自临时脚本，现已收进仓库：`Rua/bench/aot/`（7 个用例，解释器 / AOT exe /
CPython 三栏，`run.cmd` 双击即跑）。入仓时写法统一到 `+=`，`arr` / `dict` 因此比上表再快
一点（27.5 / 27.7 ms）。套件 README 记了四个"会让数字骗人"的坑：旧 exe、`return a+b;`
掉出内联门槛、`x = x + i` 多两条字节码、字段上的 `+=` 让类型退化成未知。


1. **旧 exe 会让"优化无效"成为假结论（最贵的一个）。** A/B/C/`put!`/`cnt` 改完后连测三次，
   31.3 → 30.1 → 29.3 → 31.5，几乎要写"这几项都是噪声"。真实原因是基准脚本只跑
   `%TEMP%\aot-py\*.exe`，而那是 S4 构建的产物、**从没重建**。`export` + `rua-aot build`
   之后同一批源码立刻给出 11.64 ms。**改 codegen 后必须重建 AOT exe 再测**，
   这条现在写进了脚本注释。
2. 槽号相对 / 绝对混用（§3.1），且 e2e 覆盖不到——补容器程序才锁住。
3. 无前驱块里 `use_var` 被 Cranelift 拒（§3.4）。
4. `put!` 的"清零 16 字节"是纯浪费：标签值高位全 0，8 字节 store 天然带填充。
5. 回边 GC 安全点其实在前端就插在**回边前一条**，所以判"落点是 `GcCheck`"不够，
   还要判"前一条是 `GcCheck`"。

## 6. 未覆盖

- **牌 D"直接调用"没做。** fib / call 只到 1.36× / 1.61×，根因是每次原生调用都走
  `h_call → jit_call`（`ensure` + 清帧 + 设 `jit_unit`/`jit_ret`）再绕回 Rust。
  真正的解法是 emitter 里直接发 `call` 到目标函数指针，绕开 helper——这是一次**结构性**
  改动（要处理 ABI 对齐、帧复用、跨函数栈基址），单独立项。
- `type_meta` / `profile` 仍未被 codegen 读取。类型特化（`int` 槽免判定、`array<T>` 免元素检查）
  是下一轮的入口。
- 字符串拼接的分配策略（§4.2 末尾）。
- 支持面剩下的七条指令要等前端真开始生成时才需要（§2.3）。
