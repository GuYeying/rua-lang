# Rua ADR-065：跨线程值边界（`Wire`）与多实例执行

> 状态：已落地（第 1 步）
> 日期：2026-12-06
> 关联：`thread-pool-model.md`、`async-future-model.md`、ADR-047（AOT）、ADR-064（一致性）

---

## 1. 问题

线程池和异步都要做同一件事：**把一个值从 A 线程的 `Vm` 交到 B 线程的 `Vm`**。

这件事在今天的代码里直接做不到，原因不是线程安全，而是**值的表示**：

```
Value::Str(GcRef) / Array(GcRef) / Dict(GcRef) / Object(GcRef)
GcRef = (index: u32, generation: u8)   ← 索引的是「这一个 Vm 自己的 arena」
```

把 `Value` 递给另一个 `Vm`，`GcRef` 解引用会读到那边同下标的**另一个对象**，或者越界。
它不是"偶尔错"，是必然错，而且错得安静。

所以跨线程只有两条路：

| 方案 | 代价 |
| --- | --- |
| 两边真共享一个堆 | GC 要并发化（root 枚举、写屏障、并发标记 / STW）—— 长期项目 |
| 传一份与堆无关的中间形态 | 一次深拷（本 ADR 选的） |

## 2. 决定

新增 `rua_core::wire::Wire`：与堆无关的纯数据。

| Rua 值 | `Wire` |
| --- | --- |
| `None` / `bool` / `int` / `float` | 同名变体 |
| `string` | `Str(String)`，整段拷 |
| `array<T>` | `Array(Vec<Wire>)` |
| `dict<K, V>` | `Dict(Vec<(Wire, Wire)>)` |

四个变体，没有别的。`Wire` 是 `Send + 'static`，里面没有任何句柄。

转换在 `rua-vm`：`Vm::to_wire(&Value)` 出去，`Vm::from_wire(&Wire)` 进来。

### 2.1 为什么字典是 `Vec<(K, V)>` 而不是 `HashMap`

两个理由，都不涉及性能：

1. **脚本看见的是插入顺序**。转成哈希表再转回来，顺序就散了，而 `print` 打出来的
   顺序会变 —— 那是可观察的行为差异。
2. **键可能是 `float`**。`NaN` 做键的哈希语义不值得在边界上重新发明一遍；`Vec`
   直接沿用源那边的比较结论。

### 2.2 为什么拒绝面是"转换时报错"，不是"运行时报错"

`object` / `function` / `type` / `future` 在 `to_wire` 的第一层就返回 `Err`：

```
这个值不能跨线程：`function` —— 它的函数下标只在那份 Unit 与那个 Vm 里有效
```

理由：错误要在**能指出是哪一行**的时候报。等 worker 拿着一个非法句柄崩在
`arr[3]` 上，栈已经在另一个线程里了。

### 2.3 深度上限 256

`to_wire` / `from_wire` 都按层计数，超过 `MAX_DEPTH = 256` 报
`这个值不能跨线程：嵌套超过 256 层`。

不设上限的话，一条 10 万层的嵌套链就能把递归栈打穿 —— 而那是脚本能轻易造出来的
（没有环，但足够深）。256 对真实数据足够深。

### 2.4 v1 一律深拷，`freeze` 的零拷贝不做

`thread-pool-model.md` §7 设计了 `freeze` 之后零拷贝共享（对象头一个 frozen 位）。
这条路要求两边**真共享堆**，也就是上面被否掉的方案 —— frozen 只保证"不写"，
不能让 `GcRef` 跨堆有效。

所以 `freeze` 在 v1 只做语义（不可变），不做传输优化：跨线程照样深拷。
真要做零拷贝，得先把堆做成可共享的，那是另一件事。

## 3. 已验证：一份 `Unit`、多个 `Vm`、多个线程

`crates/rua-vm/tests/wire.rs` 五条：

| 测试 | 守什么 |
| --- | --- |
| `wire_roundtrip_keeps_shape` | 嵌套 + 字典顺序 + 中文串，往返无损；跨 `Vm` 后在对方堆里真的重建（数组数 +1） |
| `wire_between_script_units` | 脚本产出的数组 / 字符串过边界后形状不变 |
| `wire_rejects_handles` | `function` / `object` / `type` / `future` 四个都拒，文案点名类型 |
| `wire_depth_limit` | 264 层被上限挡住，不递归到底 |
| `same_unit_many_vms_on_threads` | 4 线程 × 各自 `Vm`、共享一份 `Arc<Unit>`，分块求和 == 串行求和 |

最后一条是线程池的地基，它顺便把一条编译期的保证钉住了：`Arc<Unit>` 要能 `thread::spawn`，
`Unit` 就必须 `Send + Sync`；`Vm` 则相反，`HostFn = Rc<dyn Fn>` 让它**必然 `!Send`**，
worker 只能自己 `Vm::new()` + 自己装 hosts。这不是约定，是编译器强制。

## 4. 还没做的（下一步）

池本身：`spawn` / `join` / worker 循环 / 输出回传 / 禁止嵌套。

卡在一个具体的表示问题上：**任务句柄用什么值表示**。三条路，代价不同：

| 表示 | 做法 | 代价 |
| --- | --- | --- |
| `Kind::Future` + 新 arena | 句柄是 `Value::Future(GcRef)`，堆里放 `Handle{ state }` | 要动 GC 的 mark（新 arena 的边）、`heap_stats`、`deep_copy` 已拒绝但 GC 扫描要认；换来的是类型上说得清 |
| 全局 registry + `int` ticket | `spawn` 返回 `int`，`join(ticket)` 查表 | 零核心改动，但脚本能把 ticket 当普通整数算，类型系统看不见它 |
| 原生对象（`ClassDescriptor`） | `pool` / 句柄都是 `Object` | 方法表只认脚本函数（`FuncRef`），挂不上宿主闭包，今天做不到 |

第一批实现会走第一条 —— 因为异步的 `Future` 反正要占用 `Kind::Future`，两条能力
应该共用同一个句柄表示，而不是各造一套再合并。

## 5. 什么情况下推翻这个 ADR

- 真出现"必须多线程读同一份大数组且不能拷"的用例 → 才值得碰共享堆。
- `Wire` 变体超过 6 个，或者需要表达类型身份 → 说明边界设计错了，应该改成
  "每个 `Vm` 都从同一个 `Unit` 重新求值"，而不是传值。
