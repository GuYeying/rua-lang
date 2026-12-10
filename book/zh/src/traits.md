# trait

> [English](../traits.html)

```rua
{{#include ../../examples/traits.rua}}
```

输出：

```text
12.56636
9
12.56636
```

## 声明方法，不带体

```rua
trait Area {
    fn area(self) -> float
}
```

注意结尾**没有分号，也没有花括号**。这两种写法都会报错：

```text
error: a trait body may only contain method declarations, found `;`
error: trait methods cannot have a body (Rua has no default methods)
```

没有默认方法是刻意的：默认方法会让"这个类型到底跑的是哪份实现"需要跳好几层才能确认。

## 实现

```rua
impl Area for Circle {
    fn area(self) -> float {
        return 3.14159 * self.r * self.r;
    }
}
```

签名必须和 trait 里完全一致，否则编译失败。

## `has` 是断言，不是判断

这条最容易误解：

```rua
let checked = c has Area;      // 通过：checked 就是 c
print(checked.area());
```

`c has Area` 的**结果还是 `c`**，只是静态类型被收窄成"实现了 `Area` 的那个类型"。没实现就直接中断：

```text
runtime error: error raised by script (14:14): `has` assertion failed: this value does not implement Area
```

所以不能写 `if c has Area { }`——`has` 返回的不是 bool，条件判断会报"分支条件必须是 bool"。

想要"有就做、没有就跳过"，只能靠 `match` 的 `dyn` 模式（见[模式匹配](./pattern_matching.md)）。

## 只认 trait 名

```rua
c has Circle        // 编译失败：未定义的 trait `Circle`
c has int           // 编译失败：未定义的 trait `int`
```

`has` 右边必须是 trait。要判断"是不是某个具体类型"，用 `as`。

## 下一章

trait 收窄了类型，而 `match` 是唯一能把 enum 拆开的地方。这两件事合起来就是模式匹配。