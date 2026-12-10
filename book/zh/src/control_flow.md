# 控制流

> [English](../control_flow.html)

```rua
{{#include ../../examples/control_flow.rua}}
```

输出：

```text
正
正
3
0
1
2
10
20
0
```

## if 是表达式

`if` 能出值，所以不用写"三元运算符"：

```rua
let s = if n > 0 { "正" } else { "负" };
```

前提是**两个分支类型一致**。不一致时静态检查会拒，不会悄悄退化成 `any`。

## 循环只有三种

`while` / `loop` / `for`，没有 `do-while`。

`for` 遍历区间和数组：

```rua
for k in 0..3 { }        // 0, 1, 2
for x in [10, 20] { }    // 元素
```

`0..3` 是区间，**没有运行期表示**——`..` 只是 `for` 的语法，写成 `let r = 0..3;` 会报错。这一条和 Rust 不同，原因是没有一个值得为它存在的 `Range` 类型。

## break 不带值

这条要单独说，因为它和 Rust 不一样：

```rua
let v = loop { break 7; };      // 编译失败
```

```text
error: a loop cannot produce a value: `break` takes no value (`for` / `while` / `loop` only break out)
```

Rust 里 `loop { break 7 }` 是 `i32`。Rua 拒掉它，是因为运行期 `break 7` 的 `7` 求值完就丢了，而静态层会以为 `v` 是 `int`——**静默错**。与其留一个"看起来能带值"的坑，不如当场拦住。

要从循环里取值，用变量：

```rua
let found = -1;
for x in xs {
    if x > 100 {
        found = x;
        break;
    }
}
```

## 没有标签循环

`break` / `continue` 只作用于最内层。嵌套两层要跳出时，用标志位或抽成函数——这是为了让控制流的图始终能一眼看完。

## 下一章

控制流让代码有了分叉，接下来看怎么把逻辑收进可复用的单元：函数。
