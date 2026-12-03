# rp_bench：与 CPython 的九项对照

`D:\Projects\Rust\Rua\rp_bench.py` 是 CPython 版的九项解释器热路径基准。
这里放的是逐项等价的 Rua 版本，用来回答一个问题：**同一个循环，Rua 比 CPython 贵多少。**

## 跑法

```
cargo build --release -p rua-cli
bench\rp\compare.cmd
```

`compare.cmd` 会调 `powershell`（Windows 自带的 5.1 就够，不需要 PowerShell 7），
并带上 `-ExecutionPolicy Bypass`，所以不会被执行策略挡住。也可以双击。

等价的直接调用：

```
powershell -NoProfile -ExecutionPolicy Bypass -File bench\rp\compare.ps1
```

脚本会先跑 Python 那支，再把九项 Rua 各跑 7 轮取 best，最后打印总耗时对比。
**没有可用的 Python 也不会失败** —— 会用 `compare.ps1` 里内置的参考值（表里会标注来源），
只跑 Rua 侧可以加 `-NoPython`。

单项也可以直接跑：

```
.\target\release\rua.exe bench bench\rp\01_int.rua --n 1000000 --iters 5
```

## 九项对应关系

| 文件 | 规模 `--n` | 对应 Python |
| --- | --- | --- |
| `01_int.rua` | 1000000 | 整数循环累加 1M |
| `02_float.rua` | 500000 | 浮点乘加 500k |
| `03_call.rua` | 200000 | 函数调用 200k |
| `04_fib.rua` | 22 | 递归 `fib(22)` |
| `05_list.rua` | 100000 | 列表建 + 遍历 100k |
| `06_dict.rua` | 100000 | 字典写 + 读 100k |
| `07_str.rua` | 20000 | 字符串拼接 20k |
| `08_class.rua` | 100000 | 类实例 + 方法 100k |
| `09_fmt.rua` | 50000 | f-string 格式 50k |

## 三处口径差异（必须知道，否则数字是假的）

1. **`07_str` 不算 join。** Python 版是 `"_".join(parts)`，`join` 是 CPython 的 C 内建、
   单次分配；Rua 没有对应物。拿 `+=` 模拟一遍 join 会变成 O(n²) 的 2 亿次字节拷贝，
   测的就不是同一件事了。所以两边都只比"构造 + 追加"这段。

2. **`09_fmt` 返回 `i` 而不是 `len(s)`。** Python 的 `len()` 是 C 内建、成本可忽略，
   只是用来防止结果被丢掉；Rua 的 `string` 没有 `len` 方法（只有 array 有）。

3. **`04_fib` 的规模参数是 22**，不是迭代次数。Python 那行打印的 `ops/s` 按 57491 次
   调用算，与 Rua 的 ns/次 不同口径，所以**只看 ms**。

另外：Rua 的 `rua bench` 计时不含编译，每轮新建 VM（干净堆），先预热一轮；
Python 直接 `perf_counter` 包住被测函数。

## 一次实测（CPython 3.13.18 / Windows / 同一台机）

两边各测多轮取 best；单项波动 ±20%，所以数字后面标的是**量级**，不是承诺。

| 项目 | Python ms | Rua ms | Python/Rua |
| --- | --- | --- | --- |
| 整数循环累加 | 53 | 34 | ~1.6x |
| 浮点乘加 | 27 | 27 | ~1.0x |
| 函数调用 | 16 | 12 | ~1.3x |
| 递归 fib | 3.0 | 3.2 | ~0.95x |
| 列表建 | 9.2 | 8.5 | ~1.1x |
| 字典写 | 19 | 21 | ~0.92x |
| 字符串拼接 | 3.5 | 5.0 | ~0.7x |
| 类实例 | 18 | 21 | ~0.88x |
| f-string | 5.7 | 7.5 | ~0.76x |
| **合计** | **160** | **140** | **~1.1x** |

## 这张表说明了什么

* **算术、调用、列表**已经反超（1.1–1.6x）。寄存器机省掉了栈机那套"把值推来推去"，
  `fib` 这类"函数调用贵"的场景能追平 CPython，因为 CPython 每次调用要建 frame 对象，
  Rua 只是移动栈指针。
* **还剩三处慢的**：`字典写`、`类实例`、`字符串`。前两个是噪声内的 0.9x，
  字符串是实打实的 0.7x —— CPython 的 `str` 拼接是高度优化的 C 路径，
  而 Rua 每次都要分配一个 `String`。

> 这张表第一次跑出来是 **0.70x**（Rua 慢 40%）。差的那 30 个百分点不在 VM 架构，
> 在编译器：`disasm` 显示循环体 15 条指令里 5 条是纯 `Move`、3 条是 `LoadNone`。
> 寄存器机被当栈机编译了。修完之后到 1.1x，细节见仓库的 `Rua-项目架构.md`。

