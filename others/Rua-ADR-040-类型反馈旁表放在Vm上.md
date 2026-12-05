# ADR-040：类型反馈旁表放在 Vm 上，不放进 Function

- 日期：2026-12-05
- 状态：已采纳
- 影响：`rua-bytecode/profile.rs`、`rua-vm`、`rua-cli`
- 关联：ADR-004 §10.1 / §12.1，ADR-005 §6

## 背景

ADR-004 §10.1 要求 v1 就留好类型反馈槽，并且把它写成
`CompiledFunction` 的附属数组 `profile: Vec<ProfileSlot>`。槽的语义在
ADR-005 §6 里定死了：算术/比较记操作数 kind 组合，`Call`/`CallDyn` 记实际
目标，`GetFieldDyn`/`SetFieldDyn` 记字段槽号，`ArrayGet`/`DictGet` 记元素 kind。

真正动手时碰到一个结构上的硬约束：

```rust
// unit.rs 第一行
//! `Unit` 一经产出即不可变，用 `Arc` 共享：多线程各建 `Vm` 跑同一份指令；
```

`Function` 藏在 `Arc<Function>` 里，是**不可变且要 `Sync`** 的。解释器每执行
一条指令都要写一次旁表，路子只有三条：

1. `Cell` —— `Function` 立刻变成 `!Sync`，整条 `Arc` 共享链跟着崩；
2. `Mutex` / 原子 —— 每条指令一次锁或 RMW，比它要省下的开销贵一个数量级；
3. 放 `Vm` 上 —— 每个 VM 自己一份，随便写。

另外，反馈本来就是"**这一次运行**观察到了什么"。两个 VM 跑同一份 `Unit` 时，
把样本混进同一个数组，反而说不清是哪次运行的结果。

## 决定

`profiles: Vec<Vec<ProfileSlot>>` 放在 `Vm`，按"函数下标 → ip"索引，
`feature = "jit-hooks"` 控制。`Function.profile` 字段保留但不再写入
（将来做序列化的缓存产物时，它是"落盘形态"的位置）。

槽的编码照 ADR-005 §6，不新增指令字：见 `profile.rs` 模块文档——
`counts[0]`/`counts[1]` 是两个最常见观察的计数，`counts[2]` 是"其他"，
`target` 在算术槽里是两个 kind 组合，在其余槽里是目标 id。

## 代价

- 与 ADR-004 §10.1 的字面写法不一致（旁表不在编译产物里）。收益是
  `Unit` 继续保持不可变 + `Sync`，且样本按运行隔离。
- 同一份 `Unit` 想复用上次的反馈，需要显式把表搬到新 `Vm` 上。JIT 阶段
  真要复用，做成 `Vm::adopt_profiles(&other)` 这类显式接口，比隐含共享清楚。

## 开销（实测）

`while` 循环 300 万次（约 900 万次观察点），交替 8 轮取最好：

| 构建 | min | median |
| --- | --- | --- |
| 默认（关了 feature） | 245 ms | 253 ms |
| 开 `jit-hooks` | 249 ms | 255 ms |

差 1~2%，在本机噪声（Defender 扫盘时单次波动能到 ±20%）内几乎不可分辨。
feature 关闭时连那一次 `if instr.op.profiles()` 都不编进来。

## 怎么用

```powershell
cargo build --release -p rua-cli --features jit-hooks
.\target\release\rua.exe run --profile script.rua
```

输出按命中次数排前 20 个点：位置、指令、观察。双态的算术点显示两种组合
（`Int+Int / Str+Str`），多态的 id 点显示"多态（另一目标 N 次）"。

## 未覆盖

- `Call` 只记"这个点被调了多少次"（目标就在指令里，记了也是重复信息）；
  devirtualize 需要的实际目标只在 `CallDyn` 上记。
- 宿主函数调用（`call_host`）没有单独打点。
- `type_meta`（ADR-004 §11.3）已经在 `Function` 里生成，但 `checked_at`
  目前恒为 0；JIT 真正要用时再补"哪条指令验过这个槽"。
