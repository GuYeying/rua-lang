# 数组

> [English](../arrays.html)

```rua
{{#include ../../examples/arrays.rua}}
```

输出：

```text
3
[6, 2, 4]
[3, 2]
6
[1, 2, 3]
[1, 2, 3, 4]
1
```

## 基本操作

```rua
let xs = [3, 1, 2];
xs.push(4);
print(xs);            // [3, 1, 2, 4]
print(xs.len());      // 4
print(xs[0]);         // 3
xs[0] = 30;           // 下标可写
```

## 方法表

| 方法 | 说明 |
| --- | --- |
| `len()` | 长度 |
| `push(v)` / `pop()` | 尾部进出，空数组 `pop` 返回 `None` |
| `insert(i, v)` / `remove(i)` | 中间插删，`remove` 返回被删元素 |
| `contains(v)` | 是否存在 |
| `map(f)` / `filter(f)` / `flat_map(f)` / `reduce(init, f)` | 集合管道，返回新数组 |
| `for_each(f)` | 只要副作用，不返回数组（`f` 的返回值丢掉） |
| `sort()` / `sort(cmp)` | 原地排序 |

## 集合管道

```rua
let n = [3, 1, 2];
print(n.map(|x: int| -> int { x * 2 }));      // [6, 2, 4]
print(n.filter(|x: int| -> bool { x > 1 }));  // [3, 2]
print(n.reduce(0, |a: int, b: int| -> int { a + b }));  // 6
```

`map` / `filter` 返回**新数组**，原数组不动。`sort` 是**原地**的——它是唯一会改原数组的方法。

`sort(cmp)` 传入比较函数，返回负数表示 `a` 在前：

```rua
n.sort(|a: int, b: int| -> int { b - a });    // 降序
```

## 空字面量

```rua
let xs: array<int> = [];      // 有元素类型
let ys = [];                  // 没有，元素是动态的
```

第一种把元素类型写死了：`xs.push("a")` 当场报 `expected int, found string`，取出来的 `xs[0]` 就是 `int`，直接能做算术。

第二种什么都没说。往里推什么都能过，`ys[0]` 也是动态的——`ys[0] + 1` 照样跑（运行期看值），但要交给要求 `int` 的地方，就得自己断言：

```rua
let n: int = ys[0];         // 编译失败
let n: int = ys[0] as int;  // 通过
```

这就是[类型](./typing.md)那章的断链：容器下标是断点之一，`as` 是接上的地方。元素类型没定，这个数组就一直是"什么都能装"。

## 越界是运行时错误

```rua
xs[10]
```

```text
runtime error: index out of bounds (4:12): index 10 is out of bounds (length 3)
```

带行列号，退出码 1。**不返回 `None`**——这点和字典不同：数组越界说明下标算错了，继续跑没有意义。

## 下一章

数组按下标取，字典按名字取。