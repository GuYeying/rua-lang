# 结构体

> [English](../structs.html)

```rua
{{#include ../../examples/structs.rua}}
```

输出：

```text
25
3
116
<Point#0>
true
```

## 定义与构造

```rua
struct Point {
    x: int,
    y: int,
}

let p = Point { x: 3, y: 4 };
```

字段类型必须写。没写就没法布局——`Point` 在运行期是一块定长对象，字段的类型决定它怎么存、GC 怎么扫。

## 字段可读写

```rua
print(p.x);        // 3
p.x = 10;          // 可写
```

没有 `mut`。可变性是默认的，就像变量一样。

## 方法是 `impl`

```rua
impl Point {
    fn len2(self) -> int {
        return self.x * self.x + self.y * self.y;
    }
}
```

`self` 是显式参数——没有隐式的 `this`，也没有 `&self` / `&mut self` 的区别。

## `==` 是逐字段比较

```rua
p == Point { x: 10, y: 4 }      // true
```

不用手写。`!=` 同理。

## `print` 不认识结构体

```rua
print(p);           // <Point#0>
```

`<Point#0>` 是"类型名 + 对象编号"。这是刻意的：自动展开字段会让日志依赖字段顺序，而且嵌套结构会打印成一大坨。

想看字段就挨个取，或者自己写一个 `Display`：

```rua
impl Display for Point {
    fn fmt(self) -> string {
        return "(" + self.x.to_string() + ", " + self.y.to_string() + ")";
    }
}
```

## 下一章

struct 是"这些都同时存在"。要表达"这些里只有一个"，用 enum。