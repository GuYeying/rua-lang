# 与 Rust 的差异

Rua 的语法是"照 Rust 抄的"，所以**看着像、写起来经常不一样**。这篇按"从 Rust 过来最容易踩"的顺序排。

先记住一句话：**Rua 没有所有权系统，也没有泛型。** 这两条决定了下面 90% 的差异。

---

## 速查表

### 变量与类型

| Rust | Rua | 说明 |
| --- | --- | --- |
| `let mut x = 1;` | `let x = 1;` | **没有 `mut`**，`let` 默认可变 |
| `let x: i32 = 1;` | `let x: int = 1;` | 只有 `int`(=i64) / `float`(=f64) |
| `let s: &str = "a";` | `let s: string = "a";` | 只有一种字符串 |
| `let v: Vec<i32> = vec![];` | `let v: array<int> = [];` | 没有 `Vec`，用 `[]`；`array<T>` 是**标注**不是泛型 |
| `let m: HashMap<..> = HashMap::new();` | `let m: dict<string, int> = #{};` | 没有 `HashMap`，用 `#{}` |
| `let x: Option<i32> = None;` | `let x: int? = None;` | **没有 `Option`**：`None` 本身是值，`?` 后缀就是全部 |
| `x as i32` | `x as int` | **是断言，不是转换**：`1.9 as int` 直接 panic |
| `x as f64` | `to_float(x)` | Rust 的 `as` 兼转换，Rua 拆成两个：`as` 断言、`to_*` 转换 |
| `1.9 as i32`（截断） | `to_int(1.9)` | 得到 `1`。另外 `let a: float = 1;` 会自动提升成 `1.0` |
| `type Cells = Vec<Vec<i32>>;` | `type Cells = array<array<int>>;` | 同样只给类型起名字，编译期展开，运行期零痕迹 |
| `0..10` | ❌ | 没有区间表达式 |

### 函数与调用

| Rust | Rua |
| --- | --- |
| `fn f(x: i32) -> i32` | `fn f(x: int) -> int` |
| `fn f(x: i32) -> i32 { x }` | 一样（尾部表达式） |
| `fn f(x) {}` ❌ | `fn f(x) {}` ✅ **参数类型可省** |
| `println!("{}", x)` | `print(x)` —— **没有宏** |
| `format!("{}", x)` | `"{x}"` 插值 |
| `f(&x)` | `f(x)` —— 没有引用 |
| `x.clone()` | 不需要，直接传 |

### 类型与方法

| Rust | Rua |
| --- | --- |
| `impl P { fn m(&self) }` | `impl P { fn m(self) }` —— **`self` 必须显式写，没有 `&`** |
| `impl P { fn new() -> P }` | `impl P { fn new() -> P }` ✅ 一样 |
| `trait T { fn m(&self) -> i32; }` | `trait T { fn m(self) -> int }` —— **没有结尾分号** |
| `trait T { fn m(&self) {} }` | ❌ 没有默认方法实现 |
| `&dyn T` / `Box<dyn T>` | `T` —— 直接写 trait 名 |
| `#[derive(Debug)]` | ❌ 没有任何属性 |
| `enum E { A, B }` | 一样，但值是 `Object { $tag: 0 }`（不是 Rust 的 niche 优化） |
| `match x { E::A => .. }` | 一样，`m::E::A` 这种多段路径也认 |

### 错误处理

| Rust | Rua |
| --- | --- |
| `fn f() -> Result<i32, String>` | `fn f() -> Result<int, string>` —— 一样两个参数（**必须写满两个**，不约束的写 `any`）；运行期只有一个 enum（ADR-079） |
| `Ok(1)` / `Err(e)` | 一样 —— `Result` 是标准库 enum，`Ok` / `Err` 是它的变体 |
| `?` | 不一样：只管 `None`（返回类型要标 `T?` / `any?`），**不碰 `Result`** |
| `Option<T>` / `Some(x)` | ❌ **没有**：可能为空写 `T?`，值直接返回，不包 `Some` |
| `if let Some(v) = x` | ❌ 没有 `if let`，用 `match` + `_` |
| `unwrap()` / `expect()` | ❌ 没有；用 `match r { Ok(v) => .., Err(e) => .. }` |

### 模块

| Rust | Rua |
| --- | --- |
| `mod math;` + `math.rs` | 只有 `math.rua`，**不需要 `mod`** |
| `math/mod.rs` | ❌ 报"模块未找到" |
| `pub(crate)` / `pub(super)` | ❌ 只有 `pub` 和不写 |
| `use math::*;` | ❌ 被明确拒绝 |
| `crate::a::b` | `a::b` |

### 其它

| Rust | Rua |
| --- | --- |
| `&` / `*` / `&mut` | ❌ 没有引用语法 |
| 生命周期 `'a` | ❌ |
| 泛型 `<T>` | ❌ |
| `unsafe` | ❌ |
| `macro_rules!` | ❌ |
| `async` / `await` | ❌（关键字保留） |
| 闭包捕获 `move \|x\| x + k` | ❌ 不捕获；用"可调用对象" |
| `Drop` | 有 `drop` 约定，v1 未接 |
| 循环标签 `'outer:` | ❌ |
| `loop { }` | ✅ 一样 |
| `while` / `for x in arr` | ✅ 一样 |
| `if cond { } else if { }` | ✅ 一样（`if` 只接受 `bool`） |

---

## 八个最容易踩的

### 1. `let` 没有 `mut`

```rua
let x = 1;
x = 2;        // ✅ 合法
```

Rua 没有"不可变绑定"的概念。想要只读，只能靠命名约定；顶层可以用 `const` 声明编译期常量，但 `let` 本身没有不可变绑定。

### 2. 没有所有权，值随便传

```rua
struct P { x: int }

fn bump(p: P) {
    p.x = p.x + 1;      // 直接改
}

let p = P { x: 1 };
bump(p);
print(p.x);             // 2 —— 改到了
```

对象是 GC 管理的引用，传参就是拷一个指针。**没有 move 语义，没有借用检查**，也不会有 `borrow of moved value`。

代价是：编译期查不出别名问题，运行期靠 `GcRef` 的 `generation` 挡悬垂。

### 3. `self` 必须显式写，且不带 `&`

```rua
impl P {
    fn sum(self) -> int {          // 不是 &self
        return self.x + self.y;
    }
}
```

`self` 是第一个参数，占槽 0。没有 `self` 的函数是**关联函数**，用 `::` 调：

```rua
P::new(1, 2)      // 关联函数
p.sum()           // 方法
```

### 4. 没有泛型 → 容器不带元素类型

```rua
let a: array = [1, 2, 3];     // ✅
let b: [int] = [1, 2, 3];     // ❌ 语法错误
```

`array` / `dict` 就是名字，没有参数。元素类型全靠运行期。

### 5. `Result` 是标准库 enum

```rua
let r = divide(1, 0);

match r {
    Ok(v) => print(v),
    Err(e) => print("失败：" + e),
}
```

`Ok` / `Err` 是变体，不是 `#{ ok, value }` 的字典 —— 所以不能 `r["ok"]`。
好处是能穷尽检查（两个分支列全就不用写 `_`），也不会被业务字典里恰好同名的键误伤。

### 6. `?` 不管 `Result`，只管 `None`

Rust 的 `?` 是对返回类型的一次"尝试"：`Ok` 解包、`Err` 早退。Rua 没有 `Try`，
`?` 只剩一件事 —— 值是 `None` 就早退：

```rua
fn work(a: array<int>) -> int? {
    let x = a.pop()?;          // 空数组就在这里返回 None
    return x + 1;
}

fn boom(a: array<int>) -> Result {
    let x = a.pop()?;          // ❌ 编译错误：`Result` 不可空，接不住 None
}
```

所以 `Result` 的错误传播一律 `match` + `return`（见 §5 下面那段）：

```rua
fn work() -> Result {
    return match may_fail() {
        Ok(v) => Ok(v + 1),
        Err(e) => Err(e),
    };
}
```

`Ok(5)?` 不会变成 `5` —— 它就是 `Ok(5)`。

Rust 允许 `fn main() -> Result<(), E>`，Rua 的 `main` 也可以标 `-> Result`，但那样 `rua run` 不会打印错误，只返回这个 `Result` 值。

### 7. 没有宏，`println!` 不存在

```rua
print("x = {x}");        // ✅
println!("x = {}", x);   // ❌
```

所有"格式化"都靠字符串插值。插值只支持 `{}`，不支持 `{:?}` / `{:.2}` / `{>10}`。

### 8. 分号比 Rust 更严格

Rust 里 `let x = 1` 后面不写 `;` 只是"块的值变成 `()`"，Rua 直接报错：

```rua
fn f() {
    let a = 1        // ❌ 编译错误：`let` 语句必须以 `;` 结束
}
```

反过来，块状表达式（`if` / `match` / `{}`）作为语句时**不要**加分号。

---

## 类型标注是提示，不是契约

这条最反直觉，单独说。

```rua
fn f(n: int) -> int { return n; }

print(f(1.9));       // 输出 1.9，不报错
```

半强类型的实际行为是"**能查就查，查不到就放行**"。所以：

- 标注不能指望它拦住所有类型错误
- 真正的类型安全靠测试，不靠编译器
- 反过来好处是：动态代码（字典、`any`、trait 对象）写起来不会跟编译器打架

这和 Rust 的心智完全不同。**把 Rua 的标注当成"给读者和优化器看的注解"**更准确。

---

## 从 Rust 迁过来的改法

按这个顺序过一遍你的代码，能解决大部分报错：

1. 删掉所有 `mut`、`&`、`*`、`&mut`、生命周期。
2. `Vec<T>` → `array`，`HashMap<K,V>` → `dict`，`vec![]` → `[]`，`HashMap::new()` → `#{}`。
3. `i32/u32/usize/f64` → `int/float`。
4. `&str`/`String` → `string`；`format!` → 字符串插值。
5. `println!` → `print`。
6. `Result<T, E>` → `Result<T, E>`（一样，两个参数都得写；运行期不分参数化）；
   `Option<T>` → `T?`（没有 `Option` 这个类型）。
7. `enum` 基本能直接用（值变成对象，载荷都是 `any`）；`#[derive]` 没有。
8. `#[derive(...)]` 全删；需要 `Debug` 就自己写 `fn fmt`。
9. `mod xxx;` 全删；文件名就是模块名。
10. 闭包改可调用对象（`struct` + `impl { fn call(self, ..) }`）。
11. 所有 `x.method(&self)` 改成 `fn method(self)`。
12. 补分号。

改完还有报错，大概率落在三个地方：**泛型**（一律退成 `any` + `as`）、**`?` 的返回类型约束**（只能用在 `T?` 函数里），以及每个 `?` 都得展开成 `match` + `return`。
