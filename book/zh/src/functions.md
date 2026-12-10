# 函数

> [English](../functions.html)

```rua
{{#include ../../examples/functions.rua}}
```

输出：

```text
25
120
36
49
```

## 返回值和尾表达式

两种写法都行：

```rua
fn square(x: int) -> int {
    return x * x;
}

fn square2(x: int) -> int {
    x * x            // 尾表达式就是返回值
}
```

函数体最后一个表达式的值就是返回值。有 `return` 时按 `return` 走。

## 没有默认参数

```rua
fn f(a: int, b: int = 1) -> int { ... }    // 编译失败
```

```text
error: parameter list: expected `)`, found `=`
```

也不支持可变参数。要可选行为，就写两个函数或者传 `None`：

```rua
fn f(a: int, b: int?) -> int {
    if b == None {
        return a;
    }
    return a + (b as int);
}
```

## 函数是第一类值

```rua
let g = square;
print(g(7));               // 49
xs.map(square);            // 也能直接当参数传
```

类型是 `function(int) -> int`，可以写进参数标注：

```rua
fn apply(f: function(int) -> int, x: int) -> int {
    return f(x);
}
```

## 递归

没有尾调用优化，但**帧在堆上**，不占 OS 栈。实测 100 万层递归 236ms 正常返回。

## 下一章

函数名要提前定义才能用，但有时想把"一段逻辑"就地写出来——那就是闭包。