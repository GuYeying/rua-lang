# Rua

> 一个面向 Rust 生态的嵌入式脚本语言。语法借自 Rust，运行时零依赖，目标是"写起来像 Rust，嵌进 Rust 里不别扭"。

- 作者：**GuYeying** · <https://github.com/GuYeying>
- 许可：MIT 或 Apache-2.0 双许可
- 状态：**0.4.0** —— 语言内核完成，三档执行（解释器 / JIT / AOT）可用，宿主绑定六个宏齐，
  能当命令行小工具用（参数、退出码、stdin 都有）；标准库仍是小集
  （见 [doc/05-能力边界.md](doc/05-能力边界.md)），变更见 [CHANGELOG.md](CHANGELOG.md)

## 这是什么

Rua 是一套用 Rust 写的脚本语言实现，包含 12 个 crate：

| crate | 作用 |
| --- | --- |
| `rua` | 门面，宿主只需要依赖它 |
| `rua-syntax` | 词法、语法、AST |
| `rua-analysis` | 模块图、类型推导、诊断 |
| `rua-bytecode` | 指令集、常量池、反汇编 |
| `rua-compile` | 从 AST 生成字节码 |
| `rua-vm` | 寄存器式解释器 + 标记-清除 GC；JIT 的 helper 桥与入口 |
| `rua-core` | `Value`、descriptor、错误、arena |
| `rua-codegen` | 字节码 → 机器码（Cranelift），**JIT 与 AOT 共用** |
| `rua-aot` | `.ruab` → 独立 exe，自带运行时 |
| `rua-std` | 标准库（**最小集**） |
| `rua-macros` | 宿主绑定宏：`ty` / `handle` / `impls` / `interface` / `module` / `func` |
| `rua-cli` | `rua` 命令行 |

**解释器零外部依赖**：`default` feature 下整个 workspace 不依赖任何第三方 crate，连
`indexmap` 都没用（字典是自己实现的 compact dict）。只有开 `jit` / `aot` 时才会引入
cranelift —— 也就是说，只想嵌一个解释器的宿主，依赖树里没有 JIT 的份。

## 快速开始

```powershell
git clone https://github.com/GuYeying/rua-lang.git
cd rua-lang/Rua
cargo build --release
.\target\release\rua.exe run ..\doc\examples\hello.rua
```

要当命令用，把 `rua.exe` 放进 `PATH`：`$env:PATH = "$PWD\target\release;$env:PATH"`。

没有安装脚本，也没有预编译包：**这就是从源码构建**。产物是单个 `rua`
（release 约 1.9 MB，只依赖系统自带运行时），拷到同平台的别的机器上能直接跑。

写一个脚本：

```rua
fn main() {
    let name = "Rua";
    print("hello, {name}");
}
```

```
> rua run hello.rua
hello, Rua
```

## 一个完整例子

```rua
struct Point {
    x: int,
    y: int,
}

trait Shape {
    fn area(self) -> int
}

impl Shape for Point {
    fn area(self) -> int {
        return self.x * self.y;
    }
}

impl Display for Point {
    fn fmt(self) -> string {
        return "Point({self.x}, {self.y})";
    }
}

fn divide(a: int, b: int) -> Result {
    if b == 0 { return Err("除以零"); }
    return Ok(a / b);
}

fn main() {
    let p = Point { x: 3, y: 4 };
    print(p);                 // Point(3, 4)      —— 走了自定义 Display
    print(p.area());          // 12

    // `?` 只管 None；Result 靠 match 处理
    match divide(10, 2) {
        Ok(v) => print(v),    // 5
        Err(e) => print(e),
    }

    match p {
        Point { x: 0, .. } => print("x 为 0"),
        Point { x, .. } if x > 2 => print("x 大于 2"),
        _ => print("其它"),
    }

    let nums = [1, 2, 3];
    let total = 0;
    for n in nums { total += n; }
    print(total);             // 6
}
```

跑一下：

```powershell
rua run doc\examples\all.rua
```

## 嵌入 Rust

三步：分析 → 编译成 `Arc<Unit>` → 用 `Vm` 跑。三个对象要分清：

| 对象 | 是什么 | 生命周期 |
| --- | --- | --- |
| `AnalyzedProgram` | 分析结果：AST + 模块图 + 诊断 | 编译完就可以丢 |
| `Arc<Unit>` | 编译产物：函数表 + 常量池 + 类型表 | **可复用**，一份 Unit 可以跑很多次、多 VM 共享 |
| `Vm` | 执行状态：栈、帧、GC 堆 | **有状态**，各自独立（不是 `Send`） |

完整代码见 [doc/04-嵌入宿主.md §2](doc/04-嵌入宿主.md)。下面说脚本要调 Rust 时怎么接。

### 宿主接口：六个宏

脚本要调 Rust 的东西，签名写在 Rust 代码里，宏一步生成"声明 + 注册"两份——不用手工维护，
也不会和 `impl` 块不同步。

| 导出什么 | Rust 写法 | 宏 |
| --- | --- | --- |
| 自由函数 | `fn f(x: i64) -> i64` | `#[rua::func]` |
| 关联函数 | `fn new(..) -> Point` | `#[rua::impls] impl Point { fn new(..) }`<br>或 `#[rua::func(name = "Point::new")]` |
| 自有类型的方法 | `impl Point { fn m(&self) }` | `#[rua::impls] impl Point` |
| 内建类型的方法 | 没有 Rust 类型可挂 | `#[rua::func(method = "int.abs")]` |
| 类型映射（结构体 / 枚举） | `struct P { x: i64 }` | `#[rua::ty]` |
| 引用语义（World、连接、文件） | `impl World { fn m(&mut self) }` | `#[rua::handle]` |
| 脚本对象实现的能力 | `trait Codec` | `#[rua::interface]` |
| 打包成一个模块 | `mod game { ... }` | `#[rua::module(name = "game")]` |

`#[rua::ty]` 是**值投影**——按字段拷贝，脚本侧看到的是同名 `struct`，不用再声明一遍。
`#[rua::handle]` 是**引用语义**——脚本拿到 16 字节的引用，调方法真的改到宿主那一份，
但看不见字段，也不能构造。

```rust
#[rua::module(name = "combat")]
mod combat {
    #[rua::ty]
    pub struct Stats { pub hp: i64, pub armor: f64 }

    #[rua::func]
    pub fn crit_multiplier(level: i64) -> f64 { 1.5 + level as f64 * 0.02 }
}
```

脚本侧直接用，不需要额外声明（`combat` 由上面那个 Rust 模块提供，不在盘上——
所以单独对这份脚本跑 `rua check` 会报"模块 combat 未找到"，这是对的）：

```rua
use combat;

fn main() {
    let s = combat::Stats { hp: 100, armor: 0.25 };
    print(s.hp);                         // 100
    print(combat::crit_multiplier(10));  // 1.7
}
```

宿主侧接线（`loader` 是 `rua::StdLoader::new(Box::new(MemoryLoader::new(...)))`）：

```rust
// 1. 声明：分析期要看见的东西，一次喂完
let mut ext = ExternalSymbols::default();
rua::std::declare(&mut ext);
__rua_combat_declare(&mut ext);
let graph = rua::load_module_graph_with("main", &loader, &ext);

// 2. 编译：宿主函数清单也要给，否则脚本调不到
let mut cc = Compiler::new(Box::new(loader)).with_type_methods(__RUA_METHODS_COMBAT);
for h in rua::std::hosts() { cc = cc.with_host(h.name, h.params.len()); }
for (name, arity) in __RUA_HOSTS_COMBAT { cc = cc.with_host(*name, *arity); }
let unit: Arc<rua::Unit> = cc.with_externals(&ext).compile_graph(&graph)?;

// 3. 运行
let mut vm = Vm::new();
rua::std::install(&mut vm);
__rua_combat_install(&mut vm);
vm.attach_unit(Arc::clone(&unit));
let out = vm.call(&unit, "main::main")?;
```

一个容易踩的地方：走 `load_module_graph_with` 这条路时模块名是显式给的（这里 `"main"`），
函数全名因此是 `main::main`；用 `analyze_source` 的短路径则是 `main`。

`__RUA_HOSTS_COMBAT` / `__RUA_METHODS_COMBAT` 都是宏从 AST 抄出来的常量字面量，
宿主侧没有一处要手抄。类型映射的完整规则（哪些类型能映射、枚举怎么放、
`Rc<RefCell<T>>` 怎么递归展开）见 [doc/04-嵌入宿主.md §5](doc/04-嵌入宿主.md)。

## 语言速览

| 概念 | 写法 |
| --- | --- |
| 变量 | `let x = 1;` / `let y: int = 2;` |
| 可空 | `let z: int? = None;` |
| 字符串插值 | `"a={x} b={y}"` |
| 数组 | `[1, 2, 3]`，`arr.push(v)`、`arr.len()` |
| 字典 | `#{ "k": 1 }`，`m["k"]`、`m.len()` |
| 结构体 | `struct P { x: int }`、`P { x: 1 }` |
| 方法 | `impl P { fn f(self) -> int { ... } }` |
| trait | `trait T { fn m(self) -> int }` + `impl T for P { ... }` |
| 匿名函数 | `\|x: int\| x * 2`；能捕获外层变量（按值快照，`\|x: int\| -> int { x + k }`） |
| 可调用对象 | 有 `fn call(self, ...)` 的对象可以直接 `obj(args)` |
| 错误处理 | `Result` + `Ok(v)` / `Err(e)`，靠 `match` 传播；`?` 只管可空（`T?`） |
| 模式匹配 | 字面量、绑定、`P { x, .. }`、`A \| B`、`if` guard |
| Display | `fn fmt(self) -> string` |
| 模块 | `use game::entity::Entity;`，`pub` 默认私有 |
| 命令行 | `std.env.args()`、`std.env.var(n)`、`fn main() -> int` 当退出码、`std.io.read_all()` |

## 性能

三条执行路径，**同一套字节码、同一套语义**：

- **解释器**（默认）：寄存器式字节码，单条指令 8 字节。
- **JIT**（编译期 `--features jit`，运行期 `rua run --jit`）：热函数整函数编成机器码，
  仅作开发期开关（ADR-046）。
- **AOT**（`rua-aot build`）：`.ruab` 出独立 exe，自带运行时，约 485 KB（ADR-047）。

本机（Windows，release，单核）实测 7 个基准，`bench/aot/run.ps1 -Rounds 7` 取最小值：

| 基准 | 规模 | 解释器 | AOT | CPython 3.13 | AOT vs CPython |
| --- | --- | --- | --- | --- | --- |
| `01_int` 整数循环 | 200 万次 | 68.0 ms | **8.6 ms** | 107.2 ms | 12.4× |
| `02_float` 浮点乘加 | 50 万次 | 29.4 ms | **4.7 ms** | 25.7 ms | 5.5× |
| `03_call` 函数调用 | 20 万次 | 12.9 ms | **3.2 ms** | 15.8 ms | 5.0× |
| `04_fib` 递归 fib(26) | — | 20.2 ms | **7.6 ms** | 17.0 ms | 2.2× |
| `05_arr` 数组构建 | 30 万次 | 42.9 ms | **27.2 ms** | 37.9 ms | 1.4× |
| `06_obj` 对象字段 | 200 万次 | 181.0 ms | **81.1 ms** | 164.2 ms | 2.0× |
| `07_dict` 字典读写 | 20 万次 | 45.3 ms | **22.8 ms** | 41.2 ms | 1.8× |

几何平均：AOT 比 CPython 快 **3.3×**，比解释器快 **3.9×**。

口径要说清：**AOT 只对"全静态声明"的代码生效** —— 参数、局部变量、字段类型都写出来，
codegen 才判得动；没标注的部分退回解释器，同一进程里两条路径混跑（行为一致，
`rua-aot/tests/hazards.rs` + `fuzz.rs` 对拍守着，ADR-064）。

距离 Rust 手写同构循环（同机、`-O`）还有：字典 1.7×、浮点 5.4×、调用 11×、对象 14×、
整数 15×、数组 19×、fib 26×。**调用约定已经不是瓶颈**（28.9 → 17.2 ns/次，ADR-063），
剩下的是"每条字节码一次 helper 调用"。

基准脚本在 `Rua/bench/aot/`（三档同图，含 CPython 对照）与 `Rua/bench/rp/`（只比解释器，
九项合计 1.06×），跑法见各自 README。

## 项目结构

```
.
├── doc/                     使用文档（新手从这里开始）
├── Rua/                     Cargo workspace
│   ├── crates/              12 个 crate
│   ├── examples/            示例脚本
│   └── bench/               基准（rp/ 只比解释器，aot/ 三档同图）
├── rua-vscode/              VS Code 插件（语法高亮 + 可配置检查器诊断）
├── others/                  设计与决策文档
│   ├── README.md             索引：先读哪篇、ADR 全表
│   ├── Rua-完整设计文档.md    唯一权威规格
│   ├── Rua-项目架构.md        各 crate 职责与关键决策
│   └── Rua-ADR-*.md          设计决策记录（ADR-002 ~ ADR-084）
├── LICENSE-MIT
└── LICENSE-APACHE
```

## 文档

| 文档 | 内容 |
| --- | --- |
| [doc/01-快速开始.md](doc/01-快速开始.md) | 安装、构建、CLI、第一个程序 |
| [doc/02-语言教程.md](doc/02-语言教程.md) | 语法全貌，从变量到模块 |
| [doc/03-与-Rust-的差异.md](doc/03-与-Rust-的差异.md) | Rust 程序员最容易踩的 20 个差别 |
| [doc/04-嵌入宿主.md](doc/04-嵌入宿主.md) | 在 Rust 程序里嵌入 Rua，六个宏的完整用法 |
| [doc/05-能力边界.md](doc/05-能力边界.md) | 已经能做什么、还不能做什么 |
| [doc/06-构建与交付.md](doc/06-构建与交付.md) | 两种产物怎么打、JIT 为什么不是打包参数、四平台实测到哪 |
| [doc/07-执行模型.md](doc/07-执行模型.md) | 要接到游戏引擎里：东西在哪跑、动态数据怎么放、怎么吃多核 |
| [doc/08-和现成引擎比.md](doc/08-和现成引擎比.md) | 跟 Godot 4.4 的实测差距，以及这个差距该怎么读 |
| [rua-vscode/README.md](rua-vscode/README.md) | VS Code 插件：语法高亮、检查器配置与宿主检查器接入 |

设计层面的文档（规格、架构、ADR）在 `others/` 目录，从 [others/README.md](others/README.md) 进。

## 已知限制

这份清单是**故意的**，不是待办：

- **标准库是小集，不是全集**。已经有的：`std.io`（读写文件、标准输入、
  `remove` / `rename` / `mkdir`）、`std.path`、`std.env`（参数、环境变量、
  当前目录）、`std.process`（`exit`）、`std.math`、`std.string`、`std.time`、
  `std.thread`、`std.result`。**没有** JSON、正则、日期格式化、递归删除、
  网络、子进程。写"处理 CSV / 拼命令行工具"够用，写"发 HTTP 请求"不够。
- **宿主接口要显式注册**：宏生成声明与注册代码，但语言侧不提供默认实现，
  也不替嵌入方做类型校验——参数类型归你自己的 Rust 函数签名。
- **静态 tier 只吃全静态声明的代码**。参数、局部、字段都标注了，AOT 才编得动；动态部分
  一律退回解释器。这不是"两种语言"，是同语义的两条路径，但**性能上的收益只给静态代码**。
- **JIT 只在开发期**：要编译期 `--features jit`，运行期 `--jit`。交付给最终用户的 exe 不带。
- **AOT 只在 Windows 上实测过**。Linux / macOS 同源、代码里没有平台分支，但没在真机跑过。
- **本机只手动验证过 Windows**。标准库的跨平台语义（路径、BOM、`rename` 覆盖、换行）
  由三平台 CI 跑同一套测试守着（`.github/workflows/ci.yml`），但 AOT 链接与交互式
  终端的观感没有在 Linux / macOS 上人工看过（ADR-084）。
- **`ruac` 编译缓存只存在于进程内**（`--cache` 会建 `ruac/` 目录但不写文件，落盘格式未实现）：
  每次启动都重新解析 + 编译。
- 没有泛型、继承、`async`、宏、变参。
- **`Vm` 不是 `Send`**：一份 `Unit` 可以给多线程共享，但每个线程要自己建 `Vm`。
  `std.thread` 的线程池内部已按这个模型搭好。

详见 [doc/05-能力边界.md](doc/05-能力边界.md)。

## 许可

双许可，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)

除非你明确声明，否则任何有意提交给本项目的贡献都应按上述双许可授权，不附加额外条款。
