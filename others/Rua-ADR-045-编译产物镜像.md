# ADR-045：编译产物镜像 `.ruab`

> 状态：已采纳（实现于 `crates/rua-bytecode/src/image.rs` + `rua export`）
> 时间：ADR-044 之后
> 前置：`Rua-JIT-与-AOT-基座评估.md` 的 S1、`doc/05` M5

---

## 1. 问题

`Unit` 的注释一直写着"一份可序列化、可共享的编译产物"，`instr.rs` 也写着
"v1 不做字节码序列化，序列化随设计文档 §14.8 一起做"。事实是：**它还不能
序列化**，而且卡在一个比"缺个格式"更根本的地方。

```rust
pub struct Unit {
    pub name: String,
    pub functions: Vec<Arc<Function>>,
    pub symbols: Vec<&'static str>,            // ← Box::leak 出来的
    pub types: Vec<&'static ClassDescriptor>,  // ← Box::leak 出来的
    pub hosts: Vec<&'static str>,              // ← Box::leak 出来的
}
```

`&'static` 写不进文件。`ClassDescriptor` 里还有 `fields: &'static [FieldDesc]`、
`gc_layout.ref_slots: &'static [u32]` 这些同类的东西。这些 `'static` 全部来自
`emit.rs:133/472`、`types.rs:43/544-553` 的 `Box::leak`。

三条不做的代价：

1. **跑产物必须带编译器**。WASM 宿主里因此要带 `syntax` + `analysis` + `compile`
   三个 crate（实测 846 KB 里的绝大部分）。
2. **AOT / JIT 没有稳定的输入**。它们只能从内存里的 `Unit` 出发，没法定点重放、
   没法离线跑、"这个优化在那一版产物上是什么结果"无法复核。
3. **"导出" 这件事根本没有载体**。用户要的"导出时可以用 AOT"，第一步不是机器码，
   而是一份能被另一个进程读进来的产物。

---

## 2. 决策

**加一个手写的二进制格式，不引 `serde`，也不改 `Unit` 的形状。**

三点说明：

### 2.1 为什么手写

`serde` 能写出**内容**，写不出**身份**。`&'static str` 反序列化回来必然是新
分配的 `String`，`Unit` 要的却是 `&'static`。真正的动作是"**解码时重新
intern**"，这件事 `serde` 帮不上，反而要多引一个依赖、多一层 derive。
仓库现在**一个外部依赖都没有**，这条要守住。

手写还有一个额外好处：每一处下标都在解码时校验。镜像坏掉要报
"`main::main:37` 的符号下标 41 超出符号表（39）"，而不是跑起来变成
"字段槽对不上"这种没法查的现象。

### 2.2 为什么不改 `Unit`

可以改成"`Unit` 自己持有一份 arena，符号是索引"。但那是**大面积底层改动**：
`Unit::symbol()` 的签名、所有 `desc.field(sym)` 的调用点、VM 里每个
`unit.symbol(i.aux)` 都要跟着改。收益只是"少一次 `Box::leak`"。

`Box::leak` 在这里不是漏洞：descriptor 本来就是**进程级、不随模块卸载释放**
（设计文档 §6.5 热重载的前提），`Unit` 也是 `Arc` 共享、进程内活到最后的对象。
解码时 `Box::leak` 一次，语义上和编译时 `Box::leak` 一次没有区别。

**代价**：每加载一份镜像就泄漏一份符号表与 descriptor。对"加载一次、跑很久"的
宿主无所谓；对"反复热重载"的宿主是慢性泄漏（本来热重载也在泄漏 descriptor，
见 §6.5 的取舍）。这条写在这里，将来做"卸载"时一起算。

### 2.3 格式

全部小端。`str` = `u32` 长度 + UTF-8。

```text
magic "RUAB" | version u16 | flags u16
name: str
symbols: u32 n, n × str
types:   u32 n, n × descriptor
hosts:   u32 n, n × str
funcs:   u32 n, n × function
checksum u32          // FNV-1a over 前面全部字节
```

- `descriptor` = `type_id u32 | kind u8 | name_sym u32 | size u32 | layout_hash u64 |
  module u32 | fields | methods | traits | gc | finalizer`
- `function` = `name str | params u8 | frame_slots u16 | code | consts | lines |
  type_meta | profile`
- `code` 每条指令 8 字节，就是 `op u8 | a u8 | b u8 | c u8 | aux u32`——
  **与内存布局同构**，不做变长压缩。

**刻意不写**：

| 不写 | 理由 |
| --- | --- |
| `ConstantPool::index` | 纯加速结构，解码时按内容重建（`from_parts`） |
| `Function::profile` | 永远是空的：`Vm` 自己按 `instr.op.profiles()` 建旁表（ADR-040）。仍写一个 `u32 0` 占位，格式好往前长 |
| 源码路径 / 时间戳 | 只留 `lines`（报错要行号）。否则同一份源码在两台机器上产物不同，没法比对 |

---

## 3. 实现要点

1. **`op::from_u8`**（`op.rs`）：62 个操作码的逆向映射。只认声明过的编号，
   其余 `None`——不 `transmute`。配一条"每个声明过的操作码都能往返"的测试，
   并且钉住总数（`seen == 62`，加指令忘了改就会红）。
2. **校验分层**：`decode` 只做"结构对不对"（magic / 版本 / 校验和 / 截断 /
   未知 op / 未知 kind / 未知常量 tag）；`check_unit` 做"交叉引用对不对"
   （符号下标 / 函数下标 / 类型下标 / 常量下标 / 槽号是否在帧内）。
3. **`Call.aux` 不是函数下标**：高两位编码了"内建 / 宿主"（ADR-005 §6）。
   第一版校验就栽在这里——`std.result::Result::fmt:11` 报了
   "函数下标 2147483653 超出函数表（4）"。现在按 `decode_callee` / `is_host` /
   `host_index` / `Builtin::from_index` 分三路校验。
4. **只校验"确实会生成、且 aux 语义已定"的指令**。`LoadGlobal` / `StoreGlobal` /
   `LoadMember` / `LoadModule` / `Closure` 在 v1 的 VM 里没有 arm（不生成），
   校验它们只会把未来的产物误判成坏镜像。
5. **CLI**：`build()` 遇到 `.ruab` 就走 `load_image`，于是 `run` / `disasm`
   自动都认得镜像，不需要各自加分支。`export` 是独立子命令，缺省输出同名 `.ruab`。
6. **入口名不额外存**：`Unit::name` 就是编译时的入口模块名，入口函数一律
   `{unit.name}::main`。`run` 因此从"用文件路径推包名"改成"用 `unit.name`"——
   源码与镜像走同一条。

### 3.1 产物确定性（补做，"可复现"的前提）

2.3 声称"不写路径和时间戳，所以产物是确定的"。这句话当时只对了一半：
**确实没写外部状态，但产物本身当时是不可复现的**。

证据：同一进程里把同一份源码编两次再 `encode`，字节不同。差在
`Unit.symbols` / `Unit.types` 的顺序上（`main::A` / `main::B` 会换位，连带所有
`SymbolId` 与类型下标一起位移）。根因在 `types::build`：

```rust
for (name, info) in &symbols.structs { ... }   // HashMap，每进程随机种子
for (name, info) in &symbols.enums   { ... }
```

`HashMap` 的迭代序**每个进程不同**，而这两个循环决定了类型在 `descs` 里的排列，
进而决定 `names.intern` 的先后，也就是整张符号表。

这一点必须修，因为后面三件事全建在"字节可复现"上：内容寻址的缓存键、
跨平台产物的同一性、AOT 的增量比较（比不了字节就只能全量重编）。

修法：这两处按**名字排序**后再建表（`sort_by(|a, b| a.0.cmp(b.0))`）。
下标怎么排都自洽——`NewObject.aux` 本来就是"本次编译的下标"，`Unit::type_at`
按下标取——但必须每次都排成同一个样子。函数下标不受影响：`jobs` 是 `Vec`，
顺序来自模块图遍历，本来就是确定的。

配一条常驻测试 `same_source_compiles_to_identical_bytes_twice`（e2e）。
注意这条测试**只能证同进程两次一致**：跨进程的随机种子它测不到，
靠的是"代码里不再有任何决定顺序的 `HashMap` 迭代"这个前提。

---

## 4. 验收

- `cargo test -q --workspace`：全部通过（e2e 254 → **257**）
- 新增 e2e：
  - `image_roundtrip_runs_the_same_program`：struct / enum / match / 数组排序 /
    dict / 字符串方法全上，**源码与镜像的输出逐字相同**，并钉住具体值
  - `image_keeps_line_numbers_for_runtime_errors`：除零的运行期文案
    （含 `main:行:列`）两侧**逐字相同**
  - `image_refuses_a_byte_it_does_not_know`：改一个字节，报"文件坏了"
- `image.rs` 单元测试 4 条：往返后**再编一遍逐字节相同**、截断（5 个位置）、
  magic 错、校验和错
- 九项基准（小样本）全部正常跑，说明 `frame_slots` 校验没有误伤真实代码
- 端到端：

```text
rua run demo.rua                        → 25 / many / [1,3,5,9] / true / 5 / 3
rua export demo.rua                     → 4327 字节，4 个函数，44 个符号，3 个类型（0.02ms）
rua run demo.ruab                       → 同上，逐字相同（此时不需要源码）
rua disasm demo.ruab                    → 正常反汇编
```

---

## 5. 这一档**不是** AOT

必须说清楚，免得后面拿它当 AOT 交付：

| | `.ruab` | AOT |
| --- | --- | --- |
| 需要源码 | 否 | 否 |
| 需要编译器 | 否 | 否 |
| 需要解释器 / VM | **是** | 否 |
| 性能 | 与解释器相同 | 目标 2–4x（S4） |

`.ruab` 解决的是**分发**（产物离开编译环境、跨平台、跨进程），不是**性能**。
它同时是 S3 / S4 的唯一输入：JIT 与 AOT 都从 `Unit` 下降，不从源码重解析
（`Rua-AOT-与解释器一致性.md` 的硬约束）。

---

## 6. 未覆盖

- 变长/压缩编码（现在指令是定长直写，体积不是瓶颈：4 KB 级的产物）
- 增量加载（一个 `.ruab` 里再分块，按需解）
- 签名 / 加密（校验和只防"文件坏了"，不防"有人改了"）
- `Function::profile` 这个字段本身该不该删——它是 ADR-040 之前留下的空壳，
  现在只有镜像在写它一个 `0`。删要动 `emit.rs` 两处、`unit.rs` 一处，不急
- 与 `--cache`（`ruac/`）是否复用同一容器：现在 `--cache` 还是纯内存，落盘时
  应该直接写 `.ruab`，不要再发明第二种格式
