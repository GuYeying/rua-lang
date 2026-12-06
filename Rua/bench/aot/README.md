# aot：解释器 / AOT exe / CPython 三栏

`bench/rp/` 回答的是"解释器比 CPython 贵多少"。这套多一栏：**同一个负载交给 `rua-aot` 出的 exe**，
回答"编成机器码之后呢"。

```
bench\aot\run.cmd                  # 双击就行
bench\aot\run.ps1 -Rounds 11       # 多跑几轮（默认 7）
bench\aot\run.ps1 -NoBuild         # 不动 cargo，只重出 exe
bench\aot\run.ps1 -NoPython        # 机器上没有 python
```

**脚本每次都会重新 `export` + `rua-aot build`。** 这一步不能省：codegen 改了而 exe 是旧的，
量出来的就是上一版的数据。ADR-048 §5 第 1 条就是这么来的（连续三次测量"毫无变化"，
真实原因是 exe 从没重建）。

产物落在 `bench/aot/out/`（已 gitignore）。

## 七个用例

每个用例两个文件，差别只在入口：

- `NN_x.rua` —— `fn main(n: int) -> int`，给 `rua bench` 用，`--n` 传规模。
- `NN_x_aot.rua` —— `fn hot(n) { ... }` + `fn main() { print(hot(规模)) }`。
  `rua-aot` 出的 exe 不收参数，规模写死；计时靠 `RUA_AOT_TIME=1`。

**两个文件的循环体必须逐字一致**，否则两侧不是同一个负载。

| 用例 | 规模 | 测什么 |
| --- | --- | --- |
| `01_int` | 2 000 000 | 整数累加，循环骨架的下限 |
| `02_float` | 500 000 | 浮点乘加，走 f64 快路径 |
| `03_call` | 200 000 | 每轮一次 2 参数静态调用 |
| `04_fib` | 26 | 递归 `fib`，纯调用协议，没有循环 |
| `05_arr` | 300 000 | 数组 push 建表 + 按下标求和 |
| `06_obj` | 2 000 000 | struct 两字段自增（`GetFieldDyn` / `SetFieldDyn`） |
| `07_dict` | 200 000 | 字典插入（真实经历扩容）+ 逐键查回 |

`02/03/04/05/07` 的 `hot` / `main` 都进机器码；`06` 的 `hot` 也进。**`main` 一律不进**
（它是 `print(hot(N))`，5 条指令里 2 条内联 = 40%，低于 55% 的门槛），只跑一次，无所谓。

## 一次实测

AMD Ryzen 7 H 255 / Windows / release / `-Rounds 9`，取 best：

| 用例 | 解释器 ms | AOT ms | CPython 3.13 | AOT/解释器 | AOT/CPython |
| --- | --- | --- | --- | --- | --- |
| 01_int | 70.71 | **10.15** | 105.95 | 6.97× | 10.44× |
| 02_float | 28.92 | **5.28** | 24.11 | 5.47× | 4.57× |
| 03_call | 14.74 | 9.08 | 16.10 | 1.62× | 1.77× |
| 04_fib | 21.98 | 18.24 | 17.33 | 1.21× | 0.95× |
| 05_arr | 44.41 | 27.53 | 39.39 | 1.61× | 1.43× |
| 06_obj | 223.92 | **90.70** | 157.56 | 2.47× | 1.74× |
| 07_dict | 38.61 | 27.71 | 38.98 | 1.39× | 1.41× |

单项波动 ±10%（进程逐次启动、CPython 的 `while` 循环受分支预测影响大）。0.95× 和 1.0× 都在噪声里，
不要当结论。对 Rust `-O` 同算法（`others` 里那份 `static_ceiling`）的差距：int 17×、float 6×、
fib 63×、call 31×。

读数：

* **循环类已经稳稳过 CPython 一个档**（int 10×，float 4.6×）。省下来的是解释器的逐指令分发，
  剩下的是 `Value` 的 16 字节搬运与标签判定 —— 那要靠类型特化，不是靠调 emit。
* **fib / call 卡在调用协议**。每次原生调用仍然 `h_call → jit_call`（ensure + 清帧 +
  设 `jit_unit`/`jit_ret`）绕回 Rust 一次。ADR-048 §6 把它叫"牌 D 直接调用"，没做。
* **arr 对 CPython 只有 1.43×**，比 int 差一截：`a.push(i)` 编成 `CallMethodDyn` → helper →
  内建分派，一趟三跳；按下标读也要过一次越界检查 + 一次类型判定。这两条都在 helper 里，
  想再快得让 codegen 认识"这是 `array<int>`"，直接发内联的访存。

## 四个会让数字骗人的地方

1. **exe 是旧的。** 见开头。`-NoBuild` 只省 cargo，不省 exe 重建。
2. **`return a + b;` vs `a + b`。** 前者多一条 `Move`，`add` 的内联占比从 75% 掉到 50%，
   过不了 `INLINE_PCT=55`，整个函数回退解释器 —— `03_call` 会从 9 ms 变成 13 ms。
   所以 `add` 写的是隐式返回。这是真实的口径陷阱，不是笔误。
3. **`x = x + i` vs `x += i`。** 前者编成 `Add tmp; Move x tmp`，每轮多两条字节码：
   同一个 `01_int`，`+=` 是 71 ms、`=` 是 109 ms（解释器侧，差 35%）。
   套件里统一用 `+=`。**顺带一条待办**：这个"临时槽 + Move"是前端就能消掉的，
   `Move` 现在占全部字节码的 35%（ADR-048 的侦察数据），削掉一半的话解释器与 AOT 都能再快一档。
4. **字段上的 `p.x += 1`。** 会让字段类型放宽成"未知"（ADR-030），`p.x + p.y` 就推不出类型、
   `rua check` 直接报错。另外 `struct` 必须写在 `main` 之前：写在后面，同样一句
   `return p.x + p.y;` 也会报"返回值类型未知"。`06_obj` 两处都按能过的写法摆。

## 不测什么

* **字符串拼接**：`rua bench` 不装 std 的 `string` 方法（`s.len()` 会报"没有方法 len"），
  而且这条是分配瓶颈不是 codegen —— CPython 在引用计数为 1 时原地扩容，Rua 每次新分配 +
  全量拷贝，AOT 侧 2 万次拼接 256 ms、CPython 2.4 ms。要修得加 string builder。
* **GC 压力**：`bench/gc.rua` 管这块，这套只看热循环。
* **进程启动**：AOT exe 的 `time:` 是进程内计时，不含加载。冷启动另算（约 2–3 ms 量级，
  取决于 exe 大小 471 KB + 运行时初始化）。
