# 更新记录

## 0.2.0 — 2026-12-07

**第一个"能当命令行小工具用"的版本。** 0.1.0 是语言内核的完成；
这一版补的是"写个脚本交给 shell 跑"所缺的那一圈 —— 参数、退出码、
标准输入 —— 以及标准库里最疼的几处缺口。

### 语言

- **闭包捕获**（ADR-082）：匿名函数能捕获外层局部变量。按值快照：标量拷值，
  `array` / `dict` / 对象拷句柄（内容改动互通），`self` 也捕。三条硬规矩：
  给捕获变量赋值是编译期错误（要可变副本就在函数体里 `let 新名字 = 它;`）、
  只做一层（嵌套匿名函数仍报错）、只捕建闭包那一刻已存在的名字。
- `match` 对 `T?` 收窄（ADR-080）：`None` 臂写在前面，后续臂里的值就是非空的，
  不必再写 `as string` 断言。
- **禁 `break 值`**：之前 `break v` 被静默丢弃，现在是编译期错误
  （`loop` 没有值语义，要用就 `return`）。
- `dict.get(k, default)`、`array.sort_by(f)`。

### 标准库

- **新增 `std.env`**：`args()` / `var(name)` / `cwd()` / `script_path()`（脚本自己的
  绝对路径 —— "按脚本目录找资源"靠它）。不挂 feature。
- **新增 `std.process`**：`exit(code)`。不杀进程，只落一个码沿错误通道展开，
  `Vm::call` 折回 `Ok(None)`；码截到 `0..=255`。
- **新增 `std.path`**：`join` / `file_name` / `parent` / `extension` / `stem` /
  `is_absolute` / `separator`。
- **`std.io` 补破坏性操作**（ADR-081）：`remove` / `rename` / `mkdir`（递归），
  以及对应的 `_async`；`read_all()` / `read_line()` 读标准输入。

### 命令行

- **脚本参数**：`rua run tool.rua a b` 里 `a b` 原样进 `std.env.args()`；
  `--` 之后的一律算脚本参数（脚本自己也可能有个参数叫 `--jit`）。
  `check` / `disasm` / `export` 仍拒多余位置参数 —— 那是打错字。
- **退出码**：`fn main() -> int` 的返回值就是进程退出码；`std.process.exit(n)`
  优先。运行时错误给 1。之前 `main` 的返回值被 `Ok(_)` 吞掉，脚本没法告诉
  shell 自己失败了。
- 把 stdin 接到脚本：`rua run a.rua < in.txt`、`cat x | rua run a.rua`。
- **`rua --help` / `-h`**（之前只有"不给子命令"才打印用法）；用法里补了
  `run` 的参数传递与退出码口径。
- AOT 产物同样带这三条：参数是 `argv[1..]`（跳过产物自己的路径），退出码
  取 `Vm::exit_code()` 或 `main` 的返回值。

### 修

- `every_host_decl_has_a_matching_module` 一直按名字猜 host 归属
  （`__std_int_abs` 被猜成 `std.time`），`--no-default-features` 下必挂。
  改成"有方法形式，或被某个编进来的模块包装"。
- `Vm::call` 入口先清上一轮的退出码，否则复用同一个 `Vm` 时，本轮的运行时
  错误会被"提前退出折 `Ok`"吞成成功。

### 跨平台（ADR-084）

标准库不是"在 Windows 上碰巧能用"，而是**三个系统给同一个答案**，由三平台 CI 守着。

- 读取去掉开头的 UTF-8 BOM（`read_text` / `read_all` / `read_line` / 异步版）：
  记事本 / Excel 导出的文件第一次不会把 `U+FEFF` 算进第一个字符。
- `std.path` 修盘符根：`parent("C:\a")` = `C:\`（以前是 `C:`，下游 `join` 会变成
  `C:x` 这种"盘符相对路径"）、`file_name("C:\")` = `None`（以前是 `C:`）、
  `join("C:", "a")` = `C:\a`。
- `rename` 的口径改正：**文件**目标存在就覆盖（Rust 在 Windows 上也走
  `MOVEFILE_REPLACE_EXISTING`，以前文档写"Windows 不覆盖"是错的）；
  **目录**目标存在就报错 —— 这条现在由代码先判，不靠 OS：`rename(2)` 会把目标的
  空目录顶掉，Windows 不会，不判的话同一条脚本换个系统就少一个目录。
- 新增 `.github/workflows/ci.yml`：Windows / Linux / macOS 各跑
  全 feature 测试、最小面测试、release 构建。

### 性能

首次系统的三档实测（解释器 / JIT / AOT / CPython），数据落在
`Rua/bench/README.md`「2026-12-07 三档实测」，结论：

- 解释器合计 **1.12×** CPython（算术、调用、列表反超，字符串 0.55×）；
  AOT 几何 **3.8×** CPython，其中数值循环 5.9–13.8×、容器 2.0–3.1×。
- JIT 只对数值循环有效（10× 以上），调用/容器/字符串 0.9–2.1×；且**带 `jit` feature
  构建后解释器慢约 50%**，所以它现在不是免费档。
- 真实工具负载（`wc.rua` 过 20 MB）比 CPython 慢约 5×，瓶颈是
  `string::split` 的 50 万次分配，不是执行引擎。

同时修掉一处"标注反而更慢"的编译缺陷：

- `emit` 的数组快速路径只认 `Ty::Array`，没认 `Ty::ArrayOf(_)`。于是
  `let a: array<int> = []` 的 `a.push(i)` 掉进 `CallMethodDyn`，比不标注还慢 22%
  （32.2 ms vs 26.3 ms）。修完之后标注版 23.7 ms，**比不标注快 11%** ——
  静态标注才真正"只赚不亏"。

### 例子

- `doc/examples/wc.rua`：数行、数字节；给文件名就读文件，没给就读 stdin，
  读不到以退出码 1 结束。

### 仍然是缺口（留给后续版本）

- 标准库没有 JSON、正则、日期格式化、递归删除、网络。首发不等这些。
- `ruac` 编译缓存仍只在进程内。
- AOT 只在 Windows 上实测过。

## 0.1.0

语言内核完成：解释器 + baseline JIT + AOT 三档同语义执行，模块系统、
闭包（不含捕获）、`Result` / `T?`、trait、模式匹配、最小标准库。
tag `v0.1.0-aot`。
