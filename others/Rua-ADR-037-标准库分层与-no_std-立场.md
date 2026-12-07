# ADR-037：标准库分层与 `no_std` 立场

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-std`（整 crate 重写）、`rua-vm`（`print` 的输出 sink）、
  `rua-analysis`（`use` 的模块名解析）、`rua-compile`（跨模块函数名别名）、
  `rua-cli`（装配）、`std/*.rua`（新增三个模块）

## 背景

标准库到这一轮为止只有 `std.result`。`doc/05` 里那句"现在写不了任何有输入输出的
程序"是对的：语言本身（类型、模式匹配、trait、模块、GC）已经能用，但 `sqrt` 没有、
`split` 没有、连当前时间都拿不到。任何一个真实的脚本都写不出来。

要求是"补 std，同时考虑是否支持 `no_std`"。这两件事其实是同一个问题：**标准库
替脚本假设了多少外部世界**。答清楚这个，`no_std` 的答案自己就出来了。

## `no_std` 是两层，两层分开答

### 第一层：脚本层 `no_std` = 按模块可选（做）

这就是设计文档 §12.8 原本的立场 —— "脚本核心不假设有文件系统"。落到实现上是
`rua-std` 的 Cargo feature：

```toml
default = ["math", "string"]      # 默认面
math    = []
string  = []
std-time = []                     # 要 OS 时钟，单独开
ffi     = []                      # 预留（ADR-077 已删除这个 feature）
```

宿主 `default-features = false` 就得到一个"只有语言 + `Result`"的最小面：没有
`sqrt`、没有 `split`、没有时钟，但语言完整可用。这是嵌入式 / 沙箱场景真正需要的东西。

**`io` / `fs` 不进标准库**，永远不进。脚本跑在别人的进程里，文件系统不是它的。

> ⚠️ **部分推翻（ADR-081）**：`io` 后来还是进了标准库，但**默认关着**（`io` feature，
> CLI 打开、宿主默认不开）—— 也就是"权限由宿主授予"这条没变，变的是"要不要提供
> 一份实现"。同一批还补了 `remove` / `rename` / `mkdir`：当初以"破坏性操作"为由
> 拒绝，可 `write_text` 本来就能覆盖任意文件，那个门已经开了，再挡这三个只是
> 抬高使用门槛。另新增 `std.path`（纯字符串、不碰文件系统，**恒编进来**）。

### 第二层：Rust 层 `#![no_std]`（v1 不做，但先拆掉唯一的坎）

给三个 crate 挂 `#![no_std]` 不是加一行属性的事：`HashMap` 的默认 hasher 在
`wasm32-unknown-unknown` 上直接 panic，`rua-core` 里还有一处裸的
`std::fs::read_to_string`。这些是独立的工程，不该和"补 std"混在一起。

但**唯一一个"语言本身假设了宿主环境"的地方**必须先拆掉：`print`。

```rust
// 之前
Builtin::Print => println!("{text}"),

// 现在
Builtin::Print => match &mut self.out {
    Some(f) => f(&text),
    None => println!("{text}"),
},
```

`Vm::set_output(f)` 换掉 sink，`Vm::use_stdout()` 换回来。理由不是"为将来 `no_std`
做准备"这种空话：**没有控制台的宿主是现在就有的事** —— 游戏里要写自己的日志面板、
GUI 里要写文本框、测试里要把输出收进 `String` 断言。之前一调 `print` 就往进程
stdout 写，这些宿主一个都用不了。

`rua-core` / `rua-vm` 这一轮确认不引入任何文件、时间、网络依赖；OS 相关的全部集中
在 `rua-std` 的 feature 后面。这是 `#![no_std]` 那天到来时的起点，不是它的替代品。

## 三层边界

| 层 | 谁实现 | 例子 | 特点 |
| --- | --- | --- | --- |
| 语言内建 | VM 里的 `Builtin` / 指令 | `print`、`to_string`、`to_int`、`reflect::*` | 有专属操作码，最贵，只放"没有它语言不完整"的东西 |
| std 源码模块 | `.rua` 源码 `include_str!` 进二进制 | `std.result`、`std.math`、`std.string`、`std.time` | 和用户文件一样走模块加载，只是不落盘 |
| 宿主注入 | `Vm::register` | 文件、网络、命令行、随机数 | 语言不假设存在，`use std::fs` 直接报未找到 |

判断标准很简单：**这是语言的语义，还是宿主的资源**。`sqrt` 是语义（IEEE 754 定义了
它），读文件是资源。

## 为什么 `std.math` 的函数是宿主函数 + `.rua` 包装，而不是新 `Builtin`

新增一个 `Builtin` 要动四处：`Op` 编号、`emit` 的分派、VM 的 `match`、反汇编表。
而 `sqrt` 这种"一个参数一个返回值"的东西用现有通道就够了：

```rua
// std/math.rua
pub fn sqrt(x: float) -> float { __std_math_sqrt(x) }
```

```rust
// rua-std
MATH_HOSTS: &[HostDecl] = &[HostDecl { name: "__std_math_sqrt", params: &["float"], ret: Some("float") }];
```

好处有三个：

1. **签名在声明处写一次**，ADR-035 的 `declare_host_fn_full` 直接吃这张表，参数
   类型检查自动生效 —— `math::sqrt("x")` 编译期就报"参数类型不匹配"。
2. **实现可替换**。宿主不想要 `f64::sqrt`（比如要定点数），换掉注册就行。
3. **不占操作码空间**。操作码是要写进 `.ruab`、要被反汇编器认识的公共契约。

代价是每个函数多一次 `CallHost` 的开销（一次 `Rc` 克隆 + 一次 `HashMap` 查名字）。
基准里这个开销在 10ns 量级，而 `sqrt` 本身的调用频率不会是热点 —— 真成热点了，
再考虑升级成内建，那时有数据支撑。

宿主函数名统一加 `__std_<模块>_` 前缀，是为了不和宿主的绑定重名（宿主可能也叫
`now_ms`）。

## `.rua` 里的裸名包装是硬约束

`emit` 只认**单段裸名**的宿主函数调用（`path.segments.len() == 1`）。所以 `.rua`
里不能写 `__std.math.sqrt(x)`，只能：

```rua
pub fn sqrt(x: float) -> float { __std_math_sqrt(x) }
```

这条以前只是"实现细节"，现在成了标准库的写法规则，写进 `doc/02` §21 了。

## `no_std` 的语义要求：没有的模块要"看起来不存在"

feature 关掉 `std.string` 之后，`use std::string;` 必须**在那一行报错**，不能编译
通过、等到调 `string::split` 时才一句"未知函数"。

原来的实现做不到，因为 `is_builtin_namespace` 是"任何两层 `std.x` 都放行"：

```rust
// 之前
fn is_builtin_namespace(logical: &str) -> bool {
    logical == "std" || (logical.starts_with("std.") && logical.split('.').count() == 2)
}
```

于是 `use std::io;` 静默成功，`io::read()` 每个调用点各报一次"未知函数"。改成了
显式白名单：

```rust
matches!(logical, "std" | "std.module" | "std.gc" | "std.reflect")
```

加白名单，反而比"任何两层 `std.x` 都放行"更准确：宿主内建就只有这几个。

配套改 `use_module` 的两处：

- 搜索根循环里跳过 `"std"` —— 它只是根，不是模块，让 `use std::io` 落到 `std`
  上算"找到了"就是前面那个静默的来源。
- 兜底分支返回**全路径**，不返回父路径。父路径是 `std` 时退回它没有任何意义。

实测：

```
$ rua run x1.rua       # use std::io;
x1.rua:1:1: error: 模块 `std.io` 未找到（期望文件 std/io.rua）
   1 | use std::io;
       ^~~~~~~~~~~~
```

诊断文案里"期望文件 std/io.rua"对内置模块不够准确（它本来就不该有文件），但这句话
对**用户自己的**模块是对的，暂时保留；要改的话得先区分"内置模块不存在"和"文件
模块不存在"两种失败，属于诊断打磨，不进这一轮。

## 顺带修掉的三个既有 bug

这三个都不是这一轮引入的，是补 std 时被踩到才发现 —— 它们的共同点：**跨模块限定
调用从来没真正工作过**（之前没人写过 `std::xxx` 的调用，所以没人踩到）。

### 1. `resolve_use` 拿 `::` 去比点分隔的逻辑名

```rust
// 之前
let full = u.path.join("::");           // "std::math"
if self.external.modules.contains(&full) // modules 里存的是 "std.math"
```

永远不中，于是 `use std::math;` 被当成"从 `std` 里引入一个叫 `math` 的项"。
改为 `join(".")`。

### 2. `FnIndex` 没有模块别名表（`rua-compile`）

分析阶段认了 `math::sqrt`，emit 阶段却查 `by_module[(模块逻辑名, 本地名)]`，而
传进去的模块名是源码里的 `math`，不是 `std.math`。报"未知函数"。

`FnIndex` 加 `aliases: HashMap<String, String>`（别名 → 逻辑名），`compile_graph_with`
按每个 job 的 `binds_module` 导入填表，`resolve` 查表前先展开。老注释里那句
"`use b::odd` 编出来就是未知函数，这是 M2 阶段缺口"说的就是这件事（ADR-016 那批
留下来的），顺手关掉。

### 3. analysis 的 `resolve_fn` 也不认别名（`rua-analysis`）

这个最隐蔽：编译能过、运行也对，但**类型全是 `any`**。因为 `resolve_fn` 只拿
`math::sqrt` 去查 `external.fns`，而那张表的键是 `std.math::sqrt`。后果是

```rua
let r = math::sqrt(144.0);   // r 的类型是 any，不是 float
if r == 12.0 { }             // 还能过（any 比较放行）
```

`math::sqrt("x")` 也编译通过 —— 参数类型根本没检查。加了 `expand_module_alias`
（首段是模块别名就换成逻辑名再查），`std_host_functions_are_type_checked` 这条测试
就是它的看门人。

**这三条合起来说明一件事**：模块系统有"源码里的名字"和"逻辑名"两套表示，凡是
在两者之间转换的地方都要有一张别名表，否则静默降级成动态。之前只有一半的地方做了。

## 语义决策

标准库的每个函数都在"报错"和"给一个合理的值"之间选了一次。写在这里，免得以后
有人以为是随手写的。

| 情况 | 选择 | 理由 |
| --- | --- | --- |
| `math::sqrt(-1.0)` | `NaN` | IEEE 754 定义了它。脚本要判就 `x != x` 或 `is_nan`（待做） |
| `math::abs(i64::MIN)` | `ErrorKind::Overflow` | 和 ADR-033 的整数溢出规则一致；`checked_abs` 返回 `None` |
| `math::abs(-2.5)` | `2.5`（仍 `float`） | `abs` 的参数是 `number`，返回类型跟着入参走 |
| `string::split(s, "")` | 按**字符**切 | Rust 的 `split("")` 给首尾空串，对脚本是意外；"切成字符"是多数人的期望 |
| `string::index_of` / 一切下标 | **字符**下标 | 语言里所有下标都按字符。标准库单独按字节，用户算 `substr` 就错位 |
| `string::parse_int("x")` | `None` | 解析失败是正常输入，不是错误。`int?` 让调用点自己决定 |
| `string::parse_int(" 42 ")` | `42` | 允许前后空白。命令行参数、文件行、用户输入都带空白 |
| `string::repeat(s, n)` | 结果上限 64 MB，超了报错 | `repeat("x", 1000000000)` 直接 OOM 杀掉宿主进程，不能这么干 |
| `time::now_ms()` / `monotonic_ms()` | 返回 `int`（`i64` 毫秒） | 不返回 struct，避免"标准库 struct 要先于 `std.time` 定义"的自举问题（§12.7 原文） |

`math::min` / `max` 没做：`number` 参数下返回类型要跟着入参走，语义上没问题，但
"两个 `number` 一个是 int 一个是 float 时返回什么"要定规则，不是这一轮的事。

## feature 表

`rua-std`：

| feature | 默认 | 编进去的源码模块 |
| --- | --- | --- |
| （恒在） | — | `std.result` |
| `math` | ✅ | `std.math` |
| `string` | ✅ | `std.string` |
| `std-time` | ❌（`rua` 默认开） | `std.time` |
| ~~`ffi`~~ | — | 预留；ADR-077 删除了运行期 C ABI，这个 feature 已不存在 |

`rua` crate：`default = ["dynamic-module", "std-time"]`、`std-time = ["rua-std/std-time"]`。
~~`ffi = ["rua-std/ffi"]`~~（ADR-077 已删除）。CLI 用默认 feature，所以 `std.time` 在 CLI 里可用。

**`std.result` 恒在**：`Result` 是语言级类型（prelude、`?`、`match` 穷尽检查都认它），
不是可选能力。

## 装配

CLI 的三处（`check`、`build`、`run`）和 bench：

```rust
// 检查 / 编译：签名进外部表 + 宿主函数进编译器（发 call_host 用）
rua::std::declare(&mut external);
for h in rua::std::hosts() { compiler = compiler.with_host(h.name, h.params.len()); }

// 运行：实现挂 VM
rua::std::install(&mut vm);
```

`install` 必须在编译**之后** —— 编译产物里只记宿主函数的**名字**，实现是运行期按
名字查的。这条不满足时错误是"宿主函数 `__std_math_sqrt` 没有注册"，看上去像忘记
`install`，其实可能是 `Vm::new` 之后没装。

## 测试

`rua-std` 单测（5 条）：

- `std_modules_come_from_the_binary`：`StdLoader::load("std.math")` 拿到源码
- `everything_else_falls_through`：`std.whatever` 落到下层 loader
- `enabled_modules_are_listed`：`modules()` 只列当前 feature 打开的
- `every_host_decl_has_a_matching_module`：每条 `HostDecl` 都能在对应 `.rua` 里找到包装
- `revision_tracks_content`：源码变了 revision 就变（缓存失效用）

e2e（7 条，`crates/rua/tests/e2e.rs`）：

- `std_math_is_usable_from_scripts`：`sqrt(144.0)`、`pow(2.0, 5.0)`
- `std_string_split_and_join_round_trip`：`split` → `len` 3、`join` 回 `a-b-c`
- `std_string_index_of_counts_characters`：`"汉字".index_of("字") == 1`
- `std_string_parse_int_returns_none_on_bad_input`：`" 42 "` → `42`、`"x"` → `None`
- `std_time_monotonic_never_goes_back`：两次 `monotonic_ms` 不减
- `std_host_functions_are_type_checked`：`math::sqrt("x")` 编译期报参数类型
- `missing_std_module_is_reported_at_the_use_line`：`use std::io` 报"未找到"

全量：`cargo test --workspace` = 430 passed / 24 suites（本轮前 423）。
`cargo clippy --workspace --all-targets` = 0 error / 54 warning（与上轮持平）。

## 遗留

> 下面前三条与"诊断文案"已在 **ADR-038** 处理（方法形式、`min/max`、`std.io`、
> 内置模块诊断）。保留原文是为了看清当时的取舍。

- **`std.string` 只有自由函数形式**（`string::split(s, ",")`，没有 `s.split(",")`）。
  §12.1 第 2 条说内建类型的方法挂在 descriptor 上，那条仍然成立，但方法表在 VM 里
  是手写 `match`，每加一个都要动 `rua-vm`。第一批先用自由函数把能力补齐，方法形式
  留到后面统一做；届时 `string::split` 保留（自由函数和方法不冲突）。**→ ADR-038**
- **`math::min` / `max` 未做**，理由见"语义决策"最后一段。**→ ADR-038**
- **`is_nan` 未做**，`sqrt(-1.0)` 的结果现在只能靠 `x != x` 判断。
- **诊断文案"期望文件 std/io.rua"** 对内置模块不准确，要改得先区分两种"未找到"。**→ ADR-038**
- **Rust 层 `#![no_std]`** 仍是"不做"，三个前置障碍（`HashMap` hasher、`rua-core`
  的 `fs` 调用、`Box::leak` 的 descriptor）写在 `doc/05` §6。
- **`rua host_array_get` 是这一轮加的**：`std.string.join` 要读数组元素，而之前
  `Vm` 只有 `host_array`（造）没有读。宿主要写"遍历脚本数组"的绑定都会需要它。
