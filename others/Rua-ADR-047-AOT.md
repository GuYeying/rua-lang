# ADR-047：AOT —— `.ruab` 进，独立 exe 出

- 日期：2026-12-06
- 适用范围：新 crate `rua-codegen`、新 crate `rua-aot`、`rua-vm`（`aot` feature 与 `Vm::install_natives`）、`rua` 门面
- 前置：ADR-045（`.ruab` 镜像）、ADR-046（baseline JIT）、`others/Rua-JIT-与-AOT-基座评估.md`
- 结论：**AOT 是一个独立 CLI（`rua-aot`），复用 JIT 的那一份代码生成，把够条件的函数在构建期换成机器码；没换的照样由链进去的解释器跑。** 产物是自带运行时的 exe，不需要目标机器装 Rust，也不需要 `.ruab` 之外的任何输入。

## 1. 问题

S3 之后有两件事没解决：

1. **一次性脚本永远等不到 JIT。** JIT 的编法叫"热了才编"（`HOT = 16`），而"跑一遍就退出"的脚本一个函数也编不着 —— 直方图里最热的那段代码，恰恰是用户最想快的那一段。交付场景（给客户一个能双击的东西）全是这种形状。
2. **交付物不该要求目标机器有工具链。** `.ruab` 只解决了"不带编译器"，它仍然要一个 `rua`（或宿主自己写的 runner）来解释执行。要做到"双击就跑、启动即热"，机器码必须在**构建期**定下来。

目标（与 S3 并列的第二档）：

- 输入只有 `.ruab`（复用 ADR-045 的确定性与校验和，不新造格式）；
- 输出是一个独立的可执行文件，除系统库外不依赖任何东西；
- 若某个函数不适合编，**不能因此失败**，要能照常跑；
- 语义与解释器逐字一致（错误文案、退出码、输出）—— 这条是硬的，见 `others/Rua-AOT-与解释器一致性.md`。

## 2. 决策

2.1 **AOT 是独立 CLI，不是 `rua` 的子命令。** `rua` 本体要能进 wasm、要保持零外部依赖；AOT 需要 Cranelift 的 object 后端**和**一个链接器。两条依赖线不该缠在一起。

2.2 **代码生成抽成 `rua-codegen`，对后端只依赖 `cranelift_module::Module`。** JIT 传 `JITModule` + `Linkage::Local`，AOT 传 `ObjectModule` + `Linkage::Export`；`finalize` 与"怎么把入口地址交出去"留在各自那一侧。这不是为了好看：两套字节码→机器码的翻译一旦各写一份，**语义分叉是迟早的事**，而分叉之后最贵的 bug 是"JIT 对、AOT 错"。

2.3 **helper 以全局符号的身份进链接器。** `h_arith` / `h_call` 这些名字改成 `rua_h_*` 并用 `#[unsafe(export_name)]` 导出：JIT 走进程内符号表（`JITBuilder::symbol`），AOT 走链接器的未定义符号解析，**两边共用的只有 `rua_codegen::HELPERS` 这一张名字表**。名字不带前缀时，AOT 产物一进全局符号空间就可能撞上别人。

2.4 **入口表是一段数据，不是一串注册调用。** `.o` 里导出 `rua_aot_table`，布局 `[usize 长度][入口地址 × n]`，按**函数下标**排，`0` 表示"这个函数没编"。运行期只有一句 `Vm::install_natives(table)`。
   替代方案是让机器码在启动时回调 Rust 注册每个函数 —— 那要在 codegen 里额外生成调序代码，收益为零。

2.5 **不做逐句回落。** 支持面与成本模型（`can_compile`、`INLINE_PCT = 55`）与 JIT 完全同一份。没编的函数不是"残缺"，它直接由同一个 exe 里的解释器跑 —— 这才是"不能失败"的落地方式。

2.6 **壳现编。** 运行时（VM / 标准库 / 分配器）是 Rust，把 `.o` 与它链在一起是链接器的活，而"链哪个运行时、开哪些 feature"是 Cargo 的活。所以 `rua-aot` 生成一个二十行的宿主壳，用 `cargo rustc --bin rua-aot-app -- -C link-arg=app.o` 编出来。
   **代价写在这里**：AOT 工具所在机器要有 Rust 工具链。目标机器不需要。

2.7 **`is_pic` 按平台分。** Windows 的 PE 由链接器生成基址重定位，可以直接用绝对寻址 —— helper 调用是 `rel32` 直调，不绕 GOT；Linux / macOS 默认出 PIE，必须 PIC。这一条不是洁癖：实测浮点循环 0.85× → 1.15× 的差别就出在这层间接。

## 3. 实现要点

### 3.1 数据流

```
app.rua ──rua export──> app.ruab ──rua-aot──> app.o ──link──> app.exe
                                    │                          │
                          rua_codegen::emit            install_natives(table)
                          (ObjectModule)               + 解释器回落
```

`rua-aot` 三步：

1. `image::decode` 拿 `Unit`；
2. 逐函数 `can_compile` → 过了就 `emit(..., Linkage::Export, "rua_aot_fn_<i>")`；
3. 铺表 → `define_data` → `object.write()` → 落 `.o`。

### 3.2 表的布局

```
偏移 0        : u64       函数表长度 n
偏移 8 + 8*i  : *const u8  函数 i 的入口（0 = 没编）
```

表是 `Linkage::Export` 的**可写数据**，每个非零项是一条函数地址重定位（`declare_func_in_data` + `write_function_addr`）。选"数据符号"而不是"导出函数数组"是因为壳那边只需要一个地址，`extern "C" { static rua_aot_table: [usize; 0] }` 就能声明出来，不用为每个函数写一个 `extern fn`。

`Vm::install_natives` 把非零项 `transmute` 成 `Native = extern "C" fn(u64,u64,u64) -> u64`，塞进 `natives: Vec<Option<Native>>`；`jit_lookup` 先查这张表，再查 JIT 自己的表。AOT 装过之后 `n_jit_compiled` 一直是 0，所以"查表"的成本是"一次长度比较 + 一次数组读"。

### 3.3 壳

四段，全是常量，与具体项目无关（所以它是 `lib.rs` 里的一个 `const &str`）：

1. `include_bytes!("../app.ruab")` → `image::decode`；
2. `Vm::new()` + `std::install`；
3. `vm.install_natives(&raw const rua_aot_table as *const usize)`；
4. `vm.call(&unit, "<模块名>::main")`，出错就把 `RUNTIME` 那句文案原样打出去、退出码 1。

排障开关：`RUA_AOT_TRACE=1` 打印"装了几个 native 函数"，`RUA_AOT_TIME=1` 打印脚本执行耗时（与 `rua bench` 同口径，不含进程启动）。

### 3.4 浮点快路径（本轮顺带补的）

AOT 验收时发现浮点循环只有 0.85× —— 不是 AOT 的问题，是 codegen 里浮点一直走 helper：每条 `*`/`+` 都是一次 Rust 函数调用 + 参数搬运。补了两条快路径（**JIT 同时受益，因为共用 `emit`**）：

- `Add/Sub/Mul`：两个操作数标签都是 `Float` → 直接 `load F64` + `fadd/fsub/fmul` + 存回；
- 比较：`fcmp`（IEEE 语义与解释器那一次 `f64` 比较一致：`NaN` 比什么都不等）。

int 与 int 混算、`1 + 1.5` 这种混合运算仍然回 helper —— 那里的类型提升与错误文案是解释器那一份，不能在 codegen 里重新发明。

### 3.5 临时工程与并发

壳的工程固定在 `<temp>/rua-aot`：`.o` 的路径必须稳定，`-C link-arg` 才不用每次变，Cargo 的增量也才吃得到（第二次链接 ~1 s，第一次要编一遍运行时 10~20 s）。代价是同一时刻只能有一个构建 —— 进程内用一把 `Mutex` 挡住（并行跑测试就会串味：A 的产物变成 B 的程序），跨进程写进用法说明。

## 4. 验收

命令：

```text
rua export app.rua -o app.ruab
rua-aot stats app.ruab            # 哪些编、哪些不编、为什么
rua-aot build app.ruab -o app.exe
RUA_AOT_TRACE=1 app.exe           # 装了几个 native
```

**正确性**（`crates/rua-aot/tests/e2e.rs`，`--ignored`）：

- `aot_exe_matches_the_interpreter`：七行输出（int / 浮点 / 混合 / 比较 / 一元负 / 递归）与解释器**逐字一致**；同时断言 `RUA_AOT_TRACE` 报的个数 == 编译时编的个数 —— 否则"输出一样"可能只是解释器在跑，测试等于没测。
- `aot_exe_reports_the_same_runtime_error`：除零发生在**编译过的函数体内**，产物退出码 1、`stderr` 与解释器那句一字不差。
- 手工另验了整数溢出（`9223372036854775807 + 1`）：走的是 `slow` 分支 → `h_arith`，文案与解释器一致。

**性能**（release，只量脚本执行段，`best-of-9`，同机交替跑；本机 Defender 噪声 ±20%）：

| 负载 | 解释器 | AOT | 加速 |
| --- | --- | --- | --- |
| 整数循环 1e6（`s += i`） | 33.18 ms | 15.11 ms | **2.20×** |
| 浮点循环 5e5（`x = x*1.0000001 + 0.5`） | 26.82 ms | 23.25 ms | **1.15×**（补快路径前 0.85×） |
| 递归 `fib(24)` | 7.64 ms | 7.97 ms | 0.96×（噪声带内） |

`fib` 没吃到好处是意料之中，也印证了 ADR-046 的判据边界：每条指令后面跟着一次调用时，"把指令换成机器码"省下的分派，抵不过跨到 helper 再跨回来的成本。这一档的承诺是**对整数密集的函数有净收益**，不是"什么都快"。

体积（Windows x86_64）：

| 产物 | 大小 |
| --- | --- |
| `app.o`（三个函数的镜像，编 1 个） | 4 KB |
| `app.exe`（含解释器 + 标准库 + 机器码） | 471 KB |
| 对照：`rua.exe` 全功能 | 1.65 MB |

测试：默认 258 / `--features jit` 260 / `--features jit,jit-hooks` 262 全绿；AOT 两条 e2e 默认 `#[ignore]`（要真链接一次运行时），`cargo test -p rua-aot -- --ignored` 跑，2.6 s。

## 5. 五个坑

1. **`RUSTFLAGS` 会把 `link-arg` 带给所有依赖。** 第一版用它传 `.o`，结果连过程宏 dylib 都被要求链接它 → `LNK2001` 一次性报 16 个 helper 未定义。必须用 `cargo rustc --bin <壳> -- -C link-arg=...`，让参数只落到最终那次链接。
2. **`DataSource` 的 `write_function_addr` 是按偏移写，不是追加。** 表要先自己铺好 `8 * (1 + n)` 字节的零，再按 `8 * (1 + idx)` 写重定位；照"一次 append 一项"的直觉写，重定位会全落在 0 偏移上。
3. **改 helper 名字时漏了两处。** `emit` 里大部分 helper 调用走 `hcall!("...")` 宏，另有 `hrefs["h_stack_ptr"]` / `hrefs["h_steps"]` 是**直接下标**。名字改成 `rua_h_*` 后这两处没有编译错误（`HashMap` 的 `Index` 是运行期 panic），第一次 AOT 构建就死在 `no entry found for key`。教训：字符串键的"表"要把键收成一个常量，别让字面量散在宏内外。
4. **固定临时工程 + 并行测试 = 产物串味。** 两条 e2e 同时跑，A 的 `.o` 被 B 覆盖，`aot_exe_reports_the_same_runtime_error` 拿到的其实是"另一条用例的程序"，症状是"该空的 stdout 有七行输出"。加进程内锁后消失。
5. **`is_pic = true` 在 Windows 上是白付一层 GOT。** 浮点这种"每条算术都要调 helper"的负载，差别能到 30%。

## 6. 未覆盖

- **要 Rust 工具链。** `rua-aot` 自己调 `cargo rustc`；目标机器不需要，但构建机需要。想彻底摆脱，得自己驱动链接器（`cc`/`link.exe`）并把运行时预编成静态库，那是另一件事。
- **只能出本平台。** `cranelift_native` 给的是本机 ISA；交叉编译需要目标平台的 ISA + 目标平台的链接器，四平台矩阵（Linux / Windows / macOS）这一轮没做。
- **没有跨函数优化。** 每个函数单独编，不做内联、不做 LTO、不做跨函数寄存器分配。`rua-aot` 也没接 `-g`（没有 DWARF，崩了只有地址）。
- **位运算 / 取余 / 浮点除仍走 helper**（语义与错误文案在那）。
- **wasm 目标没有 AOT**：Cranelift 的 object 后端能出 wasm 模块，但这一轮没接。
- **没有类型特化。** ADR-040 的类型反馈旁表没有参与 AOT —— `others/Rua-讨论-AOT特化按match分支展开.md` 里那条路（按 `match` 分支展开 + 去装箱）仍然没走。
- **粒度是函数。** 一个函数要么整编要么不编；没有"部分函数编译"。
