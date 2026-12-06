# Rua ADR-070：`std.ctypes` 的运行期 —— 指针值、调用桩、封送

> 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI（`std.ctypes` 已移除）
> 日期：2026-12-06
> 关联：ADR-069（`c_function` 注释类型）、ADR-065（`Wire`）、`ctypes-model.md`

---

## 1. 范围

这一条只做三件事：**加载库**、**取符号**、**按签名调**。

```rua
use std::ctypes;

let h = ctypes::load("msvcrt.dll") as int;
let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
print(abs(-7));            // 7
```

不做（与 `ctypes-model.md` 一致）：结构体布局（已由 ADR-072 单独立项）、
回调（C 调 Rua）、`free` / `dlclose`、自动推签名、浮点参数。

## 2. 值怎么表示：`Kind::CFunc = 12` + 登记号

`Value` 是 16 字节的 `#[repr(C, u8)]`，槽位布局是 AOT/JIT 的 ABI（ADR-046/047），
所以"加一种值"等于动最底层：

```rust
pub enum Value { /* ... */ CFunc(CFuncRef) }   // CFuncRef(u32)
```

载荷是**进程级登记表的下标**，不是地址：

- 地址不该出现在脚本能看见的地方（`print(f)` 印出来是 `<c_function#0>`，不是 `0x7ff...`）；
- 载荷保持"纯数字"这件事让 GC 完全不用管它 —— 它不像 `GcRef` 那样指向堆，
  `gc_ref()` 对它返回 `None`，扫描时什么都不做；
- 但它**不能过 `Wire`**（ADR-065）：裸地址只在当前进程有效，扔给池线程去调
  等于拿着别人的地址跑机器码。`to_wire` 对它明确报错。

登记表在 `rua-vm::native`，不是 `rua-std`：VM 才是执行调用的一方，依赖方向
决定了表必须住在下面。同一地址 + 同一签名重复登记复用旧号（`symbol` 常写在
循环里）。

## 3. 调用桩：一条 `extern "C" fn(u64×4) -> u64` 就够

x64 的整数/指针参数全走整数寄存器（Win64 是 RCX/RDX/R8/R9，SysV 是
RDI/RSI/RDX/RCX/R8/R9），**前四个整数的摆放与参数个数无关**；被调方少收几个，
多传的寄存器被忽略。所以 arity ≤ 4 的纯整数调用可以共用同一条桩：

```rust
let f: unsafe extern "C" fn(u64, u64, u64, u64) -> u64 = transmute(addr);
f(a0, a1, a2, a3)
```

这条决定的直接后果，全部写进 `std/ctypes.rua` 的注释：

- **参数 ≤ 4**，多了报错；
- **没有浮点**：`f64` 走 XMM，混排要按位置换桩，那是另一条路（`CType::Float`
  解析得出来，调用点明确拒绝）；
- **返回 `cstring` 不做**：那块内存归谁释放说不清；
- 结构体按值不做（同一个理由：要 ABI 布局表）。

## 4. 封送规则

| 签名里的 | 脚本给什么 | 怎么摊 | 回来怎么读 |
| --- | --- | --- | --- |
| `void` | — | — | `None` |
| `i32`（`c_int`） | `int`，必须装得进 32 位 | 低 32 位 | **按符号位**收窄：`out as u32 as i32` |
| `u32` | `int`，必须非负且装得进 32 位 | 低 32 位 | 零扩展 |
| `i64` / `u64` / `ptr` | `int` | 原样 | 原样（`u64` 超过 `i63` 会按补码显示成负数，接受） |
| `cstring` | `string` | 临时 `CString`，指针递过去 | 不支持返回 |

两条细节值得单说：

1. **越界在调之前查**。`c_int` 位置给 `3000000000`，静态查不出来（Rua 只有一个
   `int`），截断成 `-1294967296` 就是静默算错 —— 所以 `call_cfunc` 里显式比
   范围，报"第 N 个参数越界"。
2. **缓冲必须活到调用返回**。`CString` 的指针递给 C 之后，Rust 这边的所有权
   必须撑住：`hold: Vec<CString>` 在 `call_addr` 之后才 `drop`。这是这条路上
   唯一需要小心所有权的地方。

## 5. 内存与生命周期

三块分开算（`ctypes-model.md` §3 的口径）：

| 东西 | 生命周期 | 归谁 |
| --- | --- | --- |
| 库句柄 | 进程级，永不释放 | `ctypes` 模块的全局表（`Vec<usize>`） |
| 函数指针 | 进程级，登记后不撤销 | `rua-vm::native` 的全局表 |
| 封送缓冲 | 调用级 | 调用栈上的 `Vec<CString>`，返回即丢 |
| `buffer(n)` | `GcRef`（`Kind::Bytes`） | ADR-071 |

"永不释放"是**故意的**：`FreeLibrary` / `dlclose` 会让已经发出去的指针悬空，
而脚本手里的值没有任何机制知道"这张库没了"。热重载那套东西不在这一版
（`ctypes-model.md` 的"明确不做"）。

## 6. 两处签名，以及一处为它开的口子

`symbol(lib, "Name", "i32(i32)")` 的第三个参数是运行期签名，管封送；
`let f: c_function(c_int) -> c_int` 的注释管静态检查（ADR-069）。两份可以不一致，
不一致就在调的那一刻崩 —— 用户拍板接受，AOT 产物同样只能到运行期才发现。

为了让这个写法不啰嗦，语言里开了一个**窄口子**：`any` 赋给 `c_function(...)`
标注的变量不再要求 `as` 断言。理由：`symbol` 的返回只能是 `any`（签名是运行期
字符串，宿主编不出静态形状），而那句 `as c_function(...)` 只是把同一份类型
抄第二遍，抄错了还没人查。防线留在调用点：个数、类型、越界都在那里报。

同时 `Ty::Func` 的编号不区分 extern，所以 `CheckType`（标注的运行期兜底）与
`IsType`（`as` 的断言）都要认 `Kind::CFunc` 为 `function` 那一槽，否则
"标注是 function，实际是 #…" 会误报。

## 7. `op_call_dyn` 多了一个返回值

原来它返回 `Result<(), _>`：要么压帧成功，要么报错。外部函数**不压帧**——
它不在 `unit.functions` 里，返回值直接写进调用点的槽。而 JIT/AOT 的助手
（`rua_h_call_dyn`）假定"`op_call_dyn` 之后一定有一帧在跑"，于是会接着
`execute` 一帧不存在的帧，把上一帧的尾声当结果交出来（实测 `abs(-7)` 得 1）。

改成 `Result<bool, _>`：`true` = 压了帧，`false` = 值已经在槽里。
解释器忽略返回值；机器码那条遇到 `false` 直接 `okptr` 返回。
**这是本轮唯一的"改既有接口"**，改的理由是"不压帧的调用"这个概念原来不存在。

## 8. AOT

AOT 壳的 `Cargo.toml` 里 `rua` 的 feature 从 `["io", "aot"]` 加到
`["io", "ctypes", "aot"]` —— 与 CLI 对齐，否则镜像里 `std.ctypes::load` 那一段
在产物里"没有注册"。

外部调用在 AOT 里走的是 `rua_h_call_dyn` → `op_call_dyn` → `call_cfunc` 这条
同一份实现，所以语义与解释器一致（实测 `abs(-7)` 两边都是 7）。
`can_compile` 不特殊对待外部调用：`main` 照样编成机器码，调用时落到宿主函数。

## 9. 不做

- `buffer(n)` / 字节读写：由 ADR-071 落地（`Kind::Bytes`）；
- 回调（把 Rua 函数塞进 C，那要 `extern "C"` 的蹦床 + 查表）；
- 结构体按值、联合体、位域：要 ABI 布局表；
- 浮点参数与返回（见 §3）；
- `free` / `dlclose` / 热重载（见 §5）；
- `unsafe { }` 块：这一版不引入这个关键字，授权粒度由 feature 决定。

## 10. 测试

`crates/rua/tests/ctypes.rs`（`ctypes` feature 关时整文件不编译），6 条：

1. `calls_into_the_c_runtime` —— `abs(-7)=7`、`abs(7)=7`、`strlen("hello")=5`、
   `strlen("")=0`（整数与 `cstring` 两种封送都对）；
2. `a_missing_library_gives_none` —— 库不在给 `None`，不抛；
3. `a_missing_symbol_says_so` —— 符号不在库里报得出来；
4. `a_bad_signature_is_rejected_before_any_call` —— 签名串写歪在 `symbol` 就报，
   不带病登记；
5. `an_out_of_range_c_int_is_caught_before_the_call` —— `3e9` 装不进 `c_int`；
6. `a_c_function_cannot_cross_threads` —— `to_wire` 拒绝 `CFunc`。

静态侧（`crates/rua-analysis/tests/types.rs` + `crates/rua/tests/ctypes_type.rs`）：
个数、参数类型、返回类型、`c_function` 与 `function` 不互认。

AOT 侧：`$env:TEMP\ct3.rua`（`abs(-7)`）经 `rua export` + `rua-aot build` 跑出 7，
与解释器一致。