# ADR-092 编译期去平方：常量池去重索引 + 函数表 Arc 共享

## 1. 背景

复盘 AOT 与大脚本编译时发现：`emit` 阶段的耗时随函数数近似平方增长。按规模
测一条曲线（release，单文件，min-of-3），函数数每翻倍，`emit` 耗时约 ×4：

| 函数数 | 旧 `emit` | 旧翻倍比 |
| --: | --: | --: |
| 250 | 24.8 ms | — |
| 500 | 88.5 ms | ×3.6 |
| 1000 | 388 ms | ×4.4 |
| 2000 | 2059 ms | ×5.3 |

平方来自三处编译期查表，与运行期优化（ADR-088/089/090）无关，是既有缺陷被
三批性能改动的复盘顺带暴露出来。

## 2. 决策

只改**编译期查表方式**：运行期指令、字节码产物、报错位置逐位不变，不引入任何
新指令或新语义。

### 2.1 常量池：线性扫描 → HashMap 索引

`ConstantPool::push` 原来每插一条常量都 `consts.iter().position(...)` 全表扫去重，
池子涨到几千常量后每个新插入都是 O(n)。

- 加一张 `const_index: HashMap<ConstKey, u32>`，`Const` 落成可哈希的 `ConstKey`
  （`Float` 取 `to_bits()`），查表 O(1)。
- 去重口径原样保留：`0.0` 与 `-0.0` 不同；NaN 的不同位模式不同；`Int` /
  `Bool` / `Str` / `Type` 按值相等。
- `push_raw` 的占位哨兵槽**不进**索引（多个 lambda 必须各占一槽）；`set` 回填
  时先移除旧键、再登记新键，回填槽仍参与后续去重。

### 2.2 函数表：全表克隆 → Arc 共享

`FnIndex` 原来每个编译 job 都把全程序 `by_module` 表 `clone()` 一份，N 个 job
各复制 N 条；`visible`（本模块可见名）与 `methods`（本模块方法表）同样每 job
克隆全集。

- `by_module` 改 `Arc<HashMap<(String, String), usize>>`，每 job 只增引用计数。
- `visible` / `methods` 按模块预分组一次：`local_by_module` /
  `methods_by_module`，循环内按模块名直取；表本体仍是 `Arc`，祖先链 / import
  需要插入名字时走 `Arc::make_mut` 写时复制，不改动基底。
- 循环内两处对 `by_module` 的全表扫（收集可见名、收集方法）换成预分组表直取，
  消掉 N×N 的内层扫描。

## 3. 实现

- `crates/rua-bytecode/src/pool.rs`：`ConstKey` 键类型、`const_index` 索引；
  `from_parts` 按内容重建索引；补 `many_constants_are_deduped_by_index` 等测试。
- `crates/rua-compile/src/emit.rs`：`by_module` / `local_by_module` /
  `methods_by_module` 改 `Arc` 共享；祖先链与 import 插入走 `make_mut`。

## 4. 影响

复测同一四档（release，单文件，每函数一条唯一 `int` 常量，min-of-5；机器有
负载漂移，只看同 session 内的相对量级）：

| 函数数 | 旧 `emit` | 新 `emit` | 新翻倍比 |
| --: | --: | --: | --: |
| 250 | 24.8 ms | 2.04 ms | — |
| 500 | 88.5 ms | 4.92 ms | ×2.41 |
| 1000 | 388 ms | 8.78 ms | ×1.78 |
| 2000 | 2059 ms | 17.62 ms | ×2.01 |

曲线回到线性为主；2000 函数一档 `emit` 从约 2.06 s 降到十几毫秒量级（空函数
体的同档脚本更低）。运行期行为与产物逐位不变：本次只动编译期查表的数据结构，
没有改写任何指令发射逻辑。

## 5. 边界与没有采纳

- **不改常量等价语义**：`Float` 仍按位模式区分，不做 `NaN != NaN` 之类的宽松
  等价；改了会影响 `to_bits()` 已固定的去重口径。
- **不做常量池跨函数共享**：每个函数的 `ConstantPool` 仍是各自一份（帧内常量
  随函数走），跨函数合并需要动单元结构，收益不抵风险。
- **`Func(u32::MAX)` 哨兵**：必须走 `push_raw`，不能被索引去重合并；这一条由
  `raw_slots_are_not_deduped` 测试钉住。
