# ADR-071：`bytes` —— 交给 C 的一块内存

> 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI（`bytes` 类型已移除）
> 关联：ADR-070（`std.ctypes` 运行期）、ADR-069（`c_function` 注释类型）、
> ADR-065（`Wire`）、ADR-067（GC 根）、`ctypes-model.md` §5

---

## 1. 这份文档要解决什么

`ctypes` 能调 `abs` 之后，第二件立刻会用到的能力是"给 C 一块内存让它写"：
`snprintf` 出文本、`gettimeofday` 填结构体、`sqlite3_open` 之后的语句缓冲、
`memcpy`、`read` 系统调用。

这一版加的只有一件事：**`ctypes::buffer(n)` 造一块带长度的内存，C 能写，脚本能读**。
不做结构体布局声明、不做回调、不做 C 保存指针的托管。

```rua
use std::ctypes;

let h = ctypes::load("msvcrt.dll") as int;

let buf: bytes = ctypes::buffer(64);
buf.write(0, "hello");                 // 5，缓冲初始全 0，后面自带 NUL

let memset: c_function(c_ptr, c_int, c_size_t) -> c_ptr
    = ctypes::symbol(h, "memset", "ptr(ptr,i32,size_t)");
memset(buf, 65, 8);                    // C 直接写进同一块内存

let strlen: c_function(c_string) -> c_size_t
    = ctypes::symbol(h, "strlen", "size_t(cstring)");
print(strlen(buf));                    // 8
print(buf.read(0, 8));                 // AAAAAAAA
```

---

## 2. 为什么是堆对象，不是登记表下标

`c_function` 走的是"进程级登记表 + u32 下标"（ADR-070 §3），因为它**不是数据**，
是"一段机器码在哪"，GC 不该管、也不该搬。

`bytes` 正好相反：**它就是数据**，而且长度由脚本定。两条路都不合用：

| 方案 | 为什么不行 |
| --- | --- |
| 登记表 + 下标（照抄 `CFuncRef`） | 表永不释放，脚本 allocate 一百万块就是一百万块常驻；GC 看不见它，等于把 `buffer` 变成显式泄漏 |
| arena（`ctypes-model.md` 里的"调用级 bump"） | arena 的价值在"每秒几十万次小分配、整批归还"；`buffer` 一个函数里就一两块、活得比调用长。硬绑在一起，两边都受牵制 |

所以走**第三条**：`Kind::Bytes` + `Arena<Vec<u8>>`，与 `string` / `array` 同一套 GC。
代价是 GC 的标记-清除表里多一列，收益是"没人指着的缓冲自己会消失"。

**地址稳定性**：`Arena` 只增槽不搬对象（ADR-014 的口径），所以缓冲活着的时候
`as_ptr()` 一直有效 —— 这正是能把它交给 C 的前提。

---

## 3. 值表示

```rust
Kind::Bytes = 13,
Value::Bytes(GcRef),          // → Arena<Vec<u8>>
```

- `gc_ref()` 认它（是堆对象）；
- GC 标记时**只看标记位、不往下扫**：`Vec<u8>` 里没有 `GcRef`，没有出边；
- 清除时与其它 arena 一样，按代际位回收；
- `print` 印 `<bytes 64>`，不印内容 —— 里面多半是二进制，要看内容有 `read` / `get`。

`Wire` 明确拒绝：

```
这个值不能跨线程：`bytes` —— 它是一块内存，别的线程拿到的是别人家的地址；要跨线程先拷成 string
```

理由和 `c_function` 同源（ADR-065），但结论不同：`c_function` 是**永远**过不去，
`bytes` 是"想过就先自己拷成 `string`（`read`）再传"。

---

## 4. 脚本侧的五个方法

| 方法 | 语义 |
| --- | --- |
| `b.len()` | 长度 |
| `b.read(off, n)` | 读 `n` 字节当文本：**到第一个 `\0` 为止**，非 UTF-8 换替换字符 |
| `b.write(off, s)` | 写 `s` 的字节，返回写了多少 |
| `b.get(off)` | 一个字节，`0..=255` |
| `b.set(off, v)` | 改一个字节，`v` 必须在 `0..=255` |

四条取舍：

1. **初始全 0**。C 那边最常见的期待是"写完一段字符串，后面自然有终止符"；
   全 0 分配让 `write(0, "hello")` 之后 `strlen` 就是 5，不用手动补 NUL。
2. **越界一律报错，不截断**。`b.write(2, "abc")`（长度 4）报
   `` `bytes.write` 越界：[2, 2+3) 超出长度 4 ``。只写进去半截是最难查的一类错 ——
   与 ADR-032「溢出必须报错」同一条口径。
3. **`read` 到 NUL 为止**。C 写进来的是 NUL 结尾的文本，后面那截是缓冲里上一轮
   的残留；原样吐出来只会误导人。要逐字节看结构体就用 `get`。
4. **非 UTF-8 用替换字符**，不报错。这块内存是 C 写的，脚本管不了它写了什么；
   报错等于让人无法查看一块半合法的缓冲。

**一次上限 64 MiB**（`BUFFER_LIMIT`），理由与 `string.repeat` 的 `REPEAT_LIMIT`
相同：`buffer(1 << 40)` 会先把进程吃掉再报错。更大的块在 C 侧分块，本来就是常规做法。

---

## 5. 封送：`c_ptr` / `c_string` 收 `bytes`

`Vm::call_cfunc` 直接认 `Value::Bytes`：

- `CType::Ptr` 位置：取 `as_ptr()` 塞进去；
- `CType::CStr` 位置：同上（脚本自己保证里面有终止符）。

不需要 `hold`、不需要复制：缓冲活在 GC 堆里，`Arena` 不搬对象，地址在调用期间是稳的。
这一点与 `string` 的 `cstring` 不同 —— 那个必须临时 `CString` 一份并且活到返回之后。

### 5.1 静态侧：`c_ptr` / `c_string` 不再塌到 `int` / `string`

ADR-069 的结论是"C 标量名塌到 Rua 标量"：`c_int` → `int`、`c_string` → `string`。
**这一条对这两个名字不成立**，因为它们各收两种 Rua 值：

| 名字 | 收 |
| --- | --- |
| `c_ptr` | `bytes` 缓冲，或 `int` 裸地址 |
| `c_string` | `string`，或 `bytes` |

塌成 `int` 的话 `memset(buf, 65, 8)` 在编译期就被拒 —— 而那正是 `buffer` 唯一的用法。
所以 `Ty` 里多两个变体 `CPtr` / `CStr`：

```rust
(Ty::CPtr, Ty::Bytes) | (Ty::Bytes, Ty::CPtr) => true,
(Ty::CPtr, Ty::Int)   | (Ty::Int, Ty::CPtr)   => true,
(Ty::CStr, Ty::Str)   | (Ty::Str, Ty::CStr)   => true,
(Ty::CStr, Ty::Bytes) | (Ty::Bytes, Ty::CStr) => true,
```

它们**没有自己的运行期判别值**（`type_id` 分别给 `int` / `string` 的号）：它们只是
"这个位置允许哪几种值"的静态说法，值本身仍是 `int` / `string` / `bytes`。

`bytes` 与 `string` 之间**不做隐式转换**：要当文本看得自己 `read`。理由与
"只有一个整数类型所以不存在隐式转换"同源 —— 能悄悄换一种表示的地方，
就一定会有人在没意识到的地方换。

---

## 6. 边界（写清楚，不假装以后变好）

- **C 写超了长度是 UB**。语言看不见 C 的指针算术：`memset(buf, 0, 1024)` 在一块
  64 字节的缓冲上，什么都没拦住。这是 ctypes 的固有代价，和"签名抄错就是 UB"
  是同一条（ADR-070 §3）。
- **C 保存了指针**（`sqlite3_create_function` 的 `pArg`、`CURLOPT_WRITEDATA`）：
  这一版没有 `keep_alive` / `leak`，缓冲被 GC 收掉之后 C 手里就是悬垂指针。
  用法上只能"保证调用期间有一个脚本变量指着它"。
- **没有 `read_i32` / `write_i32`**：端序与对齐规则是平台的事，一旦给了就再也改不了
  语义。结构体先在脚本里用 `get` / `set` 手工拼，等有了真正的布局声明再说。

---

## 7. 顺手修的两个编号错误

改 `bytes` 时要给 `Ty` 加 `type_id`，顺手看到两处：

1. **`Ty::Future` 的号写成了 `BUILTIN + 11`**（= `0x10b`），而 `0x101 + Kind::Future`
   是 `0x10c`；`0x10b` 是 `type` 的号。于是 `Op::CheckType` 拿 `Future` 的号去比，
   **永远不相等**（`type` 那个号也被 `Ty::Type` 漏成了 `0`）。改成 `+12` 并补上
   `Ty::Type => +11`。
2. `builtin_type_name` 缺 `0x10d`，`print` 一个 `c_function` 值在错误文案里会显示 `?`。
   补成 `"c_function"`。

内建编号的公式只有一条：`0x101 + Kind`。任何"差不多"的写法都是 bug。

---

## 8. 明确不做

| 方向 | 原因 |
| --- | --- |
| 结构体布局声明（`struct { int a; char b; }`） | 对齐、平台差异、嵌套；先用 `buffer` + 手工偏移 |
| `keep_alive` / `leak`（C 存指针的托管） | 要设计"谁负责放"，与 GC 的根集耦合，单独立项 |
| 回调（C 调 Rua） | 要把 Rua 闭包变成 C 指针，涉及 `Vm` 重入与根登记 |
| 缓冲自动扩容 | `buffer` 长度就是给 C 的承诺；变了 C 那边的指针就悬空 |
| `read_i32` / `write_i32` 等便利方法 | 端序与对齐一拍定死；等结构体那一版一起做 |
| 把 `bytes` 直接当 `string` 用 | 隐式转换一律不做 |

---

## 9. 落点

| 位置 | 改动 |
| --- | --- |
| `rua-core/src/value.rs` | `Kind::Bytes = 13`、`Value::Bytes(GcRef)`、`gc_ref` / `is_heap` |
| `rua-vm/src/lib.rs` | `bytes: Arena<Vec<u8>>`、GC 标记/清除、`host_bytes*` 五个口子、`method_fast` 分派 `"bytes"`、`call_cfunc` 认 `Bytes`、`render_at` |
| `rua-vm/src/wire.rs` | 拒绝 `Bytes`（文案指向"先拷成 string"） |
| `rua-analysis` | `Ty::Bytes` / `Ty::CPtr` / `Ty::CStr`、`compatible` 四组、`type_id`、`builtin_ty_name` |
| `rua-compile` | `BUILTIN_METHODS` 加 `read` / `write` / `get` / `set`；`kind_of_ty` / `ty_of_kind` 认 `Bytes` |
| `rua-std/src/ctypes.rs` | `__std_ctypes_buffer` + 五个 `__std_bytes_*`、`method_of`、`declare` 里的方法签名 |
| `std/ctypes.rua` | `pub fn buffer(n: int) -> bytes` |

---

## 10. 测试

`crates/rua/tests/ctypes.rs` 7 条（连同 ADR-070 的 6 条共 13）：

1. `c_writes_into_a_buffer` —— `memset` 写进去、`strlen` 读到 8、`get` / `set` / `read` 全对；
2. `an_out_of_range_write_is_caught` —— 越界报错带长度；
3. `a_one_byte_set_takes_a_byte` —— `set(0, 300)` 报 `0..=255`；
4. `a_buffer_is_not_a_string` —— 静态报"期望 string，实际 bytes"；
5. `a_buffer_cannot_cross_threads` —— `Wire` 拒绝；
6. `a_dropped_buffer_is_collected` —— 50 轮分配之后只剩一个死槽；
7. （ADR-070 那条）`the_annotation_checks_the_call_site`。

手工验证：`rua run` 与 `rua export` + `rua-aot build` 的产物输出逐行一致
（64 / 5 / hello / 0 / AAAAAAAA / 8 / 66 / BA / `<bytes 64>`）。
