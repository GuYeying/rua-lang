# 数字

> [English](../numbers.html)

## 只有 64 位

| 类型 | 底层 | 什么时候出现 |
| --- | --- | --- |
| `int` | `i64` | 整数字面量 |
| `float` | `f64` | 带小数点的字面量 |
| `number` | 盒装 | 运算类型不匹配时的兜底，几乎不会见到 |

**没有 `u8` / `u32` / `usize` / `i32`。** 只有 64 位宽度的两种。

这是刻意的：脚本层不该为位宽操心。需要位运算或定宽语义时，那部分逻辑应该留在 Rust 侧。

## 运算

```rua
{{#include ../../examples/numbers.rua}}
```

```text
$> rua run numbers.rua
43
8
2
43.5
7
0
2
3
3
2
42
```

两处需要留意：

- `42 / 5` 是 **8**，整数除法向零截断，不是 8.4
- `42 + 1.5` 是 **43.5**，混合运算自动升到 `float`

`%` 的行为跟着整数除法的符号走：`-7 % 5` 是 `-2`，不是 `3`。

## 溢出是错误

```rua
{{#include ../../examples/overflow.rua}}
```

```text
$> rua run overflow.rua
runtime error: integer overflow (3:11): `9223372036854775807 + 1` is outside the 64-bit integer range
```

不回绕、也不夹紧。

回绕是 C 的遗传病：`余额 - 价格` 在余额不够时变成一个天文数字，然后这个数字一路流到别的模块，报错点离现场几百行。夹紧更糟——它把错误变成一个合法的数字，连报错都没有。

要更大的范围用 `float`（有精度代价），或者把大数拆成两项自己管。

除零和溢出都不进 `Result`：它们是程序写错了，不是数据问题。

## 方法

`int` 上的：

| 方法 | 返回 | 备注 |
| --- | --- | --- |
| `abs()` | `int` | `i64::MIN` 取绝对值报溢出，不回绕 |
| `clamp(lo, hi)` | `int` | `lo > hi` 报错 |
| `min(x)` / `max(x)` | `int` | |
| `to_string()` | `string` | |
| `to_float()` | `float` | 超出 `f64` 精确范围会丢精度，不报错 |

`float` 上的：

| 方法 | 返回 | 备注 |
| --- | --- | --- |
| `abs()` / `floor()` / `ceil()` / `round()` | `float` | 与 `math::*` 同一份实现 |
| `sqrt()` | `float` | 负数是 `NaN`，不报错 |
| `min(x)` / `max(x)` | `float` | 只收 `float`，`x.min(1)` 是编译错误 |
| `to_int()` | `int` | 截断（向零），要四舍五入写 `x.round().to_int()` |
| `to_string()` | `string` | 整数值打成 `3` 而不是 `3.0` |

方法形式和 `std.math` 的函数形式是同一份实现，两套写法随便挑：

```rua
use std::math;

fn main() {
    let n = 7;
    print(math::abs(-n));            // 7，函数形式，需要 use
    print((-n).abs());               // 7，方法形式，不需要 use
    print(n.clamp(0, 5).to_string()); // "5"，链式只有方法形式顺手
}
```

`pow`、三角函数这类不在语言基本盘上的，仍然只有 `math::*` 函数形式。
