# ADR-038：字符串方法形式、`math::min/max`、可选 `std.io`

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-vm`（内建类型方法注册表）、`rua-analysis`（`builtin_methods` 表、
  `merge`）、`rua-compile`（方法名登记、错误文案）、`rua-std`（`io` feature、
  `min/max`）、`std/io.rua`

## 背景

ADR-037 结尾留了四条"待拍板"：

1. `std.io` / `std.fs` 要不要做（我当时的结论是不做）
2. `std.string` 要不要方法形式（`"a,b".split(",")`）
3. `math::min` / `max` 要不要
4. `use std::io` 的诊断文案（"期望文件 std/io.rua" 对内置模块不准确）

用户答"可以都做了吧"。四条全部落地。其中第一条推翻了 ADR-037 的建议，所以
这一份先把立场说清楚：**`std.io` 做，但作为默认关闭的 feature，并且明确它打开
之后意味着什么**。

## 一、字符串方法形式

### 目标

```rua
let parts = "a,b,c".split(",");   // 和 string::split("a,b,c", ",") 等价
let back = parts.join("-");
```

两个都要有。写两套实现不可接受 —— 同一段逻辑出现两次，改一处漏一处是时间问题。

### 三种做法

| 做法 | 代价 |
| --- | --- |
| `emit` 把 `.split` 特判成 `call_host("__std_string_split", ...)` | 每个方法一条 `if`，emit 认识标准库，标准库加函数要改编译器 |
| VM 的 `CallMethodDyn` 里给 `Str` 手写 `match` | 实现搬进 `rua-vm`，而 `rua-std` 已经有一份；`rua-vm` 不能依赖 `rua-std` |
| **VM 提供注册表，`rua-std` 把自己的实现挂两次** | 多一张表；但实现只有一份，编译器不认识标准库 |

选第三种。

### 怎么挂

`Vm::register_type_method(ty, name, arity, f)`，`f` 与宿主函数同签名，
**第一个实参是接收者**。于是：

```rust
let split: HostFn = Rc::new(|vm, args| { /* args[0] = 接收者 */ });
vm.register_rc("__std_string_split", split.clone());      // string::split(s, sep)
vm.register_type_method("string", "split", 1, split);     // s.split(sep)
```

`arity` 是显式参数个数（不含接收者），从 `HostDecl.params.len() - 1` 推出来，
不手写：实现按位置取 `args[1]`，少一个就是 `Vec` 索引越界 panic —— 这种错误
不该出现在脚本写错的时候。

`join` 的接收者是**数组**（`parts.join("-")`），所以它挂在 `"array"` 上；
`CallMethodDyn` 的数组分支先查注册表，没挂再落 VM 内建的 `array_method`。

### 与 `array` / `dict` 的关系

`array` / `dict` 的方法仍然是 VM 里硬编码的 `match`，没改成注册表。理由：它们在
主循环的必经路径上，多一次哈希查表是每次 `xs.push(x)` 都付的成本；而字符串方法
本来就是"调到才查"的冷路径。等有数据说明这不是问题，再统一。

### 三张表必须对齐

| 表 | 位置 | 少了会怎样 |
| --- | --- | --- |
| 方法名（符号 intern） | `emit.rs` 的 `BUILTIN_METHODS` | **编译期**报"方法名不在符号表里" |
| 方法签名 | `ExternalSymbols::builtin_methods`（`rua-std::declare` 填） | 编译通过，返回类型是 `any`、参数不检查 |
| 方法实现 | `Vm::type_methods`（`rua-std::install` 填） | 编译通过，运行到那一句报"没有方法" |

三种症状完全不同，所以三条各有一个测试兜着（见末尾）。

### 踩到的坑：`merge` 漏了新字段

第一版写完，`"a,b".split(",")` 编译通过、运行正确，但**赋给 `array<string>`
时报"推不出类型"**。原因是 `graph.rs` 的 `merge`（把宿主 prelude 合进每个模块的
外部表）逐字段抄了一遍，漏了 `builtin_methods`：

```rust
for (name, sig) in &from.fns { into.fns.entry(name.clone())... }
for (name, info) in &from.enums { into.enums.entry(name.clone())... }
// 没有 builtin_methods
```

于是每个模块拿到的都是空表，查不到就退回 `Ty::Dynamic` —— 这是**第三种**
"静默降级成 any"，和前两个（ADR-037 的 `resolve_use`、`resolve_fn` 别名）
同一个病根：结构体加字段时，手写的逐字段拷贝不会报错。

这条没法靠类型系统兜住（`merge` 是语义合并，不是 `Clone`）。可选的防法是把
`ExternalSymbols` 拆成"必须合并的几张表"再遍历，或者写一条测试：随便挑一个
字段，断言 `merge` 之后还在。这次是靠临时 `eprintln!("DEBUG ...")` 打印
"命中/未命中 + 表长"才定位到的，教训记在这里。

## 二、`math::min` / `max`

```rua
pub fn min(a: number, b: number) -> number { __std_math_min(a, b) }
```

规则：

| 输入 | 输出 |
| --- | --- |
| 两个 `int` | `int`（**不经过 `f64`**） |
| 任一侧 `float` | `float` |

`int` 对 `int` 不走浮点不是洁癖：`min(9007199254740993, 9007199254740992)`
转成 `f64` 之后两个数相等，会返回错的答案。混合时才提升，和 `abs` 的
"保留数值种类"是同一条原则。

返回类型写 `number`（不是 `int`，也不是泛型）：语言里没有"返回类型跟着入参浮动"
的推导，让脚本自己写 `as int` 比编一个假的单态化简单。

## 三、可选 `std.io`

ADR-037 写的是"不做"。改成"做，但默认关闭"，理由：

- **不做**的真正理由是"脚本不该假设有文件系统"，这条仍然成立 —— 关着的时候
  `use std::io` 在 `use` 那一行报"未找到"，脚本看不见这个能力。
- **做**的理由是每个宿主都要自己写一遍 `read_text` / `write_text` / `exists`，
  而它们没有任何宿主特异性（就是 `std::fs`），重复写只会各自踩编码和错误处理的坑。

所以：`rua-std` 的 `io` feature **默认关**；`rua` crate 的 `io` feature 也默认关；
**只有 CLI 打开**（它自己就活在文件系统上）。嵌入宿主想给脚本文件能力时显式开，
不想给就永远不出现。

### 失败语义

| 函数 | 失败行为 | 理由 |
| --- | --- | --- |
| `read_text(path) -> string?` | `None` | "文件不存在"是正常分支（先读配置，没有就用默认值），做成错误会让每个调用点包一层 |
| `write_text(path, text)` | **抛错**，带路径与 OS 原因 | 写不进去（权限、磁盘满、路径是目录）脚本补救不了；静默 `false` 只会让数据悄悄丢 |
| `append_text(path, text)` | 同上（`create + append`） | 同上 |
| `exists(path) -> bool` | 不抛 | |
| `list_dir(path) -> array<string>` | 空数组 | "没有可列的东西"；要区分"不存在"和"空的"先调 `exists` |

`write_text` / `append_text` 的返回类型是 `None`（`.rua` 里写 `pub fn write_text(...) { ... }`），
不是 `bool`：既然失败一定抛错，返回 `bool` 就恒为 `true`，那是骗人。

### 没有的东西

`remove` / `rename` / `mkdir` 都不做。删除和改名是**不可逆**的破坏性操作，
不该因为"顺手把 io 做了"就带进标准库。宿主真要就给脚本注册自己的函数 ——
那时候它会认真想一遍要不要给。

### 路径没有沙箱

`io` 一开，脚本能读本机任何它有权限读的文件。**这不是漏洞，是能力的定义**：
feature 是宿主编译期做的决定，运行期不再区分"哪些路径允许"。要限制（比如只能读
`./data`）就自己写宿主函数，不要用这个模块。

## 四、诊断文案

`use std.net`（或任何没编进来的 `std.x`）现在的输出：

```
error: 模块 `std.net` 未找到：这个构建没有编入它
  = `std` 下的模块由 `rua-std` 的 Cargo feature 决定（`math` / `string` / `std-time` / `io`）；
    名字拼错也会落到这里
```

以前是"期望文件 std/io.rua" —— 内置模块根本没有文件，这句话把人往错的方向领。
现在按 `logical.starts_with("std.") && 层级 == 2` 分流：内置命名空间说"没编入"，
文件模块说"期望文件"并保留 `mod.rs` 提示。

## 测试

新增（全量 434 passed / 24 suites，此前 431）：

- `declare_fills_builtin_methods`（`rua-std`）：`declare` 之后 `("string","split")`
  有签名、参数不含接收者、`("array","join")` 存在
- `io_is_absent_without_the_feature`（`rua-std`，只在 `--no-default-features` 下跑）：
  `use std::io` 报"未找到"
- `math_min_and_max_keep_the_number_kind`：`min(3,7)` 是 `int`、`max(1,2.5)` 是 `float`
- `string_methods_work_without_the_use`：不 `use std::string` 也能 `"a,b".split(",")`
- `string_method_arguments_are_checked`：`"abc".repeat("x")` 编译期报参数类型
- `missing_std_module_is_reported_at_the_use_line` 改用 `std.net`
  （`io` 是 feature，workspace 里会被 `rua-cli` 打开，拿它测就依赖构建配置了）

`cargo check -p rua --no-default-features` 与 `cargo check -p rua-std --no-default-features`
都是 0 error；`cargo test -p rua-std --no-default-features` 6 passed、0 warning
（四个 feature 全关时的"未使用"警告用 `cfg_attr` 静音）。

`cargo clippy --workspace --all-targets` = 0 error / 54 warning，与上一轮持平。

## 遗留

- **`list_dir` 不递归**、不区分文件与目录（`DirEntry` 的类型没用上）。
- **`write_text` 不是原子的**：直接覆盖，没有"写临时文件 + rename"。断电可能留下半个文件。
  要原子性得加一个新函数，而不是改 `write_text` 的语义。
- **`builtin_ty_name` 只认 `string` / `array`**：`int` 上写 `.foo()` 仍然报
  "方法名不在符号表里"那句内部文案。要改就得给每个内建类型准备"有哪几个方法"的
  列表，等有真实需求。
- **`merge` 仍然是手写逐字段**：这次补了 `builtin_methods`，下次加字段还会忘。
  可行的长期解是把"必须合并的表"收进一个结构体，让 `merge` 只有一个循环。
