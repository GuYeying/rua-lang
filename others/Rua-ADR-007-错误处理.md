# ADR-007：错误处理与空值

- 状态：已接受
- 日期：2026-12-03
- 依赖：ADR-004（调用约定）、ADR-005（指令集）

## 1. 问题

Rua 现在只有一种失败方式：运行时中止（`Panic` / `RuaError`）。脚本里任何"可预测的失败"——文件不存在、字符串解析失败、字典缺键——都只能让整个程序停下来。

需要补一层可恢复的错误通道，同时不破坏三个已定原则：

1. 无泛型（ADR-001 已否决）；
2. 半强类型，静态分析只产诊断，不做运行时检查；
3. 调用约定不动（`Call` 单返回值、寄存器窗口传参）。

## 2. 决策摘要

| 问题 | 决策 |
| --- | --- |
| 可预测失败 | `Result` 值，显式返回、显式检查 |
| 致命错误（bug） | `Panic`，中止并报行号，改代码重测 |
| 空值 | 复用现有 `Value::None`，不新增表示 |
| `Option` | 类型**标注**，不是类型；表示"此槽可能装 None" |
| `?` | 一条新指令 `TryPropagate` |
| 异常 / try-catch | 不做 |
| 用户自定义错误类型 | v1 不做（无泛型支撑） |

## 3. Option：`None` 是值，`Option` 是标注

`Value::None` 已经存在，且任何槽位都能装它。所以：

- **`None` 是值**，不是类型。
- **`Option` 是类型标注**，语义是"这个位置可能是 `None`，调用方必须处理"。
- `Option<Object>` 与 `None` 的取值集合相同：`{ None } ∪ Object`。你说的"None 等于 Option<Object>"成立。

**语法用已有的 `T?` 后缀，不引入 `Option<T>` 尖括号写法。** 解析器早就有 `TypeRef { nullable }`（`int?` 这种写法在设计文档 §3 里一直是合法的），所以 `Object?` 直接就是"可能是 `None` 的 Object"，不需要任何新语法。

这样三种写法各有明确含义：

| 写法 | 含义 |
| --- | --- |
| `-> int` | 一定返回 int，返回 `None` 是警告 |
| `-> int?` | 可能返回 int，也可能返回 `None` |
| `-> Result` | 可能失败，带原因 |

```rua
fn find(id: int) -> Player? {
    if id < 0 {
        return None;
    }
    return Player::load(id);
}

fn main() {
    let p = find(3);
    if p == None {
        print("没有");
        return;
    }
    print(p.name);
}
```

**运行期零成本**：`Option` 不改变 `Value` 的表示，不产生任何指令。它只参与静态诊断：

- 标注 `-> Option` 的函数里，`return None;` 合法；
- 标注 `-> int` 的函数里 `return None;` 产**警告**（不是错误，半强类型）；
- 对 `Option` 值直接访问字段或调用方法产**警告**（提示先判空）。

## 4. Result：用 Object 承载

不新增 `Value` 变体，不新增 GC 类型。`Result` 就是一个普通对象，带固定布局：

| 字段 | 类型 | 偏移 |
| --- | --- | --- |
| `ok` | `bool` | 0 |
| `value` | 任意 `Value` | 1 |

构造器是三个内建函数（走 `BUILTIN_BIT` 通道，与 `print` 同级）：

```rua
Ok(42)          // ok=true,  value=42
Err("no file")  // ok=false, value="no file"
Some(42)        // 就是 42 本身；仅为可读性保留，等价于直接写值
```

`Some(x)` 在编译期直接折叠成 `x`，**不产生任何指令**。它存在的唯一理由是让 `match Some(v) { ... }` 读起来对称。

`Result` 的方法（标准库，M4）：

```
.ok() -> bool
.is_ok() -> bool
.unwrap() -> 任意        // ok 为 false 时 Panic
.unwrap_or(default) -> 任意
```

## 5. `?`：TryPropagate

### 它解决什么

不用 `?`，每调一个可能失败的函数就要三行：

```rua
fn load(path: string) -> Result {
    let r = io::read(path);
    if !r.ok() {
        return r;
    }
    let text = r.unwrap();

    let r2 = text.parse_int();
    if !r2.ok() {
        return r2;
    }
    return Ok(r2.unwrap() * 2);
}
```

用 `?`，同样语义压成一行一件事：

```rua
fn load(path: string) -> Result {
    let text = io::read(path)?;
    let n = text.parse_int()?;
    return Ok(n * 2);
}
```

`expr?` 的含义是：**求值 `expr`；若它是失败的 `Result`，立刻把这个 `Result` 当作本函数的返回值返回；若成功，取出里面的值继续用。**

这就是"错误向上冒泡"，不需要栈展开、不需要异常表、不需要 `catch`。

### 指令

新增 `Op::TryPropagate = 0x7A`，编码 `a = dst, b = src`：

```
v = stack[src]
if v 是 Result 对象:
    if !v.fields[0].as_bool():
        unwind(v)                    // 失败：等价 Op::Return src
    else:
        stack[dst] = v.fields[1].clone()
elif v == None:
    unwind(Value::None)              // 空值：等价 Op::ReturnNone
else:
    stack[dst] = v                    // 普通值：直接透传
```

一条指令替代 `GetField + JumpIfNot + GetField` 三条，而且失败路径直接复用现成的 `unwind`。

三个分支正好对应 `?` 的两种用法：

> **以下三条已在 ADR-029 作废**，`?` 现在只剩 `None` 一条分支；保留原文作为设计演进记录。

- `Result?`：失败上抛 `Err`，成功取值；
- `Option?`：取到 `None` 上抛 `None`，有值则透传；
- 普通值（既不是 `Result` 也不是 `None`）直接过，所以 `?` 用在确定有值的表达式上不会崩。

"是不是 Result" 用 descriptor 的 `kind` 判断，不看字段形状——避免把一个恰好有 `ok` 字段的普通对象误判成 `Result`。

`expr?` 的编译：

```
t = expr()
TryPropagate dst, t
// 表达式的结果就是 dst
```

### 约束

> **本节已被 ADR-025（`Option` 退役）与 ADR-029（`?` 只管 `None`）两次修订。**
> 现行规则只有一条：`?` 只能出现在返回可空标注（`T?` / `any?`）的函数里，其余都是硬错误。

`?` 只能出现在返回类型标注为 `Result` **或 `Option`** 的函数里：

- 在 `-> Result` 函数里，`Err` 与 `None` 都向上返回（`None` 表示"这条路径提前结束了"）；
- 在 `-> Option` 函数里，`None` 向上返回；遇到 `Err` 是编译期警告（类型不匹配）；
- 在 `-> int` 这类普通函数里使用 `?` 是**硬错误**——把 `Err` 返回给一个不认 `Result` 的调用方等于丢错误。

## 6. 与 Panic 的分界

| 情况 | 手段 |
| --- | --- |
| 文件读不到、解析失败、键不存在、网络超时 | `Result` |
| 数组越界、除零、类型不匹配、`unwrap` 遇到 `Err`、不变量被破坏 | `Panic` |
| 参数不合法（业务校验） | `Result` |

判据一句话：**调用方"有合理的替代做法"就用 `Result`；调用方什么都做不了、只能改代码，就 `Panic`。**

这条要写进设计文档，作为标准库作者的统一口径。

## 7. 静态诊断（不是类型检查）

| 场景 | 级别 |
| --- | --- |
| `?` 用在既非 `Result` 也非 `Option` 的函数里 | 错误 |
| `?` 的操作数静态已知是普通值（非 `Result` / 非 `None`） | 警告（允许，但可能多余） |
| 标注 `-> Result` 却 `return 42;` | 警告 |
| 标注 `-> Option` 却在未判空时访问字段 | 警告 |
| `match` 缺少 `Ok`/`Err` 分支 | 警告 |
| 标注 `-> Option` 的函数里用 `?` 处理 `Err` | 警告（类型不匹配） |

全部是诊断，不影响代码生成。

## 8. 不做的事

- **不做 try/catch**：与 Rust 风格冲突，且需要栈展开，成本和语义负担都高。
- **不做 `Result<T, E>` 泛型**：无泛型是硬约束。
  > ⚠️ 部分推翻（ADR-079）：`Result<T, E>` 现在能标，但那只是**静态标注**
  > （`Ty::ResultOf`），没有单态化、没有按类型生成代码 —— 运行期仍是同一个
  > enum。本条针对的"泛型"仍然不做。
- **不做用户自定义错误类型**：v1 的 `Err` 载荷就是任意 `Value`，用字符串或对象都行。
- **不做隐式错误传播**（比如自动给每个调用加检查）：会让性能不可预测。

## 9. 对现有代码的影响

- `Value` 不变、`Arena` 不变、GC 不变。
- 新增 1 条指令（`TryPropagate`），指令总数 59 → 60。
- 新增 4 个内建（`Ok` / `Err` / `Some` / `Result` 构造），`BUILTIN_METHODS` 不变。
- `rua-std` 增加 `Result` 的 descriptor 注册，这是 `register()` 的第一批真实内容。

## 10. 验收标准

1. `Ok(1)` / `Err("x")` 能构造、能打印（打印为 `Ok(1)` / `Err("x")`）。
2. `?` 在成功路径上取出值，在失败路径上原样上抛。
3. 三层嵌套调用，底层 `Err` 能一路冒到顶层。
4. `?` 用在非 `Result` 函数里，编译期报错。
5. `Panic` 的行为不变，192 条既有测试全绿。
6. `01_int` 基准不因新增指令而变慢（`TryPropagate` 不在热路径上）。

---

## 11. 修订（ADR-025）：`Option` 名字退役

`Option` 从头到尾就只是 `T?` 的另一个写法（§3 自己写的是"`Option` 是类型标注，
不是类型"）。两套写法表达同一件事，`?` 的条件里还得列两个名字，所以删掉一个：

- **`Option` 不再是一个可写的类型名**。`fn f() -> Option` 报"没有 `Option` 类型"，
  提示写 `T?` / `any?`。
- **`Some(x)` 删除**。它本来就折叠成 `x`（§4），留着只会让人以为有包装。
  现在写到它会提示直接写值。
- `?` 的允许条件只剩两条：返回 `Result`，或返回可空标注（`T?` / `any?`）。
- `TryPropagate` 的运行期逻辑不变（`None` 上抛、`ok:false` 上抛、`ok:true` 取
  `value`、其它透传）—— 退役的只是名字，不是语义。
- 内建编号顺移：`ToIntVal` 8 / `ToFloatVal` 9 / `Implements` 10。

要"可能为空"就写 `T?`；要"带错误"就写 `Result`。这两件事本来就不该共用一套语法。

## 12. 修订（ADR-029）：`?` 只管 `None`

ADR-025 的最后一句"这两件事本来就不该共用一套语法"，被 ADR-029 落到了实处：
**`?` 从 `Result` 上撤出来，只处理 `None`**。

- **`?` 的规则只剩一条**：值是 `None` 就提前 `return None`，其余原样透传。
  `Ok(5)?` 还是 `Ok(5)`，既不解包载荷也不上抛 `Err`。
- **`?` 只能用在返回可空标注（`T?` / `any?`）的函数里**。§5 原来写"返回
  `Result` 或可空"两条，现在只剩后一条。
- **`TryPropagate` 去掉 `ok_tag`**：VM 不读 `$tag`、不看 `desc.name`，只判
  `None`。
- **`Result` 的错误传播是 `match` + `return`**，不再是 `?`：

      fn half(a: int) -> Result {
          return match divide(a, 2) {
              Ok(q) => Ok(q),
              Err(e) => Err(e),
          };
      }

§4 里"`?` 对 `Result` 的三条行为"（取 `Ok` 载荷、上抛 `Err`、整值上抛）作废，
其余（`Result` 的表示、`T?` 的可空标注、`None` 作值）继续有效。`Result` 本身
在 ADR-028 第 5 步之后已经是 `std.result` 里的普通 enum，ADR-029 只是把它最后一点
编译器特权收掉。
