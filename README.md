# Rua

> 一个面向 Rust 生态的嵌入式脚本语言。语法借自 Rust，运行时零依赖，目标是"写起来像 Rust，嵌进 Rust 里不别扭"。

- 作者：**GuYeying** · <https://github.com/GuYeying>
- 许可：MIT 或 Apache-2.0 双许可
- 状态：语言内核完成，标准库尚未开始（见 [doc/05-能力边界.md](doc/05-能力边界.md)）

## 这是什么

Rua 是一套用 Rust 写的脚本语言实现，包含 10 个 crate：

| crate | 作用 |
| --- | --- |
| `rua` | 门面，宿主只需要依赖它 |
| `rua-syntax` | 词法、语法、AST |
| `rua-analysis` | 模块图、类型推导、诊断 |
| `rua-bytecode` | 指令集、常量池、反汇编 |
| `rua-compile` | 从 AST 生成字节码 |
| `rua-vm` | 寄存器式解释器 + 标记-清除 GC |
| `rua-core` | `Value`、descriptor、错误、arena |
| `rua-std` | 标准库（**空壳**） |
| `rua-macros` | 宿主绑定宏（**空壳**） |
| `rua-cli` | `rua` 命令行 |

**零外部依赖**：整个 workspace 不依赖任何第三方 crate，连 `indexmap` 都没用（字典是自己实现的 compact dict）。

## 快速开始

```powershell
git clone https://github.com/GuYeying/rua-lang.git
cd rua-lang/Rua
cargo build --release
.\target\release\rua.exe run ..\doc\examples\hello.rua
```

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
| 匿名函数 | `\|x: int\| x * 2` |
| 可调用对象 | 有 `fn call(self, ...)` 的对象可以直接 `obj(args)` |
| 错误处理 | `Result` + `Ok(v)` / `Err(e)`，靠 `match` 传播；`?` 只管可空（`T?`） |
| 模式匹配 | 字面量、绑定、`P { x, .. }`、`A \| B`、`if` guard |
| Display | `fn fmt(self) -> string` |
| 模块 | `use game::entity::Entity;`，`pub` 默认私有 |

## 性能

寄存器式字节码，单条指令 8 字节。本机（Windows / release）实测：

| 基准 | 对 CPython |
| --- | --- |
| 整数循环累加（100 万次） | **1.62x** |
| 函数调用（20 万次） | 1.22x |
| 列表构建（10 万） | 1.16x |
| 浮点乘加（50 万） | 1.02x |
| 类实例化（10 万） | 0.91x |
| 递归 fib(22) | 0.74x |
| f-string（5 万） | 0.74x |
| 字典写入（10 万） | 0.68x |
| 字符串拼接（2 万） | 0.68x |
| **合计** | **1.06x** |

`01_int` 是 5 ns/指令（约 200 M 指令/秒）。基准脚本在 `Rua/bench/rp/`，跑法见那里的 README。

## 项目结构

```
.
├── doc/                     使用文档（新手从这里开始）
├── Rua/                     Cargo workspace
│   ├── crates/              10 个 crate
│   ├── examples/            示例脚本
│   └── bench/               基准
├── others/                  设计与决策文档
│   ├── Rua-完整设计文档.md    唯一权威规格
│   ├── Rua-项目架构.md        各 crate 职责与关键决策
│   └── Rua-ADR-*.md          设计决策记录（ADR-002 ~ ADR-010）
├── LICENSE-MIT
└── LICENSE-APACHE
```

## 文档

| 文档 | 内容 |
| --- | --- |
| [doc/01-快速开始.md](doc/01-快速开始.md) | 安装、构建、CLI、第一个程序 |
| [doc/02-语言教程.md](doc/02-语言教程.md) | 语法全貌，从变量到模块 |
| [doc/03-与-Rust-的差异.md](doc/03-与-Rust-的差异.md) | Rust 程序员最容易踩的 20 个差别 |
| [doc/04-嵌入宿主.md](doc/04-嵌入宿主.md) | 在 Rust 程序里嵌入 Rua |
| [doc/05-能力边界.md](doc/05-能力边界.md) | 已经能做什么、还不能做什么 |

设计层面的文档（规格、架构、ADR）在 `others/` 目录，面向改编译器的人。

## 已知限制

这份清单是**故意的**，不是待办：

- **标准库只有 `print` / `reflect` / `to_string`**。没有字符串方法、文件、数学、时间。写不了有真实 IO 的程序。
- **宿主函数要靠嵌入方显式挂**：`Compiler::with_host` 声明名字与参数个数，`Vm::register` 挂实现。语言侧不提供默认实现，也不做类型校验（参数类型归嵌入方）。
- **没有 JIT**，纯解释执行。
- 没有泛型、继承、`enum`、`async`、宏、变参。
- wasm 目标能编译，但运行期有三处会崩（`HashMap::new()`、`std::fs`、`Box::leak`）。

详见 [doc/05-能力边界.md](doc/05-能力边界.md)。

## 许可

双许可，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)

除非你明确声明，否则任何有意提交给本项目的贡献都应按上述双许可授权，不附加额外条款。
