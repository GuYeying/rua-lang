# 枚举

> [English](../enums.html)

```rua
{{#include ../../examples/enums.rua}}
```

输出：

```text
3.14159
6
0
```

## 变体有三种形态

```rua
enum Shape {
    Circle(float),                  // 一个载荷
    Rect { w: float, h: float },    // 命名字段
    Empty,                          // 没有载荷
}
```

三种可以混在同一个 enum 里。运行期统一是"对象 + tag"，形态只影响你怎么读它。

## 构造要带枚举名

```rua
Shape::Circle(1.0)
Shape::Rect { w: 2.0, h: 3.0 }
Shape::Empty
```

只写 `Circle(1.0)` 编译不过——`Circle` 不在作用域里。

## 和 struct 的分工

| | struct | enum |
| --- | --- | --- |
| 意思是 | **所有**字段同时存在 | **只有一个**变体存在 |
| 构造 | `Point { x: 1, y: 2 }` | `Shape::Circle(1.0)` |
| 取值 | `p.x` | 只能 `match` |

enum 的值不能直接 `.字段` 取——因为静态层不知道它是哪个变体。必须先 `match`。

## `print` 也只给标签

```rua
print(Shape::Circle(1.5));      // <Shape#0>
```

和 struct 一样。`Result` 之所以能打印成 `Ok(1)`，是因为标准库给它写了 `Display`。

## 穷尽检查

`match` 一个 enum 时，所有变体都要有分支，否则编译失败：

```text
error: `match` is not exhaustive: enum `Shape` still has variant(s) `Empty` without an arm (add them, or add a `_ => ...` arm)
```

这不是风格要求，是 `match` 的返回值类型能不能定下来的前提。

## 下一章

enum 给了"多种形态"，trait 给"多种类型共享一套方法"。