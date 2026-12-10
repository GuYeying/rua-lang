# 断言：as 与 has

> [English](../assertions.html)

```rua
{{#include ../../examples/assertions.rua}}
```

输出：

```text
3
12.56636
```

## `as` 验类型

```rua
let v: any = 3;
print(v as int);        // 3
```

`as` 不改值，只验一次："这个值真的是 int 吗"。不是就中断：

```text
runtime error: error raised by script (3:11): `as` assertion failed: this value is not int (or its elements are not)
```

"或者它里面的元素不是"这句是给容器准备的：`as array<int>` 会递归检查每个元素。

## `has` 验 trait

```rua
let c: any = Circle { r: 2.0 };
let sure = c has Area;      // sure 是"实现了 Area 的 Circle"
print(sure.area());
```

`has` 的返回值是被检查的值本身，只是静态类型更窄了。所以它能让你接着调方法——这是它比 `as` 更有用的地方。

失败时：

```text
runtime error: error raised by script (14:14): `has` assertion failed: this value does not implement Area
```

## 两个都是"断言"，不是"判断"

| 想干的事 | 写法 |
| --- | --- |
| 确认是某类型，不是就崩 | `v as int` |
| 确认实现了某 trait，否则崩 | `v has Area` |
| 分支处理两种情况 | `match` |

`as` / `has` 都不会返回 `bool`。想分流就 `match`，想"错了就停"就用断言。

静态层能证明恒真时，`as` 会被优化掉；能证明恒假时，直接编译失败：

```text
error: `as` always fails: the static type here is int, not Id
```

## 转换不等于断言

要**改值**用函数，不要用 `as`：

```rua
print(to_int(3.9));     // 3，向零截断
print(to_float(3));     // 3
```

`as` 说"它本来就是"，`to_int` 说"把它变成"。分开之后读代码不用回看静态类型。

## 下一章

类型说完，看类型名本身能不能省事：类型别名。