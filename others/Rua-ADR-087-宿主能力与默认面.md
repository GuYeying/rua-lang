# ADR-087 判据从"碰不碰文件系统"改成"是不是宿主能力"

- 状态：已接受（**部分推翻 ADR-081 / ADR-083 的一条判据**）
- 日期：2026-12-14
- 相关：ADR-037（标准库分层）、ADR-081（`std.path`）、ADR-083（命令行三件套）、ADR-066（线程）

## 1. 背景

ADR-081 把 `std.path` 放进 `CORE_HOSTS`，理由写得很清楚：

> `std.path`（ADR-081）：**只看字符串，不碰文件系统**。所以它们进 `CORE_HOSTS` 而不是 `io` —— 拆个路径不该需要"能读写本机文件"的授权。

ADR-083 沿用了同一条判据，把 `std.env` 与 `std.process` 也放了进去：

> `std.env` / `std.process`（ADR-083）：脚本当命令行工具用的最小条件。和 `path` 一样不碰文件系统，进 `CORE_HOSTS`。

`CORE_HOSTS` 不挂任何 feature，所以进了这张表就等于**永久编进二进制**，任何
`default-features = false` 的构建也去不掉。

两个语境漂移叠在一起，使这条判据失准：

1. ADR-081/083 是在 `rua run tool.rua a b c` 的语境下定的 —— 那时"脚本是命令行
   工具"，拿参数、交退出码是**最小可用条件**。
2. `io` 默认关是在后来的**嵌入**语境下定的，理由是"脚本跑在别人的进程里，文件
   系统不是它天然有的能力"。

两套标准在不同时期写进同一张表，没有人回头对齐。

## 2. 问题

"碰不碰文件系统"只覆盖了能力边界的一层，而它对嵌入场景漏掉的是另外两层：

- **确定性**：能不能录 demo、能不能回滚、能不能帧同步；
- **可移植**：同一份 `.rua` 能不能在 PC / 主机 / 移动 / `wasm32-unknown-unknown` 上都跑。

按新判据逐条看，被放进 `CORE_HOSTS` 的那五项没有一项站得住：

| 函数 | 它其实在做什么 |
| --- | --- |
| `env::args()` | 读**宿主进程**的命令行 |
| `env::var()` | 读**宿主进程**的环境 |
| `env::cwd()` | 读文件系统上的一个坐标 —— 和 `path::join` 拼一下就能交给 `io`，它是 `io` 的前置侦察 |
| `env::script_path()` | 宿主主动交底的信息 |
| `process::exit()` | 改**宿主进程**的状态 |

"脚本跑在别人的进程里"这句话对 `env::var` 成立的程度，和对 `io::read_text` 一样。

代价已经显形了：`rua-wasm/Cargo.toml` 为 `wasm32-unknown-unknown` 专门关掉了
`std-time` / `thread`（会运行期 panic），但因为 `env` / `process` 躲在
`CORE_HOSTS` 里、根本没有门，它们被漏掉了。结果 wasm 产物里 `env::cwd()` 必然
抛错，`env::args()` **静默返回空数组** —— 后者错得无声，比报错更糟。

## 3. 决策

### 3.1 判据

> 一项东西该不该门控，看它**是不是宿主能力**，不看它碰不碰文件系统。

宿主能力包括：文件、时钟、线程、进程环境、命令行、退出码。纯计算不算。

### 3.2 `std.env` / `std.process` 移出 `CORE_HOSTS`，挂 `host-env`，默认关

```toml
# rua-std
host-env = []   # 默认关
```

```toml
# 嵌入方（游戏引擎）
rua = { path = "…", default-features = false, features = ["string"] }
```

关掉之后 `use std::env` 是**"模块未找到"**，不是编译通过、运行期才说没注册 ——
静态检查跟着一起消失。这是 feature 相对"运行期能力清单"的唯一优势，也是这台
机器上唯一值得保留的那一档。

`std.path` **留在 `CORE_HOSTS` 不动**：`join` / `parent` / `ext` / `stem` /
`is_absolute` / `separator` 全是字符串运算，`separator` 是常量。它不读任何宿主
状态，不是能力。

### 3.3 五个能力各自成项，即便现在共用一个 feature

`process::exit` 从 `install_env` 里拆出来单独 `install_process`：`env` 是读，
`exit` 是**改宿主进程状态**，授权等级不同。现在共用 `host-env` 一个开关，但结构上
分开，将来要给"只读环境、不许退出"的宿主留口子时不用再动一次。

### 3.4 `rua` 门面的默认面改成显式的

`rua/Cargo.toml` 原来是 `rua-std.workspace = true`，继承 rua-std 的
`default = ["math", "string"]`，而 **Cargo 不允许下游用 `default-features = false`
覆盖继承来的依赖**。所以任何写 `rua = "…"` 的人都必然拿到 `math`，一个都去不掉
—— `rua-wasm` 早就为这条限制绕过一次（它写显式 path）。

现在 `rua-std` 以 `default-features = false` 进来，`rua` 自己把每条转发写出来：

```toml
default = ["string", "std-time", "thread"]     # 当时的形态含 `math`，见 §6
```

默认面 = **桌面宿主**（CLI / AOT 用这一档）。`host-env` 与 `io` 都**不在**默认面
上，要哪个都得显式点名 —— 前者的五项全是宿主能力（本 ADR 的主题），后者那条闸
最硬（ADR-037）。嵌入方关掉默认即可拿到最小集。

顺带删掉 `dynamic-module = []` —— 一个 `crates/` 下零处 `cfg` 的空 feature，在
`default` 里纯属噪音。

### 3.5 `float.clamp` 进 `CORE_HOSTS`

和 `int.clamp` 对称。没有它，"把比例夹进 0..1"这种最常写的三行就得手写 if，而
`float` 是内建类型、`int` 偏偏有这个方法。上下界颠倒按写错处理（报错，不静默夹
一个值），与 `int.clamp` 同一条取舍。

## 4. 影响

- `default-features = false, features = ["string"]` 得到的默认面：
  标量方法 + `array.slice` + `std::result` + `std::path` + `std::math` + `std::string`。
  没有时钟、线程、文件、env。世界访问、日志、帧时间、随机种子一律由宿主
  用 `#[rua::func]` / `#[rua::handle]` 注入。
- `rua-cli` 与 AOT 生成的 app 必须显式要 `host-env`，否则 `rua run tool.rua a b c`
  拿不到参数。两个地方都已经写上了。
- 测试按 feature 门控：`std-time` / `host-env` 各自的用例带
  `#[cfg(feature = "…")]`；`tests/async.rs` 与 `tests/thread.rs` 整份文件按 crate
  门控（`#![cfg(all(feature = "std-time", feature = "thread"))]` /
  `#![cfg(feature = "thread")]`）—— 它们测的就是被关掉的那两个模块，逐条 `cfg`
  只是噪音。三种配置全绿：
  `cargo test -p rua`（442 passed，23 个测试目标）、
  `cargo test --workspace`（713 passed，60 suites，`rua-cli` 把 `host-env` 带进来
  后特征统一）、
  `cargo test -p rua --no-default-features --features string`（421 passed）。
  不再靠"失败即证明门控生效"。

## 5. 没有采纳的方向

- **运行期能力清单**（`install_with(vm, &[Cap])`）：嵌入方在编译期就定死了要哪几
  项，运行期再分一次没有用户。而且它的语义是"声明了但没实现"（运行期报错），比
  feature 的"模块不存在"（编译期报错）弱。
- **把 `math` 做成默认开**：引擎自带数学库，脚本该调引擎的 `sin` / `cos`。Rua
  核心不做三角函数。（§6 又往前走了一步：连 feature 一起删了。）
- **`std` 自带随机数**：两套随机源会直接破坏回滚 —— 录 demo 只回放其中一套，另
  一套对不上。随机数必须只有一个源，而它只能是宿主。

## 6. 追补：`math` 这个 feature 整个删掉

定稿后又核了一遍 `MATH_HOSTS` 那九条，发现结论比"默认开"更强：**它几乎没有
可关的东西**。

| `math::*` | 和谁重复 |
| --- | --- |
| `sqrt` `floor` `ceil` `round` `abs` `min` `max`（7 条） | `float` 上同名方法，且 `float` 方法在 `CORE_HOSTS` 里恒在 |
| `pow` | 无（`f64::powf`） |
| `pi` | 无（常量） |

也就是说关掉 `math`，脚本**只少 `pow` 和 `pi`**，而 `1.5.sqrt()` 照旧能写。一个
配置维度只值两条函数，代价却是"同一段脚本换个构建就编译不过"——这正是 ADR-043
给 `int` / `float` 方法定的那条底线。既然七条已经靠 `float` 方法无条件在，剩下
两条也没有理由单独设闸。

处置：

- `rua-std/Cargo.toml` 删 `math = []`，`default` 变成 `["string"]`；
  `rua/Cargo.toml` 删 `math = ["rua-std/math"]`，`default` 变成
  `["string", "std-time", "thread"]`。
- `SOURCES` 里 `std.math` 去掉 `#[cfg]`，`MATH_HOSTS` / `install_math` 同样去掉，
  `hosts()` 里无条件 `extend`。
- `rua-wasm` 的 `features = ["math", "string"]` 改成 `["string"]`。
- 三个 `#[cfg(feature = "math")]` 用例去掉门控（它们此后在任何构建里都成立）。
- 最小面（`default-features = false`）从 24 条涨到 **33 条**宿主函数、2 个模块涨到
  **3 个**（`std.result` / `std.path` / `std.math`）。这是这个决定的代价，坦然付：
  多出来的九条全是纯 f64 运算，不碰任何宿主状态，`no_std` 上也只要 `libm`
  （`sqrt` / `floor` / `ceil` / `round` 四条）。

同时更正 §3.4 的一个口径：`default` 里从来没有过"`math` 要不要给"的选择，因为
`float` 方法早就把七条无条件给出去了。