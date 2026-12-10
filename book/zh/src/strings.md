# 字符串

> [English](../strings.html)

```rua
{{#include ../../examples/strings.rua}}
```

输出：

```text
3
2
Rua!
RUA
["a", "b", "c"]
3
12
None
42
```

## 长度是字符数，不是字节数

`"汉字".len()` 是 **2**，不是 6。

这条贯穿整个字符串 API：`substr` 的起点、`index_of` 返回的下标，全是字符下标。理由是脚本看到的是文本，泄漏 UTF-8 字节偏移只会写出"中文错位"的 bug。

## 插值

```rua
let name = "Rua";
print("hello, {name}!");      // hello, Rua!
print("1 + 2 = {1 + 2}");     // 1 + 2 = 3
```

花括号里是**表达式**，不只是变量名。这是唯一的格式化手段，没有 `format!`。

## 方法表

| 方法 | 返回 | 说明 |
| --- | --- | --- |
| `len()` | `int` | 字符数 |
| `substr(start, len)` | `string` | 按字符切片 |
| `split(sep)` | `array<string>` | |
| `trim()` | `string` | 去两端空白 |
| `to_upper()` / `to_lower()` | `string` | |
| `replace(from, to)` | `string` | |
| `repeat(n)` | `string` | |
| `contains(part)` | `bool` | |
| `starts_with(p)` / `ends_with(p)` | `bool` | |
| `index_of(part)` | `int` | 找不到给 **-1** |
| `count(part)` | `int` | 出现次数，不分配 |
| `parse_int()` | `int?` | |
| `parse_float()` | `float?` | |

## 解析失败给 None

```rua
"12".parse_int()      // 12
"abc".parse_int()     // None
```

**不是**运行时错误。用户输入、文件内容写错是"数据问题"，不是程序写错了——这条分界和[错误处理](./errors.md)一致。

## `+` 只拼字符串

```rua
"a" + 1               // 编译失败
```

```text
error: `+` cannot be used with string and int
```

要 `"a" + (1).to_string()`。这条限制让 `+` 的行为永远确定：不会因为操作数顺序不同而隐式转换。

## 没有可变字符串

`acc = acc + "x"` 每次都新建一个串。实测在热循环里做累加，内存按**每次约 3.7KB** 线性涨——先撞内存墙，不是 CPU。

要拼接大量文本，把片段收进数组，最后 `join`。

## 下一章

字符串和数字都算"值"。运算符决定这些值怎么组合。