# 标准库

> [English](../std.html)

```rua
{{#include ../../examples/std.rua}}
```

输出：

```text
7
2
1
5
true
```

## 有什么

| 模块 | 内容 |
| --- | --- |
| `std::math` | `abs` / `min` / `max` / `clamp` 等 |
| `std::string` | `split` / `trim` / `replace` / `parse_int` … |
| `std::time` | `now_ms` 等 |
| `std::env` | `args` / 环境变量 |
| `std::path` | 路径拼接与判断 |
| `std::process` | `exit` |
| `std::thread` | 线程相关 |
| `std::result` | `Result` / `Ok` / `Err` |
| `std::io` | 文件读写（**feature 门控**） |

## 两种调用形式

`std::math` 里的函数可以用模块形式，而 `std::string` 的函数还能用方法形式：

```rua
use std::math;
math::abs(-7)          // 模块形式

"a,b".split(",")       // 方法形式，等价于 string::split("a,b", ",")
n.clamp(0, 5)          // 同理
```

规则是：函数第一个参数是 `string` 或数字，就能写成方法。这是语法糖，编出来是同一个调用。

## 数字方法

| 方法 | 作用 |
| --- | --- |
| `abs()` | 绝对值 |
| `clamp(lo, hi)` | 夹到区间内 |
| `to_string()` | 转字符串 |
| `min` / `max` | 用 `math::min(a, b)` |

## 边界

标准库的定位是"嵌入式语言的最小集"，不是"什么都能干"：

- 没有文件/网络/进程的默认权限——`std::io` 要显式开 feature
- 没有随机数（会破坏可复现性）
- 没有正则、JSON、时间格式化

需要这些就把宿主函数接进来，见[嵌入宿主](./embed_setup.md)。

## 下一章

标准库之外，还有几个不占模块的"语言级内建"。下一章列全。