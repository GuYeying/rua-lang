# ADR-073：`c_ptr` 与 `c_function` —— 一个"位置的放宽"，一个"真的类型"

- 状态：⚠️ 已废弃 —— ADR-077 删除了整个运行期 C ABI（§3.3 与 §4 由 [ADR-074](Rua-ADR-074-指针只有一个类型.md) 取代）
- 日期：2026-12-06
- 关联：[ADR-069](Rua-ADR-069-c_function注释类型.md)、[ADR-070](Rua-ADR-070-ctypes运行期.md)、[ADR-071](Rua-ADR-071-字节缓冲.md)、[ADR-072](Rua-ADR-072-结构体布局.md)

## 1. 背景

ADR-069 决定"不新开变体"，把 C 函数指针塞进 `Ty::Func(Some(FnTy))` 再加一个
`is_extern: bool`；ADR-071 又让 `c_ptr` / `c_string` 各自借 `int` / `string`
的类型号。两件事单独看都省代码，合起来在 `as` 这一个动作上打架。

`as`（编译成 `Op::CheckType`）和 `match`（`Op::IsType`）问的是同一个问题：
**这个值当下是不是 `type_id` 这个类型**。作为唯一答案来源的是
`Ty::type_id()` 给出的静态号与 `Value::kind()` 给出的运行期 kind 的技术式
`0x101 + Kind`。一旦某个 `Ty` 借了别人的号，这个等式就断了，只能靠特例补。

## 2. 三个症状（实测，不是推测）

| 写法 | 改前 | 应该 |
| --- | --- | --- |
| `symbol(...) as c_function(c_int) -> c_int` | 通过 | 通过 |
| `f as function`（`f` 是 C 函数） | **通过** | 假 |
| `5 as c_ptr` | 通过 | —（借 `int` 的号，蒙对） |
| `b as c_ptr`（`b` 是 `buffer(8)`） | **抛错："不是 c_ptr"** | 通过 |
| `b as c_string` | **抛错："不是 c_string"** | 通过 |
| `b as bytes` | 通过 | 通过 |

`buf as c_ptr` 失败的理由很直接：`Ty::CPtr` 的号写的是 `BUILTIN + 3`，也就是
`int` 的号；拿 `int` 的判别值去比一块 `bytes`（kind 13），必然不等 —— 而
`compatible` 刚刚说 `bytes` 就是合法的 `c_ptr`。同一个概念，两套答案。

`f as function` 为真则是另一条路：`Ty::Func(Some{is_extern: true})` 的号是
`0x10a`，值的 kind 是 `CFunc`（12 → `0x10d`），对不上。于是
`op_check_type` 与 `op_is_type` **各写了一条**"`CFunc` 也算 `function`"的特例。
代价有两层：

1. `compatible` 说 `function` 与 `c_function` 互不相容（ADR-069 §4：C 指针过不了
   `Wire`，也不能当 `array.sort` 的回调），断言却说相容 —— 两套规矩；
2. 同一个概念抄在两处。以后再加一个静态号，要改两处，漏一处就是"`as` 与
   `match` 对同一个值给出不同答案"这种最难查的 bug。

## 3. 决定

### 3.1 判定收成一处

`Vm` 新增 `fn is_of_type(&self, v: &Value, type_id: u32) -> bool`，
`Op::CheckType`（失败要报错）与 `Op::IsType`（只回答是/不是）都只调它。
号码规则只有一条公式 `0x101 + kind`，加一个特例只改这一处。

### 3.2 `c_function(...)` 是独立变体，有自己的号

```rust
Ty::CFunc(Option<Box<FnTy>>)   // 取代 Ty::Func(Some{is_extern}) 与裸 c_function 的歧义
Ty::CFunc(_) => BUILTIN + 13   // = 0x101 + Kind::CFunc(12) = 0x10d
```

- `FnTy.is_extern` 字段删除。它当初存在的理由是"不新开变体"，而变体省下来的
  东西（一个 `match` 分支）远小于它造成的号冲突。
- 裸 `c_function` 从此有确定含义：`Ty::CFunc(None)`，不再是"和裸 `function`
  同一个 `Ty::Func(None)`"。
- 两处 `CFunc` 特例删除。`f as function` 自然变成**假**，与 `compatible` 对齐。
- 带不带形状是同一类值，号一样；形状只作用于调用点的实参检查。

### 3.3 `c_ptr` / `c_string` 不是类型，是"位置"

> **已被 ADR-074 取代。** `c_ptr` 后来还是拿到了运行期形态（缓冲 + 偏移的
> `Value::CPtr`）与自己的号 `0x110`，`c_function(...)` 也只是它的"带形状拼写"。
> 下面这段留作当时的推理记录，`c_string` 那一半仍然有效。

它们是"这个位置收哪几种值"的说法：`c_ptr` 收 `int | bytes`，`c_string` 收
`string | bytes`。两个直接后果：

- **`as c_ptr` / `as c_string` 编译期拒**。`as` 的答案是一个判别值，一个判别值
  表达不了联合；而且这两个名字不是"值的类型"，拿它做断言本来就没有意义。
  要地址用 `buf.at(off)`（ADR-072），那是真正的 `int`。
- **不能做 struct 字段类型**。`FieldDesc.kind` 一个字段只有一种 kind，而这
  两个位置同时可能是 `int` / `bytes`（`string` / `bytes`）。`kind_of_ty` 会把
  它落到 `_ => Kind::Object`，于是 `bytes` 字段被当成对象引用去标 —— `objects`
  里查不到就**不标**，那块缓冲活着却被回收，这就是悬垂。以前能编译过：
  `struct S { p: c_ptr }` 加 `S { p: ctypes::buffer(8) }` 实测跑得通、打印得出来，
  错的只是 GC 的存活判断。
- `type_id()` 对这两个返回 `0`（"没有运行期形态"，与 `never` 同桶）并带一条
  `debug_assert`。走到那里说明内部有别的路把它们当成了值的类型。
- `let p: c_ptr = buf` 这种**变量标注仍可用**：它只走 `compatible`，不取号，也
  不进描述符。

## 4. 为什么不给 `c_ptr` 一个联合号

> **已被 ADR-074 推翻**：`c_ptr` 拿到了联合判定（`0x110` = `kind ∈ {CPtr, CFunc}`），
> 因为它的值现在有真形态了，不再是"两种值的外号"。

`number`（`0x105`）就是"静态号 + 联合特例"的先例（`Int | Float`），照抄给
`c_ptr` 一个 `0x110`、断言里写 `Int | Bytes` 也是可行的。没这么做，理由是一旦
它是"值的类型"，就得回答描述符那一侧的问题（见 §3.3 第二条）：一个字段存不
下"`int` 或 `bytes`"。为了守住"两侧都自洽"，只能再引一条"字段不许"的边
界 —— 那不如把边界画在前面：**它不是类型**。

哪天要放开（例如 `let p: c_ptr` 之外还想 `p as c_ptr`），改一处就够：给它
`0x110` / `0x111` 两个号，在 `is_of_type` 里加两条联合判断。字段那一侧的
禁令与此无关，不受影响。

## 5. 语义变化

| 写法 | 现在 |
| --- | --- |
| `let g: c_function(c_int) -> c_int = symbol(...)` | 可用（`any` → `c_function` 的放行仍在） |
| `symbol(...) as c_function(c_int) -> c_int` | 可用 |
| `g as function`（`g` 已标注 `c_function`） | 编译期：`` `as` 一定失败 `` |
| `symbol(...) as function`（源头是 `any`） | 运行期：`这个值不是 function` |
| `g(1, 2)`（形状是 1 个参数） | 编译期：`` `g` 需要 1 个参数，实际传了 2 个 `` |
| `b as c_ptr` | 编译期：`as c_ptr` 没有意义 |
| `struct S { p: c_ptr }` | 编译期：字段不能是 `c_ptr` |
| `let p: c_ptr = b` | 可用 |

错误从"运行期莫名 false"提前到"编译期说清楚"，这是这条改动唯一想要的东西。

## 6. 不做

- `as c_ptr` / `as c_string`（见 §4：想放开再加两个号）。
- `c_ptr` / `c_string` 做字段类型（描述符表达不了）。
- `function` ↔ `c_function` 互通：`c_function` 过不了 `Wire`，也不该被当成
  `array.sort` 的回调。
- 给 `c_function` 值做跨线程传播（ADR-065 / 070 的结论不变）。

## 7. 落地

| 文件 | 改动 |
| --- | --- |
| `rua-analysis/src/types.rs` | `Ty::CFunc`；删 `FnTy.is_extern`；`type_id` 为 `c_function` 给 `0x10d`、`c_ptr`/`c_string` 归零；`compatible` 重写函数族三条；`cast_check` 拒 `c_ptr`/`c_string`；调用点检查兼容 `CFunc`；`display` 抽出 `fn_shape` |
| `rua-analysis/src/lib.rs` | struct 字段不能是 `c_ptr` / `c_string` |
| `rua-vm/src/lib.rs` | `is_of_type` 一处判定；两个断言删掉各自的 `CFunc` 特例 |
| `rua/tests/ctypes.rs` | 加两条：`c_ptr` 无运行期形态、`c_function` 不是 `function` |
