# ADR-077：删掉运行期 C ABI —— 脚本不再 `dlopen`，能力只从宿主来

- 状态：已落地
- 日期：2026-12-06
- 关联：[ADR-069](Rua-ADR-069-c_function注释类型.md) ~ [ADR-076](Rua-ADR-076-外部地址.md)（全部由本篇结清）、[ADR-003](Rua-ADR-003-标准库.md) §5（`std.ffi` 可选模块）、[ADR-002](Rua-ADR-002-地基.md)（沙箱前提）

## 1. 问题

ADR-076 之后 `fopen` → `fputs` → `fclose` 在解释器与 AOT 下都跑通了，`std.ctypes` 看上去"能用了一半"。但剩下那一半不是边角：

- **浮点参数**：SysV / Win64 的浮点走 XMM，调用桩现在写死四个整数寄存器，`sqrt(2.0)` 连试都试不了；
- **变参**：`printf` 那类要 `AL` 里放向量个数，与定参是两套入口；
- **回调**：C 调 Rua 要蹦床 + 重入 Vm + `catch_unwind`，这是控制反转，不是地址搬运；
- **字符串所有权**：C 返回的 `char*` 要读回来（`read_cstr`），谁负责释放、多长、编码是什么；
- **结构体按值**：布局表只解决"字段在哪"，不解决"整个结构体塞进寄存器"的 ABI 分类（SSE / INTEGER / MEMORY）。

也就是说：继续补，补完也只是"能调更多函数"的 C ABI 子集，而不是完整的 C ABI。

## 2. 选项

**A. 继续补完**。估 2000~3000 行（浮点桩、变参入口、蹦床、`read_cstr`、按值传参的 ABI 分类），外加 `Value` / `Kind` / `Ty` / `Wire` / `BUILTIN_METHODS` / `emit` 反查六个地方每次都要同步的 `match`。

**B. 冻结在现状**。只支持"≤ 4 个整数或 `cstring` 参数、整数或 `ptr` 返回"。文档写清楚边界，不再投入。

**C. 整个删掉**。不做运行期 C ABI，脚本侧完全没有"加载动态库 / 调符号 / 摆内存"的能力。

## 3. 选 C

### 3.1 理由一：与定位直接冲突

Rua 的定位是**嵌入式脚本**：能力由宿主授予，脚本不该自己去拿宿主没给的东西。`ctypes::load(path)` 恰恰是"脚本自己 `dlopen` 任意库"——路径由脚本给，库由操作系统加载，符号由脚本按名字取，然后按脚本写的签名跳过去。这一条把宿主的授权模型整个绕过去了：宿主注册了十个函数，脚本却能调 `libc` 里任何一个。

`doc/05-能力边界.md` 自己在"沙箱"一节里写着"没有路径沙箱"。把 `ctypes` 留在里面，等于在"能力边界"文档里挂一个通向边界的洞。

B 选项（冻结现状）同样有这个洞，只是洞小一点——`memset` / `memcpy` / `qsort` 已经能调，理论上 `system()` 也能调（只要签名写得对）。这不是"少一个功能"，是"多一个不受控的通道"。

### 3.2 理由二：收益与成本不对称

删掉的量（`git diff --stat`，21 个文件）：

| 项目 | 规模 |
|---|---|
| 五个文件整体删除（`std/ctypes.rua`、`rua-std/src/ctypes.rs`、`rua-vm/src/native.rs`、`rua-vm/src/layout.rs`、`tests/ctypes.rs`） | 2276 行 |
| `rua-vm/src/lib.rs`（`call_cfunc` 整段、GC 的 `Bytes`/`CPtr` 分支、`host_bytes_*`、`render_at`、`is_of_type` 的 `0x110`、`want_name`、`builtin_type_name`） | 368 行 |
| `rua-core`（`Value` 五个变体、`Kind` 五个编号、载荷结构体） | 121 行 |
| 静态检查（`Ty` 四个变体、`compatible` 的六条规则、`type_id` 四个分支、`cast_check` 的 `c_string` 拒绝、`check_value` 的 `any → c_ptr` 后门、`from_name` 的九个名字、`is_builtin_type`、struct 字段规则、解析器与 `type_ref_from_str` 的 `c_function`） | 约 200 行 |
| 合计 | **3199 删 / 29 增** |

留下来的是 C 边界的 UB 面：变参、按值结构体、字符串所有权、回调重入。这些每一处都是"错了不报错，只是结果不对"的那类。

### 3.3 理由三：已有替代，而且更好

宿主写 `extern "C"` 包装，用 `register` / `declare_host_fn_full` 注册：

```rust
extern "C" { fn strlen(p: *const u8) -> usize; }
vm.register("len_of", 1, |_vm, args| { /* … */ });
```

三条好处是运行期 `ctypes` 给不了的：

1. **签名是 Rust 类型**：参数个数、宽度、指针来源在编译期就定了，不需要一串运行期签名字符串；
2. **链接期确定**：库在构建时就链进来，不存在"运行时找不到库"这条路；
3. **能力可见**：宿主注册了什么，脚本就能调什么，`HostDecl` 表就是白名单。

代价是"接一个新库要写 Rust"。但这是嵌入式脚本的正常形态 —— 宿主要为自己的能力负责。

### 3.4 理由四："后半段补不平"是判断，不是借口

浮点桩、变参、回调三件各有独立的坑：XMM 寄存器分配与 Win64 的影子空间、变参入口要 `AL`、回调要蹦床 + 重入 + 栈切换。三件都补完，得到的仍然不是"C ABI"，而是"能调的家庭里再大一点"。ROI 上算不过来：真正的长尾（`sqlite3` 的 `sqlite3_bind_*` 十几个变体、`curl` 的 `setopt` 变参）恰好都落在最难的几件上。

## 4. 删了什么

一张表，按层：

| 层 | 删除的东西 |
|---|---|
| 运行期值 | `Value::{CFunc, Bytes, Layout, CPtr, ExtPtr}`；`Kind::{CFunc=12, Bytes=13, Layout=14, CPtr=15, ExtPtr=16}`；`CFuncRef` / `LayoutRef` / `CPtrRef` 三个载荷结构体 |
| 静态类型 | `Ty::{Bytes, CStr, Layout, CPtr(Option<Box<FnTy>>)}`；`from_name` 的 `bytes` / `layout` / `c_*` / `c_string` / `c_ptr` / `c_function`；`is_builtin_type` 同名一族；`compatible` 的六条指针与 `c_string` 规则；`type_id` 的 `0x10d` / `0x10e` / `0x10f` / `0x110`；`cast_check` 的 `c_string` 拒绝；`check_value` 的 `any → c_ptr` 后门 |
| 语法 | 解析器里 `c_function(...)` 这一支（`function(...)` 保留） |
| 宿主面 | `host_bytes` / `host_bytes_len` / `host_bytes_slice` / `host_bytes_put` / `host_bytes_at` / `host_bytes_set` / `host_bytes_mut` / `bytes_ptr` / `cptr_addr` / `bytes_live` / `alloc_bytes`；`Vm.bytes` 这个 `Arena<Vec<u8>>` 字段；GC 里 `Bytes` / `CPtr` 的标记与清扫 |
| 内建方法 | `BUILTIN_METHODS` 里 `read` / `write` / `get` / `set` / `at` / `size` / `align` / `offset` / `fields` / `new` 十个预置符号；`method_fast` 对 `bytes` / `layout` 的分派 |
| 反查 | `Kind → Ty` 的 `Bytes` / `Layout` / `CPtr` / `ExtPtr` / `CFunc` 五条 |
| 诊断 | `builtin_type_name` 的 `c_function` / `c_ptr` / `bytes` / `layout`；`want_name`（C 签名诊断） |
| 模块与特性 | `rua-vm/src/native.rs`、`rua-vm/src/layout.rs`、`rua-std/src/ctypes.rs`、`std/ctypes.rua`、`Cargo.toml` 里的 `ctypes` feature（三处）、AOT 壳模板里的 `"ctypes"` |
| 测试 | `tests/ctypes.rs`（814 行）、`tests/ctypes_type.rs`（97 行）、`rua-analysis/tests/types.rs` 尾部一段（63 行） |

### 4.1 编号不重排

`Kind` 的 12~16 留空，后面的编号不动。理由：判别编号是**字节码镜像与 profile 旁表的约定**，重排等于让新旧产物对不上；而且重排会顺手改掉 `Kind::from_u8` 的语义，那是一个只在 profile 解码时才暴露的静默错误（ADR-076 已经踩过一次：`15 => CPtr` 漏了，不编译报错，只是 profile 静默返回 `None`）。

`None` 之外剩下的 `0..=11` 与原值一致，`from_u8` 对 12~16 返回 `None`。

### 4.2 保留的东西

- **`function(...)` 形状**（ADR-020）：`Ty::Func(Option<Box<FnTy>>)`、调用点的实参检查、宿主声明的 `"function(int) -> int"` 类型串。这一支与 C 无关，闭包/回调/`array.map` 都要它。
- **`is_of_type` 的一处判定**（ADR-073）：把断言收成一个函数，这一条与 C 无关，是通用教训。
- **`Value` 16 字节、`#[repr(C, u8)]`**：JIT/AOT 按 `slot * 16` 寻址，这条是 ABI 契约。

## 5. 代价

- **脚本里"写个插件调第三方库"的场景没了**。要接一个新库，得回到 Rust 侧写包装并注册。这是有意的：能力由宿主授予，宿主就得为它写代码。
- **ADR-070 ~ ADR-076 全部作废**（不是推翻某一节，是整个方向被撤掉）。它们按规矩保留并标注"⚠️ 已废弃"，因为里面的**判断过程**仍有价值：
  - "指针该有几个类型"（074）→ 结论仍成立：一个地址不该因为你描述它的方式变成两种东西；
  - "外部地址不能退成 `int`"（076）→ 结论仍成立：`int` 分不清地址与数字，静默截断到 32 位；
  - "`qsort` + `strcmp` 那个坑"（075）→ 通用教训：C 的 `char**` 与 `char*` 在类型系统里都是"指针"，签名写错时结果取决于地址低字节；
  - "断言收一处"（073）→ 直接留在了代码里。
- **三个用户草稿**（`ctypes-model.md`、`async-future-model.md`、`thread-pool-model.md`）里与 C ABI 有关的部分失去意义，前两份是否还归档为 ADR 由用户决定。

## 6. 什么情况下推翻

不是"以后想调 C 库了就复活 `ctypes`"。ADR-077 不排除的是**另一种形态**：宿主在编译期决定授予哪些符号，把这些符号的签名以 Rust 类型（或结构化的声明，不是运行期签名字符串）传给 Vm，脚本拿到的是"一张已经收窄过的符号表"，没有 `load(path)`，没有按名字自由取符号。

如果将来出现这种需求，应该新写一篇 ADR 讨论"宿主授予的 FFI 描述"，而不是把 `ctypes::load` 加回来 —— 两者的差别是"谁决定能调什么"，这正是本篇的核心。
