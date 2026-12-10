# 标注是契约，推导是暂定

> [English](../typing.html)

这是 Rua 类型系统唯一需要记住的规则：**写出来的标注是硬的，推导出来的是软的**。

```rua
{{#include ../../examples/typing.rua}}
```

输出：

```text
3
1
放宽了
30
[]
```

## 标注 = 契约

`fn add(a: int, b: int) -> int` 一旦写上，传错就编译期拦：

```text
error: argument type mismatch: expected int, found string
   2 | fn main() -> int { print(add("x", "y")); 0 }
                                    ^~~
error: argument type mismatch: expected int, found string
   2 | fn main() -> int { print(add("x", "y")); 0 }
                                         ^~~
check failed: 2 error(s), 0 warning(s), 2 modules
```

两个参数各报一条，位置精确到列。

## 推导 = 暂定

不写标注，类型只是"目前看到的形状"：

```rua
let x = 1;             // 现在看成 int
x = "放宽了";          // 不报错
```

赋进别的类型时，变量自动放宽成 `any?`——程序不会因为这一行编译不过。

放宽的规则：

| 情况 | 结果 |
| --- | --- |
| 同类型 | 不变 |
| 加 `None` | `T?` |
| 跨类型 | `any?` |

## 为什么要这么设计

嵌入式脚本的价值是"改一行就生效"。如果推导出的类型是硬的，那么在某分支里写一句 `x = None` 就可能让整个脚本编译不过——而写脚本的人往往只是想清空一下。

代价是推导信息会随赋值逐渐失效。**想保住类型，就写标注。**

## 推导链会断，`as` 是接上的地方

推不出的值要进确定类型的位置，必须显式断言：

```rua
let v: any = 3;
take_int(v as int);    // 通过，运行期验一次
take_int(v);           // 编译失败
```

```text
error: argument type is unknown: it cannot be inferred here — to pass it to `int`, add an `as int` assertion
```

链断在四处：没标注的函数参数（`fn f(x)` 里的 `x` 是 `any`）、从 `any` 里取出来的值、`dict` 下标取出来的值、跨模块的函数值（模块符号表只装本模块，签名拿不到）。

断了不等于报错。`print(x)` 照样能跑，`x` 走到哪儿都是动态的；只是要把它放进要求 `int` 的位置，就得有人明确担保。

担保就是 `as`，一次管两头：

```rua
let v: any = 3;
let n = v as int;
print(n + 1);          // 4
```

编译期把 `n` 定成 `int`，往后都按 `int` 查——`n.nope` 在这一行就报「`int` has no field `nope`」，不会放到运行期。运行期 `as` 再自己演一遍，值不是 `int` 就停下：

```text
runtime error: error raised by script (3:13): `as` assertion failed: this value is not int (or its elements are not)
```

## 断言不改写变量

`as` 是表达式，作用域只有那一个值。同一个变量断言两次不同类型，互不影响：

```rua
let x = 1;
let _ = x as int;      // 只担保这一处
x = "abc";             // 不违约：x 本来就是"暂定 int"，放宽是允许的
```

代价在错误位置：编译期既然认了 `int`，后面报的都是 `int` 上的错，而真因在断言那一行。两处隔着几行，读报错时记得往回看。

## 什么时候必须写标注

- 空容器：`let xs: array<int> = [];`
- 想保住类型、不让后续赋值放宽
- 函数参数（不标注就是 `any`）

## 下一章

标注的两种状态——"有值"和"可能没有"——值得单独说。接下来看 `any` 和 `None`。
