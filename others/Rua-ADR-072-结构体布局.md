# ADR-072：C 结构体布局 —— 一张表，不是一套类型

> 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI（`layout` 已移除）
> 关联：ADR-070（`std.ctypes` 运行期）、ADR-071（`bytes`）、`ctypes-model.md` §9

---

## 1. 两条路，选了短的那条

「结构体布局」有两种做法：

| | 语法级 `cstruct` | 运行期布局表（**选这条**） |
| --- | --- | --- |
| 写法 | `cstruct Point { x: c_int }`，字段当 `p.x` 用 | `ctypes::layout("Point", ["x:i32"])`，字段当 `lay.get(p, "x")` 读 |
| 偏移 | 编译期算 | 运行期算一次，存表 |
| 字段名写错 | 编译期报 | 运行期报 |
| 改动面 | parser / analysis / compile / vm / AOT | `rua-vm/src/layout.rs` + `rua-std` 一层宿主 |
| 能对齐 C 的证据 | 得自己造一套对拍 | 拿 `sizeof` / `offsetof` / 真 C 写入逐条对 |

选表的理由和 ADR-070 选「运行期签名字符串」是同一条：**布局规则是一张表，
不是一套类型**。对齐、padding、平台差异都能用 C 自己的结果验证；类型系统给不了
这个保证，只能给"名字写对了"的安慰。代价是字段名写错要到运行时才发现 —— 用户
已经明确接受过这一条。

---

## 2. 字段类型与对齐

| 写法 | 宽度 | 对齐 |
| --- | --- | --- |
| `i8` / `u8` / `c`（`char`、`c_char` 同义） | 1 | 1 |
| `i16` / `u16` | 2 | 2 |
| `i32` / `u32` / `f32`（`int`、`c_int`、`float` 同义） | 4 | 4 |
| `i64` / `u64` / `f64` / `ptr`（`long`、`size_t` 同义） | 8 | 8 |
| `T[N]` | `size(T) × N` | `align(T)` |
| 另一个布局的名字 | 它的 size | 它的 align |

三条规则：

1. **每个字段按自己的对齐向上取整**，结构体总宽按最大字段对齐再取整 —— 与 C 一致。
2. **端序是本机的**。这套东西存在的唯一理由是跟本机的 C 对齐；写死小端反而错。
3. **同名同形状复用，同名不同形状报错**。两个模块各写一遍 `Point` 是常事；但静默
   换掉一份，先前登记的嵌套字段就会指向错的内存（那条错误最难查）。

---

## 3. 值表示

```rust
Kind::Layout = 14,
Value::Layout(LayoutRef),   // → 进程级只读表的下标
```

和 `c_function` 同一类：**不是堆对象**。布局是只读的，生命周期与进程相同，
不需要 GC，也不会被搬。`Wire` 拒绝它（两个 `Vm` 可能跑不同产物，布局表不保证
一致）。

`print` 印 `<layout Outer 40>` —— 名字与总宽，调偏移时最想先看到这两个数。

---

## 4. 路径：`a.b[2]`

只给一级字段名不够用：C 的结构体天然是嵌套的，`&s->inner.tag` 是常规写法。
所以字段位置用一个路径表达：

```
"x"            // 顶层字段
"inner.w"      // 嵌套布局的字段
"pts[1]"       // 定长数组的元素
"inner.tag"    // 嵌套里的字符数组（读到第一个 0）
```

`lay.offset("pts[2]")` 与 `lay.get(p, "pts[2]")` 走同一个解析器 —— 偏移与读写不会
出现"一个算对了另一个没算"的分歧。

---

## 5. 读写的规则

**读**（`lay.get(buf, path)`）：

| 目标 | 结果 |
| --- | --- |
| 整数 | `int`（符号扩展/零扩展按类型） |
| `f32` / `f64` | `float`（`f32` 升到 `f64`） |
| `c[N]` | `string`，到第一个 `0` 为止，非 UTF-8 换替换字符 |
| 其它数组 | 报错："要写下标" |
| 结构体字段本身 | 报错："要走 `a.b`" |

**写**（`lay.set(buf, path, v)`）：

- 整数位置按类型**查范围**：`u8` 放 `300` 报"装不下"，不静默截断（ADR-032 的口径）；
- 浮点位置收 `float` 和 `int`；
- `c[N]` 收 `string`，超过 N 字节报错（**不截断**），不足则补 0；
- 缓冲比字段小 → "缓冲越界：这段要 `[off, off+n)`，缓冲只有 len 字节"。

**C 写超了长度仍然是 UB**：`memset(p.at(0), 0, 1024)` 在一块 40 字节的缓冲上，
语言看不见 C 的指针算术。这是 ctypes 的固有代价，与"签名抄错就是 UB"同一条。

---

## 6. `b.at(off)`：为什么必须有

C 的接口经常要「某个字段的地址」：`strcpy(&s->tag, "hi")`、`read(fd, &s->buf, n)`。
只给"整块缓冲的指针"表达不了这个 —— 脚本没有指针算术。

所以 `bytes` 上加了 `at(off) -> int`：第 `off` 字节的地址，`0 <= off <= len`
（`off == len` 允许，C 侧当尾部哨兵用）。边界留在这里，算术交给脚本：

```rua
strcpy(o.at(Outer.offset("tag")), "hi");
```

`offset()` 给偏移、`at()` 转地址，两个一拼就是 `&s->field`。

---

## 7. 明确不做

| 方向 | 原因 |
| --- | --- |
| 位域、`union` | 布局规则按平台/编译器变，对拍成本远高于收益 |
| 变长数组、柔性数组成员 | 要额外带长度，那是"另一个布局"的事 |
| 多维数组 | 用嵌套布局（`i32[3]` 放进另一个布局再 `[2]`）表达，语义一样清楚 |
| `#pragma pack` / `__attribute__((packed))` | 同上：一旦给了就得对拍每个平台 |
| 自动从 C 头文件推布局 | 头文件里没有"实际 ABI"的权威信息，推错比不推更糟 |
| 把 C 返回的结构体指针包成 `bytes` | 需要"谁负责释放"的答案，等所有权那一版（与 `keep_alive` 一起） |
| 字段级的 GC 根 | 缓冲里存的是裸字节，`ptr` 字段指的东西语言管不了 |

---

## 8. 落点

| 位置 | 改动 |
| --- | --- |
| `rua-core/src/value.rs` | `Kind::Layout = 14`、`Value::Layout(LayoutRef)` |
| `rua-vm/src/layout.rs`（新） | 布局表、`intern`、`size_of`/`align_of`、路径解析、`read`/`write`、端序 |
| `rua-vm/src/lib.rs` | `method_fast` 分派 `"layout"`、`render_at`、`builtin_type_name(0x10f)`、`host_bytes_mut` |
| `rua-vm/src/wire.rs` | 拒绝 `Layout` |
| `rua-analysis` | `Ty::Layout`、`from_name` / `display` / `type_id`(`BUILTIN + 15`) / `builtin_ty_name` |
| `rua-compile` | `BUILTIN_METHODS` 加 `at` / `size` / `align` / `offset` / `fields` / `new`；`ty_of_kind` 认 `Layout` |
| `rua-std/src/ctypes.rs` | `__std_ctypes_layout` + 七个 `__std_layout_*` + `__std_bytes_at`、`method_of`、`declare` |
| `std/ctypes.rua` | `pub fn layout(name, fields) -> layout` + 方法表 |

---

## 9. 测试

`rua-vm/src/layout.rs` 单测 5 条，核心是**拿 `#[repr(C)]` 对拍**：

- `matches_repr_c` / `padding_matches_repr_c`：`size` / `align` / 每个字段的偏移
  与 Rust 的 `std::mem::offset_of!` 逐条相等（`Point{x:i32,y:i32,z:f64}`、
  `Mixed{a:u8,b:i64,c:u8,d:[i32;3]}`）；
- `roundtrip_scalars_and_paths`、`char_array_reads_as_text`、`same_name_must_have_same_shape`。

`crates/rua/tests/ctypes.rs` 5 条（共 18）：

1. `a_layout_describes_the_c_struct` —— 40 字节 / 偏移 8 与 24 / 六种读写 /
   `strcpy` 写进 `c[8]` 再读回 / `memset` 只动前 4 字节；
2. `a_layout_write_is_range_checked` —— `u8` 放 300；
3. `a_layout_path_says_what_is_wrong` —— 下标越界 / 字段名写错 / 缓冲太小；
4. `a_layout_is_not_a_buffer` —— 静态：`layout` 不能当 `string`、`get` 第二参要是
   `string`、`size()` 不接受参数；
5. `a_layout_name_must_keep_its_shape` —— 同名不同形状。

`rua run` 与 `rua export` + `rua-aot build` 的产物输出逐行一致。
