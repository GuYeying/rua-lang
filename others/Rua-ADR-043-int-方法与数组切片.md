# ADR-043：`int` 上的方法、`array.slice`

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-std`（`CORE_HOSTS`、`install_core`）、`rua-analysis`（
  `builtin_ty_name`、"内建类型上没有这个方法"的静态报错）、`rua-compile`
  （`BUILTIN_METHODS`、`builtin_ty`）、`rua-vm`（数字接收者的方法分派、"没有方法"文案）

## 背景

ADR-042 的"未覆盖"里有两项不碰回调重入，可以单独做：

1. `int` 上没有任何方法 —— `x.abs()` 要写 `math::abs(x)`；
2. `array.slice` 没有。

剩下的 `sort` / `map` / `filter` 要先解决"宿主函数回调脚本闭包"的借用问题
（`HostFn` 拿的是 `&mut Vm`，重入 `vm.call` 得先定形态），留给单独一份。

## 一、`int` 的方法

```rua
let n = -7;
n.abs();            // 7
n.clamp(0, 5);      // 0
(42).to_string();   // "42"
n.to_float();       // -7.0
```

六个：`abs` / `clamp` / `min` / `max` / `to_string` / `to_float`。

### 为什么挂方法而不只是函数

`math::abs(x)` 已经能用，方法形式的价值不在"多一种写法"，而在两处：

- **不用 `use`**：方法挂在类型上，不在模块里（ADR-037 给 `string` 定的同一条）；
- **链式**：`n.clamp(0, 255).to_string()`。函数形式要写成
  `to_string(math::clamp(n, 0, 255))`，从里往外读。

实现是**同一份**（`install_core` 里一次 `register_rc` + 一次
`register_type_method`），不写第二遍。

### 不设 feature

放在 `CORE_HOSTS` 里，不受 `math` / `string` feature 控制。理由：这不是"可选
能力"，是语言基本盘。挂在 `math` 下的话，`--no-default-features` 构建里
`x.abs()` 就消失了 —— 同一门语言两副脸，脚本换构建就编译不过。

### 口径

- `abs()`：`i64::MIN` 报溢出，不回绕（ADR-033 的同一条）。
- `clamp(lo, hi)`：`lo > hi` **报错**，不静默夹。参数写反是 bug，返回一个合法值
  只会让 bug 活得更久。
- `to_float()`：超出 `f64` 精确范围**不报错**。`int → float` 丢精度是它的定义，
  和 `float → int` 的截断不同（后者是"悄悄改值"，所以必须显式写 `to_int`）。

### `float` 上的方法（本 ADR 之后补的）

第一版明确留白："float 一个方法都没有，`1.5.abs()` 是编译错误"——理由是不想挂半套
（`clamp` / `min` / `max` 的 `NaN` 口径没定）。后来补上，仍然走 `CORE_HOSTS`、
仍然不受 feature 控制：

| 方法 | 口径 |
| --- | --- |
| `abs()` / `floor()` / `ceil()` / `round()` | 与 `math::*` 同源（`f64::round` 是四舍五入、远离零） |
| `sqrt()` | 负数给 `NaN`，**不报错** —— IEEE 的取值，不是用错接口 |
| `min(o)` / `max(o)` | 只收 `float`；`x.min(1)`（int）是编译错误，与 `1.5 & 1` 一个立场 |
| `to_int()` | 截断（向零），和 `to_int(x)` 一致；要四舍五入写 `x.round().to_int()` |
| `to_string()` | 复用 `rua_vm::fmt_float`（`print` 也走它），整数值打成 `3` 不是 `3.0` |

`clamp` 仍然只属于 `int`：`lo > hi` 报错这条口径在 float 上要额外回答 `NaN` 的排序，
那是 `f64::clamp` 也没有答案的问题，不硬塞。

## 二、运行期分派：数字也走注册表

`CallMethodDyn` 原来只把 `Str` 分给 `type_methods`，其余落到"对象"路径，
数字撞上去会报"动态分派只认 struct 实例"。现在补一支：

```rust
if let Value::Int(_) | Value::Float(_) = self.stack[r!(a + 1)] { ... }
```

按**运行期**的值类型分桶（`int` / `float`），不按静态标注：`number` 标注的变量
装的可能是一个 int 也可能是一个 float，而 `abs` 两边以后不是同一份实现。

## 三、静态层：在检查期点出"没有这个方法"

以前 `"abc".abs()` 能过检查：`abs` 现在是全局符号（`int` 的方法名），
emit 那边"名字查不到才算没有方法"的判断因此失效，错误被推到运行期，
还说成"宿主没挂这个实现"——把人往"忘了 `std::install`"的方向带。

改法：分析层的 `MethodCall` 里，接收者是内建类型（`string` / `int` / `float`）
且 `builtin_methods` 表里没有这个方法时，直接报
`` `{ty}` 没有方法 `{name}` ``。`array` / `dict` 仍先走 `container_method`
（它们的方法契约写在 VM 里，会给出"有：len / push / ..."这种可用清单）。

同时把 VM 那句"（宿主没挂这个实现 —— `rua-std` 的 `install` 要跑过）"删掉。
它对"忘了 install"有用，但对"方法根本不存在"（`for x in 3` 里的 `next`）
是误导。静态层现在能点出绝大多数写错的名字，运行期说事实就够。

## 四、`array.slice(start, len)`

```rua
let xs = [10, 20, 30, 40, 50];
xs.slice(1, 3);   // [20, 30, 40]
xs.slice(3, 99);  // [40, 50]   越界截断
```

两个决定：

1. **第二个参数是长度，不是结束下标**。和 `string.substr(start, len)` 一致 ——
   语言里凡是"取一段"都写长度。和 JS / Python 的 `slice(start, end)` 不同，
   写的时候要注意。
2. **返回新数组，不是视图**。`array` 在语言里是值语义的宿主对象（没有引用语义），
   开视图会引出"改了切片原数组也变"的意外。代价是一次拷贝，和 `push` / `pop`
   改的是同一个对象这件事不冲突：那是同一个数组上的原地操作。

负数下标报错，越界截断 —— 和 `substr` 同口径。

实现上它是 `type_methods["array"]` 上的一条（`install_core` 挂的），
走的是数组分支里"std 挂的方法优先"那条现有路径，VM 不用改。

## 未覆盖

- `array.sort` / `map` / `filter`：需要"宿主函数回调脚本闭包"，先定借用形态
  （新指令 vs `Rc<RefCell<Vm>>`），单独一份。
- `float` 上的方法：等 `clamp` / `min` / `max` 的混类型口径定了再一起加。
- `dict` 上的方法：`remove` / `entries` 仍是 VM 硬编码，没进注册表。
- AOT。
