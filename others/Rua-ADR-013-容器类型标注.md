# ADR-013：容器类型标注 `array<T>` / `dict<K, V>`

- 状态：已实现
- 日期：2026-12-04
- 影响面：`rua-syntax`（`TypeRef.args`、`parse_type`）、`rua-analysis`（`Ty`、`compatible`、下标推导）、`rua-compile`（`emit`）

## 背景

`array` 和 `dict` 是内建类型，但元素/值类型永远是 `Dynamic`：

```rua
fn sum(a: array) -> int {
    let s = 0;
    let i = 0;
    while i < a.len() {
        s += a[i];      // a[i] 是动态 —— 每次加都要现判类型
        i += 1;
    }
    s
}
```

写 `array` 的人和写 `array<int>` 的人想要的不是同一件事。前者是"随便什么数组"，
后者是"这里只放整数，`a[i]` 请当整数处理"。

## 决定

引入**契约注解**，不是泛型：

```rua
fn sum(a: array<int>) -> int { ... }
fn total(m: dict<string, int>) -> int { ... }

struct Grid { cells: array<array<int>> }
struct Bag { counts: dict<string, int> }
```

**注解不改变运行期表示。** `array<int>` 在 VM 里就是普通数组，
元素还是 16 字节的 `Value`，`a[i]` 还是走 `ArrayGet`。

它唯一的作用是让静态类型已知，从而：

1. `a[i]` 推导成 `int`，后续 `s += a[i]` 能用整数路径；
2. 传错元素类型**在编译期**报出来；
3. JIT/AOT 拿到 `SlotType`，能生成不检查的代码。

## 三条红线

这三条是为了防止"契约注解"慢慢长成"泛型"，那时候代码份数会按实例数量膨胀。

### 1. 不改变表示

`array<int>` 不会变成 `Vec<i64>`。想要平坦数组是另一个工程
（要重做 GC 布局、要处理 `array<any>` 与 `array<int>` 的别名），v1 不做。

推论：`as array<int>` 只检查"是不是数组"，不逐元素验证类型。

### 2. 只静态检查，不运行期检查

`a.push("x")` 在 `a: array<int>` 上**目前不会报错** —— 方法调用走内建路径，
元素检查还没接。这是已知缺口，不是设计意图。

反过来，**从 `any` 来的容器不做任何检查**：

```rua
fn f(v: any) { v[0] + 1 }    // v[0] 是动态，放行
```

半强类型的规矩不变：类型链一断就放行。

### 3. 不做 `impl Trait` 作为容器实参

`array<impl Handler>` 是存在类型，Rua 没有泛型容器去承载它。
要写就写 `array<Handler>`（trait 对象）。

同时修了一处旧账：`impl Shape` 作为参数类型，以前被抹成 `object`，
把 trait 身份丢了。现在保留成 `Named("Shape")`，这样 `array<impl Shape>`
即使不推荐也至少不会静默退化。

## 兼容规则

`compatible` 里的容器规则：

| 左 | 右 | 兼容 |
| --- | --- | --- |
| `array` | `array<int>` | 是（子类型） |
| `array<int>` | `array<any>` | 是（协变，`any` 放行） |
| `array<int>` | `array<float>` | **否** |
| `array<int>` | `array<int>` | 是 |
| `dict<string,int>` | `dict<string,string>` | **否** |

协变在这里是安全的，因为容器是只读比较——Rua 没有"把 `array<any>` 当
`array<int>` 写回去"的路径（`push` 的类型是元素类型，不是容器类型）。

## 字面量为什么不推元素类型

`[1, 2, 3]` 完全可以推成 `array<int>`，但**故意不推**。

推了就等于给没写注解的代码加了隐式契约：

```rua
let a = [1];        // 若推成 array<int>
a.push("x");        // 就报错了 —— 但用户什么都没标注
```

这违背"标注才检查"的基本原则，也违背 `03-与-Rust-的差异.md` 里
"类型标注是提示不是契约"的表述。

所以：**字面量永远是 `array` / `dict`，只有写出来的 `array<T>` 才是契约。**

代价是 `sum(["a"])` 检查不到 —— 字面量没有元素类型，`Array` 与
`ArrayOf(Int)` 兼容，放行。这是契约注解的固有边界：它只约束标注过的地方。

## 实现要点

- `TypeRef` 加 `args: Vec<TypeRef>`，`parse_type` 在类型名后认 `<...>`。
- `Ty` 加 `ArrayOf(Box<Ty>)` / `DictOf(Box<Ty>, Box<Ty>)`。
- `Ty::type_id()` 对两者返回数组/字典的编号（运行期同一件事）。
- 下标推导：`ArrayOf(t)` → `t`，`DictOf(_, v)` → `v`；无实参仍是 `Dynamic`。
- 键类型参与下标检查：`dict<string, int>` 收 `1` 报错。

## 内建方法的静态面

容器标注的第二层收益：标了 `array<int>` 之后，内建方法也能查。此前这些方法
一律返回 `Dynamic`，于是 `a.push("x")` 一声不响、`a.pop()` 推不出类型。

契约的源头在 VM（`array_method` / `dict_method` 按方法名内联实现），没有
descriptor 可查，所以编译器这边复述一份：

| 写法 | 静态 |
| --- | --- |
| `push(v)` / `insert(i, v)` / `contains(v)` | 参数按元素类型查；`None` / `None` / `bool` |
| `pop()` / `remove(i)` | `T?` / `T` |
| `len()` | `int` |
| `has(k)`（dict） | 参数按 `K` 查，`bool` |
| `keys()` / `values()`（dict） | `array<K>` / `array<V>` |
| `for v in a` | `v` 是 `T` |

方法名、参数个数也一并查：`a.foo()` 报"array 没有方法 `foo`（有：…）"。

裸 `array` / `dict`（没标注）没有元素类型，只查方法名与参数个数 —— 与
ADR-013 的"只约束标注过的地方"一致，不会因为一个没写的契约报错。

## 测试

`crates/rua/tests/e2e.rs`：

- `array_element_type_feeds_checks`
- `dict_key_type_is_checked`
- `nested_container_runs`
- `array_of_int_is_assignable_to_array`
