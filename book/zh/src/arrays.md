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

## 什么时候换成 `column<P>`

如果这批数据你**总是整批过一遍、只碰某几个字段**（血量、位置、血量总和），
`array<P>` 是行式存储：每个对象约 96 字节摊在内存里，读一列要跳 20 万次。

`column<P>` 按列存，读一列就是顺着一条连续内存走：

```rua
struct P { hp: int, mp: int }

let ps: array<P> = [...];
let c: column<P> = ps.to_column();
let hps = c.map(|p: P| -> int { p.hp });   // 3.7 ns/元素，比行式数组快 10 倍
```

规矩只有一条，但必须记住：**`c[i]` 读出来是拷贝，改它不回写**。

```rua
let p = c[0];
p.hp = 99;        // 改的是这份拷贝
c[0] = p;         // 这样才写回去
```

反过来的代价：随机取一行改一个字段，列式比行式**贵约 7 倍**（要跨 N 列各取一格再拼对象）。
所以按访问模式选：整批读字段用 `column<P>`，按行随手改还是 `array<P>`。

### 从空列开始

逐帧往同一批列里灌数据时，起点是空列。空列里没有行、推不出形状，所以形状取自**标注**：

```rua
let c: column<P> = [];      // 空列，形状 = P 的字段表
c.push(P { hp: 10, mp: 1 });  // 之后照常
```

注意 `[].to_column()` 仍然报错：它是"按现有的行翻成列"，没有行就没得翻。
"按类型新建"和"按行翻"是两件事，写法也分开。

`filter` / `reduce` / `sort_by` 在列上也能用，它们内部先 `to_array()`，
结果和行式数组逐位相同，只是没走列式快路径。完整样例见 `examples/column.rua`，
机制细节见[执行模型](./execution_model.md)。

## 下一章

数组按下标取，字典按名字取。