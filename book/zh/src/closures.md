# 闭包

> [English](../closures.html)

```rua
{{#include ../../examples/closures.rua}}
```

输出：

```text
6
15
[11, 12, 13]
6
```

## 形状

```rua
|x: int| -> int { x * 2 }
```

三段：竖线里的参数、`->` 后的返回类型、花括号里的体。

返回类型可以省，静态层从体推：

```rua
let f = |x: int| { x + 1 };      // 推成 int
```

闭包体里可以用 `return` 提前返回，`return` 按闭包自己的返回类型检查。不返回值
可以写 `-> void` / `-> None`，也可以直接省略：

```rua
let find = |xs: array<int>, target: int| -> int {
    let i = 0;
    while i < xs.len() {
        if xs[i] == target { return i; }
        i = i + 1;
    }
    return -1;
};
```

参数类型**不能省**。省了就不知道 `x` 是什么，`x + 1` 也定不下来。

## 捕获

闭包能读外面定义的变量：

```rua
let base = 10;
let add_base = |x: int| -> int { x + base };
```

捕获的是**值的一份拷贝**，不是引用。所以闭包创建后再改 `base`，闭包里还是旧值。

这个取舍让闭包能安全地存进数组、传给别人——不用担心有人在你背后改了变量。

## 和集合管道配合

```rua
xs.map(|x: int| -> int { x + base });
xs.reduce(0, |acc: int, x: int| -> int { acc + x });
```

`map` / `filter` / `reduce` / `sort(cmp)` 都吃闭包，这是脚本里最常用的形态。

## 下一章

函数和闭包都在"行为"这一侧。接下来看"数据"这一侧：struct。