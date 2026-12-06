# ADR-076：外部地址 —— `c_ptr` 的第二种形态

- 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI
- 日期：2026-12-06
- 关联：[ADR-070](Rua-ADR-070-ctypes运行期.md)、[ADR-071](Rua-ADR-071-字节缓冲.md)、[ADR-074](Rua-ADR-074-指针只有一个类型.md)、[ADR-075](Rua-ADR-075-函数指针当指针传.md)

## 1. 背景

从 ADR-070 起，`CType::Ptr` 的返回值一直退成 `Value::Int`。ADR-074 把 `int` 挡在指针位置外面之后，C 返回的指针就再也传不回去了：

```rua
let fopen:  c_function(c_string, c_string) -> int = symbol(h, "fopen", "ptr(cstring,cstring)");
let fclose: c_function(c_ptr) -> c_int          = symbol(h, "fclose", "i32(ptr)");
fclose(fopen("x.txt", "w"));   // 编译期：期望 c_ptr，实际 int
```

这不是"少一个便利功能"。所有"打开句柄、再拿句柄继续调"的库都卡在这里：`sqlite3_open` → `prepare` → `step`、`curl_easy_init` → 全部 `setopt`、`getenv` / `strerror`。

## 2. 决定

加一个运行期形态，静态类型不变：

```rust
Kind::ExtPtr = 16
Value::ExtPtr(u64)          // 载荷就是那个 64 位地址
Ty::CPtr(None)              // 静态类型仍是 `c_ptr`
```

四种形态的分工，一张表说完：

| 值的形态 | 来自 | GC | 能 `as c_ptr` | 能 `as c_function(...)` |
|---|---|---|---|---|
| `CPtr` | `buf.at(off)` | 顺着它标缓冲 | 真 | 假 |
| `CFunc` | `symbol()` | 不管（登记表下标） | 真 | 真 |
| `ExtPtr` | C 的 `ptr` 返回值 | 不管（别人的内存） | 真 | 假 |
| 其它 | — | — | 假 | 假 |

落地时改了四处：

- `CType::Ptr` 的返回值从 `Value::Int(out as i64)` 改成 `Value::ExtPtr(out)`；
- `ptr` / `cstring` 参数位置收 `ExtPtr`，原样递出；
- `layout.set` 的 `ptr` 字段收 `ExtPtr`，直接写地址；
- `is_of_type` 的 `0x110` 联合从两个 kind 扩到三个。

`gc_ref()` 对 `ExtPtr` 返回 `None`（不是我们的堆），`Wire` 拒绝它（地址只在当前进程有意义），`bytes` 的 `read`/`write`/`set`/`len` 不认它（**我们不知道它有多长**），`as int` 仍然拒绝（ADR-074 关掉的口子不重开）。

## 3. 为什么不能靠"把 int 转成 ptr"

两条路都想过：

- **让 `int` 进指针位置**（ADR-071 的四组口子）：任何整数都能站到指针上，`memset(5, 0, 10)` 编译通过、运行崩。
- **`CType::Ptr` 返回 int，传参时"看着像地址就当地址"**：这是在值上猜类型，等于没有类型系统。

指针必须有自己的形态，否则"这是个地址"这件事在整条链上都是猜的。这也是为什么 `-> int` 这条写法本身就是错的：`int` 是 64 位有符号整数，指针是地址，语义不同；签名串写成 `i32(...)` 接指针，还会把地址**静默截断**（实测同一个 `fopen`：`ptr` 返回 140707223100048，`i32` 返回 -200484160）。

## 4. 顺手修掉一个已有的洞

写这个 ADR 时发现 `Kind::from_u8` 里漏了 `15 => Kind::CPtr`（ADR-074 加编号时没补上）。这类"编号表少了最后一项"的错**不编译报**，只会让 profile 旁表的解码与诊断输出静默返回 `None`。一并补了，同时补上 `16 => Kind::ExtPtr`。

## 5. 实测

- `fopen` → `fputs` → `fclose` 写出 `hello`，解释器与 AOT 都跑通；
- `print(f)` 给 `<c_ptr 0x7ff8f40cda90>`（外部地址印出来才有意义，它是唯一能拿去 C 那边核对的东西）；
- `f as int` 编译期拒（"`as` 一定失败"）；
- 外部地址穿过 200 次 `buffer` 分配与 GC 不崩（GC 扫到它既不标、也不报错）。

## 6. 边界

- **没有长度**。`buf.read/write/set/len` 一律拒。要从外部地址读内容，得等 `read_cstr`（还没做）。
- **不能跨线程**。`Wire` 拒。
- **释放归 C**。`fclose` / `free` 由脚本自己调，Rua 不管生命周期 —— 这与"谁拿着 `c_ptr`，谁负责让缓冲活着"是同一条规则的背面。

## 7. 落地

- `rua-core/src/value.rs`：`Kind::ExtPtr`、`Value::ExtPtr`、`from_u8` 两个编号。
- `rua-vm/src/lib.rs`：`is_of_type` 的 `0x110`、`call_cfunc` 的两个参数位置、`CType::Ptr` 返回值、`render_at`。
- `rua-vm/src/wire.rs`：拒绝 `ExtPtr`。
- `rua-compile/src/emit.rs`：`Kind::ExtPtr → Ty::CPtr(None)` 反查。
- `rua-std/src/ctypes.rs`：`layout.set` 的 `ptr` 字段。
- 测试：`a_pointer_from_c_can_be_passed_back`、`an_external_pointer_is_not_a_number`、
  `an_external_pointer_survives_a_gc`。
