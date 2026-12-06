# Rua ADR-069：`c_function(...)` 注释类型 —— C 函数指针怎么进类型系统

> 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI（`c_function` 类型随之消失，`function(...)` 保留）
> 修订：类型层由 [ADR-073](Rua-ADR-073-断言与真类型.md) 改形 —— `c_function(...)` 独立成
> `Ty::CFunc`，号 `0x10d`，`FnTy.is_extern` 已删除（原因见 073 §2：它让
> `f as function` 为真，与本文 §4 的"互不相容"冲突）。
> 日期：2026-12-06
> 关联：ADR-020（函数类型形状）、ADR-065（`Wire`）、ADR-066（线程池）、`ctypes-model.md`

---

## 1. 要解决的问题

`ctypes` 的基本动作是"拿一个符号，然后调它"：

```rua
let lib = ctypes::load("kernel32.dll");
let sleep: c_function(c_int) -> c_int = ctypes::symbol(lib, "Sleep");
sleep(10);
```

这里最难的不是 `dlopen`，是**第二行的类型怎么写**。语言已经有 `function(int) -> int`
（ADR-020），但 C 函数指针和 Rua 函数值不是一回事：

| | Rua 函数值 | C 函数指针 |
| --- | --- | --- |
| 怎么调 | 走 VM 的 `call` | 直接 `call` 进机器码，参数按 ABI 摆寄存器 |
| 能不能跨线程 | 能（`thread::spawn`，靠 `Wire`） | **不能**：地址只在当前进程有效，而且 `Arc<Unit>` 那套上下文在 C 里不存在 |
| 能不能 `await` | 能（返回 `Future` 的才可等） | 不能：同步进同步出 |
| 参数类型名 | Rua 类型 | C 标量（宽度与平台相关） |

所以不能直接借用 `function(...)`：那等于允许把 C 指针交给 `thread::spawn`，
worker 线程拿着一个裸地址去调——轻则崩，重则踩别的东西。

## 2. 决定：同一个 `Ty::Func`，加一位 `is_extern`

不新开 `Ty::Extern(...)` 变体，而是在已有的 `FnTy` 上加一位：

```rust
pub struct FnTy {
    pub params: Vec<Ty>,
    pub ret: Box<Ty>,
    pub is_async: bool,
    pub is_extern: bool,   // ← 新增
}
```

理由：**调用点的检查一模一样**（实参个数、按位置比类型、返回类型），只是"能不能
换身份"的规矩不同。开新变体等于把 `Ty::Func` 的调用检查、显示、`compatible` 三处
全部复制一遍，而它们 95% 的代码是共同的。`is_async` 已经是这个先例：它也是
"同一个函数形状，只在调用点改语义"。

`is_extern` 影响三处：

1. **`compatible`**：`c_function(...)` 与 `function(...)` 互不兼容，且**不给**
   "一边没形状就放行"的后门（`f: function` 可能被 spawn，C 指针过不去）。
2. **显示**：诊断里印 `c_function(int) -> int`，不印成 `function`。
3. （待做）**`await`**：`await` 一个 `c_function` 值要报错 —— 现在它压根不是
   `Future`，`await` 的检查本来就会拦住，所以这条是"顺带成立"。

只写 `c_function` 不带形状也能过（`Ty::Func(None)`），和 `function` 一样表示
"只知道是个函数值"。这种情况丢了 `is_extern` 位，是**故意的**：没写形状就没有
契约，写形状才谈得上"按 C 的规矩来"。

## 3. C 标量名：塌到 Rua 的标量，不新开类型

`c_int` / `c_long` / `c_size_t` / `c_char` / `c_string` / `c_ptr` / `c_void` /
`c_float` / `c_double` 这些名字**语言认**，但静态检查时一律塌到已有的 `Ty`：

| 写的名字 | 静态类型 | 含义 |
| --- | --- | --- |
| `c_int` / `c_uint` / `c_long` / `c_ulong` / `c_size_t` / `c_char` / `c_ptr` | `int` | 整数；宽度由名字本身表达，调用点按名字取值并查越界 |
| `c_float` / `c_double` | `float` | 浮点 |
| `c_string` | `string` | `const char*` / 可写缓冲（由 `buffer` 给） |
| `c_void` | `None` | 不返回值 |

为什么不开 `Ty::CInt` 一族：**语言里只有一个整数类型**，而"隐式转换规则"在只有一个
整数类型时根本不存在——不存在的东西不需要立法。`ctypes-model.md` 里"不做隐式转换、
`c_int` 越界编译期报错"这两条要求，靠"名字不同 → 宽度不同 → 运行期按名字取值并查
范围"就满足了，不需要类型系统多一层。

代价：`fn f(x: c_int)` 在 `c_function` 之外也能写，且被当成普通 `int`。接受——
它没有别的含义，写成这样不会让人误解成"这是个 C 函数参数"。

## 4. 宿主声明的类型串也得能写这个形状

`ctypes::symbol` 是宿主函数，它的返回类型要写成
`"c_function(c_int, c_string) -> c_int"`。`declare_host_fn_full` 的类型串以前只认
`array<int>` 这种，函数类型直接放弃（→ `any`）。现在多认一支：

```
c_function( <类型>, ... ) [-> <类型>]
function(  <类型>, ... ) [-> <类型>]
```

写不出这个形状，`symbol` 的返回就只能标 `any`，调用点的实参检查全丢 —— 那正是
这条 ADR 想保住的东西。

## 5. 还没做的：运行期签名从哪来

现在是**两个来源**：

- 注释里写 `c_function(c_int, c_string) -> c_int`：管 Rua 侧的静态检查；
- 调用 `ctypes::symbol(lib, "Name", "i32(i32,cstring)")` 时给一个运行期签名字符串：
  管真正的封送（`i32` 取低 32 位、`cstring` 走 NUL 结尾缓冲）。

两份可以不一致，不一致就在调的那一刻崩。这是**明确接受的**（用户拍板）：
AOT 产物也一样只能到运行期才发现。要消灭这个分叉得让 `symbol` 看见注释，
那需要"注解进 IR"，不值得。

顺带定下：**调用点不做"参数默认/隐式转换"**，`c_int` 位置给 `int` 以外的值
静态就报；运行期再按宽度查一次越界。

## 6. 已实现的部分（本轮）

- `FnTy.is_extern` + 全部构造点；`Ty::from_name` 认 `c_function` 与 C 标量名；
- parser：`c_function(...)` 与 `function(...)` 走同一条形状解析；
- `TyRef::from_ref` / `resolve_depth` 按名字决定 `is_extern`；
- `compatible`：extern 与非 extern 不互认；显示印 `c_function(...)`；
- `check_type_ref`：函数类型的形状要递归检查（`c_int` 拼错在这里就报，不留到调用点）；
- `type_ref_from_str`（宿主声明）：认 `c_function(...) -> T`。

测试：`crates/rua-analysis/tests/types.rs` 4 条（形状显示、extern 与 Rua 函数互不
兼容、C 标量名是别名而非新类型、调用点查个数与返回），`crates/rua/tests/ctypes_type.rs`
3 条（宿主类型串能解析、调用点被检查、C 指针不能当 `function`）。

## 7. 下一步（不在本条）

1. `Kind::Bytes = 12`：`ctypes::buffer(n)` 的内存走 GC 对象，GC 不扫描其内容；
2. `std.ctypes` 模块：`load`（进程级句柄表，**绝不进 arena**）、`symbol`、`call`、
   `buffer` 的 `read`/`write`；
3. 平台绑定：`LoadLibraryW` / `GetProcAddress`（Win）、`dlopen` / `dlsym`（unix），不引外部 crate；
4. AOT：通用调用桩，v1 限参数 ≤ 4、不支持浮点参数与结构体按值；
5. `unsafe { }` 块与"只留两个 unsafe 入口"：本 ADR **不需要**它，等真要收紧权限时再说。