# ADR-074：指针只有一个类型 —— `c_ptr` 与 `c_function(...)` 是同一个东西的两个拼写

- 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI
- 日期：2026-12-06
- 关联：[ADR-069](Rua-ADR-069-c_function注释类型.md)、[ADR-070](Rua-ADR-070-ctypes运行期.md)、[ADR-071](Rua-ADR-071-字节缓冲.md)、[ADR-072](Rua-ADR-072-结构体布局.md)、[ADR-073](Rua-ADR-073-断言与真类型.md)

## 1. 背景

ADR-073 把 `c_ptr` 定成"位置谓词、无运行期形态"，`c_function(...)` 定成独立类型
（号 `0x10d`）。这样能用，但用户连问三句，问出了一个更简单的事实：

1. **"`sprintf`、`printf` 我没有变参吧"** —— 没有。`Sig::parse` 不认 `...`，调用桩
   固定四张整数槽，超过四个参数在 `symbol` 阶段就被拒。所以"必须能声明一个不定长
   形状"这个支撑独立类型的理由不成立。
2. **"谁要用 `keep_alive`"** —— 用户裁决不做。指针要么自己拿住缓冲，要么由 GC 的
   保守标记兜住；一个"告诉 C 我保证不释放"的 API 在这里只是给脚本多一个必须记的约定。
3. **"原来有 `c_ptr` 啊，那 `c_function(c_int, c_int) -> void` 注释也不需要了"** ——
   顺着这句追下去，得到的结论不是"删掉注释"，而是：`c_function(...)` 不是另一种值，
   它是"带形状的 `c_ptr`"。

## 2. 决定

**一个类型，两个拼写。**

```rust
Ty::CPtr(Option<Box<FnTy>>)   // None → `c_ptr`；Some → `c_function(...)`
```

- 静态上唯一的区别是"知不知道自己能按什么形状调"。
- 运行期 `Kind::CPtr = 15` / `Value::CPtr(CPtrRef)` 覆盖**所有指针**；
  `Kind::CFunc = 12` 保留，因为"能跳的代码"是一种有运行时形态的指针
  （进程级登记表下标，ADR-070）。
- `bytes.at(off)` 的返回类型从 `int` 改成 `c_ptr`（ADR-072 时它是 `int`）。

### 2.1 为什么不保持两个类型

`as` 的答案必须是一个判别值。只要 `c_ptr` 是"位置谓词"，就必然落进两难：要么
`as c_ptr` 永远真（断言没有信息量），要么永远拒（于是 `symbol()` 的结果想当指针用，
就得把形状再抄一遍）。合成一个类型以后 `as c_ptr` 就是"这是指针吗"，有答案、
也有用。

### 2.2 为什么值还是 16 字节

`SLOT_SIZE = 16`，JIT/AOT 按 `slot * 16` 寻址，`Value` 不能变大。
`Value::CPtr(GcRef, u32)` 会撑到 24，最终压成一个 `CPtrRef(u64)`：

```
[ index:32 | gen:8 | off:24 ]
```

代价是偏移上限 16 MiB − 1，于是 `BUFFER_LIMIT` 从 64 MiB 降到 16 MiB。
换来的是 `c_ptr` 成了"GC 认得的指针"，而不是一个裸整数 —— 这正好接住 ADR-073
里挂掉的那条：`struct S { p: c_ptr }` 现在 `kind_of_ty` 给 `Kind::CPtr`，
GC 走 `m_byt[index] = true`，缓冲不会在指针还活着时被回收。

### 2.3 `kind_of_ty`：形状决定 kind

`CPtr(None) → Kind::CPtr`、`CPtr(Some(_)) → Kind::CFunc`。所以函数指针字段
（`p: c_function(...)`）也存得下，而且 GC 出边是对的（`CFunc` 只是登记表下标，
不持有堆对象）。

## 3. `as` 全表

判定仍然只有一处：`Vm::is_of_type`（ADR-073 §3.1）。

| 值的运行期形态 | `as c_ptr` | `as c_function(...)` | `as function` |
|---|---|---|---|
| `CPtr`（数据指针，`buf.at(off)`） | 真 | **假** | 假 |
| `CFunc`（代码指针，`symbol()`） | 真 | 真 | 假 |
| 其它一切 | 假 | 假 | 按函数规则 |

- `0x110`（`c_ptr`）是联合特例：`type_id == 0x110 && kind ∈ {CPtr, CFunc}`。
- `0x10d`（`c_function(...)`）继续走 `0x101 + kind` 公式，只有 `Kind::CFunc` 命中，
  所以数据指针自然过不去。
- 为什么 `c_ptr` 不单独占一个号：`kind ↔ type_id` 一一对应是 `match`、JIT 与 AOT
  现有的不变量；`c_ptr` 要同时命中两种 kind，只能在判定点写联合 —— 也就是
  ADR-073 已经收好的那一处。

## 4. `compatible` 与 `cast_check`

- `CPtr(Some) → CPtr(None)`：**可以**。丢掉的只是"知道怎么调"，参数位置本来就不需要它。
  这是唯一一条子类型规则，方向只有这一边。
- `CPtr(None) → CPtr(Some)`：**不行**，要显式 `as`。而静态上已知是数据指针时
  （`b.at(2) as c_function(c_int) -> c_int`）连 `as` 都在**编译期**被拒 ——
  恒假的断言不该留到运行期。
- 两个 `CPtr(Some)` 按位置比，同 `function(...)`。
- `c_string` 位置收 `c_ptr`（`strlen(b.at(0))` 能过）：一个指向 NUL 结尾文本的
  指针就是 `const char*`；反向不成立，`c_string` 没有值。
- `c_ptr` 与 `int` / `bytes` 之间**没有**任何兼容关系（ADR-071 的四组口子全删）：
  拿地址要写 `b.at()`，`bytes` 不能冒充指针，`int` 也不能。
- `compatible` 里 `c_string` 与 `c_ptr` 的两个方向都写了
  （`(CStr, CPtr(_)) | (CPtr(_), CStr)`）：`check_value` 用 `got.compatible(want)`，
  而少数调用点用 `(want, got)`，缺一边就有一条路走不通 —— 实测漏的正是
  `strlen(b.at(0))` 那一句。

## 5. 不变的部分

- **变参仍然不存在**：`Sig::parse` 拒超过四个参数，桩是固定四个整数槽、缺位补 0。
  "参数个数"在 C 边界上本来就不存在，被调方按自己的签名只读前 n 个。
- **`keep_alive` 不做**（用户裁决）：缓冲靠 `c_ptr` 的 GC 边活着；要长期持有就自己
  拿着 `c_ptr`。
- **回调（C 调 Rua）不做**，浮点参数与返回值也不做。
- `c_string` 仍然只是"位置"：`as`、变量标注、字段一律拒（字段会 GC 扫错堆）。
- `function` 与指针互不相容：`f as function` 对 C 函数恒假。
- 注释里的形状与签名串之间**不做**运行期比对（宽度名已经塌成 `int`，比不了）。

## 6. 后果

- 脚本侧：给 C 传地址的写法一行都不用改（`memset(buf.at(0), 65, 8)` 原地继续）。
- `buf.at(0) as int` 现在编译期就拒 —— "任何整数都能站到指针位置"的口子关掉了。
- `print`：数据指针 `<c_ptr+off>`，代码指针仍是 `<c_function#n>`。值的运行期形态没变，
  变的只是静态类型怎么说它。
- `Wire` 拒绝 `CPtr`：片段带着"某块缓冲的偏移"，跨线程只会指向别人的堆。
- `BUFFER_LIMIT` 64 MiB → 16 MiB。

## 7. 落地

- `rua-core/src/value.rs`：`Kind::CPtr = 15`、`Value::CPtr(CPtrRef)`、`CPtrRef(u64)` 打包。
- `rua-analysis/src/types.rs`：`Ty::CPtr(Option<Box<FnTy>>)`（`CFunc` 与单位 `CPtr`
  合并）、`type_id` 两个号、`compatible`、`cast_check`、`display`。
- `rua-analysis/src/lib.rs`：字段禁 `c_string`，`c_ptr` 放开。
- `rua-compile/src/types.rs`：`kind_of_ty`；`rua-compile/src/emit.rs`：`kind → Ty` 反查。
- `rua-vm/src/lib.rs`：`is_of_type` 的 `0x110`、GC 的 `CPtr` 边、`call_cfunc` 收 `CPtr`、
  `render_at`、`builtin_type_name`。
- `rua-std/src/ctypes.rs`：`__std_bytes_at` 返回 `c_ptr`，`BUFFER_LIMIT = 16 MiB`。
- 测试：`crates/rua/tests/ctypes.rs` —— `c_string_is_a_position_not_a_type`、
  `a_pointer_is_not_a_number`、`a_known_data_pointer_is_not_code`、
  `any_narrows_to_pointer_but_not_to_code`、`a_pointer_keeps_its_buffer_alive`。

## 8. 被本 ADR 取代的部分

ADR-073 §3.3（`c_ptr` 无运行期形态、`as` 与字段一律拒）与 §4（为什么不给 `c_ptr`
一个联合号）作废；`c_string` 那一半仍然有效。
