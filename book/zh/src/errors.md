# 错误处理

> [English](../errors.html)

Rua 把"出错"分成两类，处理方式完全不同：

| 类型 | 例子 | 怎么处理 |
| --- | --- | --- |
| 程序写错了 | 越界、除零、溢出、断言失败 | 运行时错误，中断脚本，带行列号 |
| 数据不合预期 | 解析失败、查不到 | `Result` 或 `None`，由脚本决定 |

分界线是：**这个错误能不能被合理地处理**。下标越界时程序已经没有正确状态可言，继续跑只会把错误扩散；而"用户输入的不是数字"是正常业务分支。

## Result 是普通 enum

`std::result` 里就是一个 enum，没有任何语法特权：

```rua
{{#include ../../examples/errors.rua}}
```

输出：

```text
ok 12
err 不是数字
```

两点值得注意：

- `Ok` / `Err` 是**变体**，不是内建关键字。所以能 `match`、能 `print`、能被 `Display`
- `match` 要写 `_ =>` 兜底。`Result<T, E>` 是静态标注，运行期它仍是"载荷是 `any` 的 enum"，静态层不认为 `Ok` / `Err` 覆盖了全部

第二条初看别扭，但它是 `Result<T, E>` 的代价：两个类型参数只是标注，不改变运行期结构。

## 往外传错误：`match` + `return`

Rua **没有** `?` 用来传 `Result`。往上抛错要写全：

```rua
fn get(s: string) -> Result<int, string> {
    return match parse(s) {
        Ok(n) => Ok(n + 1),
        Err(e) => Err(e),
        _ => Err("未知"),
    };
}
```

看着啰嗦。取舍是：`?` 一旦接管 `Result`，读代码时就得多记住一条隐式控制流；而 Rua 的定位是"宿主里可改的那一层"，可读性比少写几个字重要。

## `?` 只管 None

`e?` 的语义是：**`e` 为空就让整个函数返回 `None`，否则取出里面的值**。它只对可空标注（`T?` / `any?`）生效。

```rua
{{#include ../../examples/optional.rua}}
```

输出：

```text
4
None
```

`twice` 返回 `int?`，`find(...)?` 一旦拿到 `None` 就直接把 `None` 交给调用方——`v * 2` 根本不会执行。

所以 `?` 的用法和 Rust 正好错开：Rust 的 `?` 传播 `Err`，Rua 的 `?` 传播 `None`。写成 `fn f() -> Result<int, string>` 里用 `?`，编译期会直接拒掉：

```text
compilation failed: `?` is only allowed in functions whose return type is nullable (`T?` / `any?`)
```

## 为什么越界不进 Result

越界、除零、溢出是**程序错了**。做成 `Result` 会让每个下标访问都变成 `match`，脚本会没法读。

这条和 Rust 一致：Rust 的索引越界也是 panic，不是 `Option`。

真实报错长这样：

```text
runtime error: index out of bounds (4:12): index 100000 is out of bounds (length 1)
```

带行列号，退出码 1。

## 下一章

`Result` 和 `?` 之外，还剩"代码怎么分文件"。接下来看模块。
