# 数组

```rua
{{#include examples/arrays.rua}}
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
let xs: array<int> = [];      // 推荐：明确元素类型
let ys = [];                  // 也能用，push 时按第一个元素定型
```

## 越界是运行时错误

```rua
xs[10]
```

```text
运行时错误：下标越界 (3:11): 下标 10 越界（长度 3）
```

带行列号，退出码 1。**不返回 `None`**——这点和字典不同：数组越界说明下标算错了，继续跑没有意义。

## 下一章

数组按下标取，字典按名字取。