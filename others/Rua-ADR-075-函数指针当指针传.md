# ADR-075：函数指针可以当指针传 —— 回调只做"C 调 C"

- 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI
- 日期：2026-12-06
- 关联：[ADR-070](Rua-ADR-070-ctypes运行期.md)、[ADR-072](Rua-ADR-072-结构体布局.md)、[ADR-074](Rua-ADR-074-指针只有一个类型.md)

## 1. 背景

用户提出："C 做回调可以吧，A 库调用 B 库的函数，让 Rua 传递指针就行。"

这是 dlopen 场景里真实存在的一类需求：A 库要一个回调地址，B 库正好提供实现，Rua 只负责把地址从一张表搬到另一个参数位。但 ADR-074 把 `ptr` 位置收紧成"只收 `c_ptr`"之后，`ctypes::symbol` 得到的 `CFunc` 反而**传不出去了**：

- 静态上 `f as c_ptr` 为真（`0x110` 联合判定）；
- 值的运行期形态仍是 `Value::CFunc`（登记表下标）；
- 走到 `call_cfunc` 落进 `(CType::Ptr, other) => 报错("要 c_ptr")`。

也就是说：指针类型统一了，但"把手里的函数指针递给 C"这条路断了。

## 2. 决定

`ptr` 位置收代码指针，封送时取登记表里的真地址：

```rust
(CType::Ptr, Value::CFunc(r)) => raw.push(native::addr_of(*r) as u64),
```

执行流仍然是"Rua → C"：C 调的是**另一个 C 函数**，全程不回到解释器。所以不需要蹦床、没有 VM 重入、没有跨 C 栈的 `panic`、不需要在回调期间维护 GC 根。

## 3. 形状策略

| 位置 | 收不收 | 形状查不查 |
|---|---|---|
| `ptr`（`c_ptr` 无形状） | 收 `CFunc` | **不查** —— 这里它只是"一个能 call 的地址" |
| `c_function(...)` | 收 `CFunc` | **按位置比**（复用 `compatible`） |
| `cstring` | 不收 | —— |

理由是两边都没法查得更好：宽度名早塌成一家（`c_int` / `c_long` 都是 `Int`），`qsort` 要的 `int(*)(const void*, const void*)` 和 `strcmp` 的 `int(*)(const char*, const char*)` 在我们类型里长得一模一样。真正会错的只有**参数个数**，那个静态上比得出来，所以留在 `c_function(...)` 位置拦。

子类型方向延续 ADR-074：带形状可以丢成无形状（`CPtr(Some) → CPtr(None)`），反过来不行。

## 4. 边界：不做控制反转

明确不做"C 回调 **Rua 函数**"。也就是不支持把脚本闭包变成函数指针交给 C。按库换算：

- `sqlite3_exec` 的 callback → 用 `prepare` / `step` / `column_*` 循环，这本就是官方推荐用法；
- `qsort` → 元素是单字节时可以直接用 `strcmp`（见 §6）；复杂比较自己写排序，或给 std 加 `arr.sort()`；
- `libcurl` 的 `WRITEFUNCTION` → 不设时默认 `fwrite` 到 `CURLOPT_WRITEDATA` 给的 `FILE*`，可以落临时文件再读回；
- `libevent` / `libarchive` / GTK 这类回调驱动的库 → 不支持。

## 5. 副产品：布局的 `ptr` 字段收 `c_ptr`

`ctypes::layout("Node", ["next:ptr", "v:i32"])` + `Node.set(n, "next", b.at(0))`。

arena 只有 `Vm` 看得见，布局表看不见，所以换算放在宿主层：新增 `Vm::cptr_addr(CPtrRef) -> Option<usize>`，越界或缓冲已失效就报错。链表节点、指针数组、回调表都要这一条。

## 6. 实测与一个坑

`qsort(buf, 2, 1, strcmp)` 排 `"ba"` → `"ab"`，元素是一个字节，`cmp` 收到的正是 `char*`。

第一版测试用的是**指针数组**配 `strcmp`，结果在两种 feature 组合下时对时错。原因不是实现，是那个写法本身错了：`qsort` 传给 `cmp` 的是 `char**`，`strcmp` 把指针自己的字节当字符串读，比较结果取决于地址的低字节，ASLR 一变就变。这条留在测试注释里，免得以后有人照着抄。

## 7. 落地

- `rua-vm/src/lib.rs`：`(CType::Ptr, Value::CFunc)` 分支；`Vm::cptr_addr`。
- `rua-std/src/ctypes.rs`：`layout.set` 的 `ptr` 字段收 `c_ptr`。
- 测试：`a_code_pointer_can_be_passed_as_a_pointer`（真跑 `qsort` + `strcmp`）、
  `a_function_shape_must_match_at_a_typed_position`（静态拒）、
  `a_layout_field_can_hold_a_pointer`。

## 8. 代价 / 什么时候要推翻

C 不检查函数指针类型。两边声明都对得上、实现却是另一回事，就是 UB —— 我们拦不住，这是 C 模型的一部分，不是这里的漏洞。

若将来要支持"回调里执行脚本"（C 调 Rua），§4 的边界要整段重写：蹦床、VM 重入、回调期间的 GC 根、`catch_unwind` 兜 `panic`，四件事得一起做。
