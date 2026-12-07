# ADR-026：`?` 的静态消解、类型参数拒绝、可空判空

状态：已实施（2026-12-04）

关联：ADR-007（错误处理）、ADR-013（容器标注）、ADR-020（函数形状）、ADR-025（`Option` 退役）

---

## 1. `?` 是上抛，不是解包

`Option` 退役后容易留下一个误解：以为 VM 里有 `Some(x)` 这样的包装对象，`?` 负责拆开它。没有。

- `Value::None` 是 `Value` 枚举的独立变体，不是 `Some(None)`；
- `Some(x)` 在退役前是恒等函数（返回 `x` 本身），从来没包装过；
- `T?` 只是编译期 `TyRef.nullable` 标志，`int` 与 `int?` 在槽里是同一个 `Value::Int`。

`TryPropagate` 做的是提前返回：

| 值 | 行为 |
| --- | --- |
| `None` | 整个函数返回 `None` |
| `dict` 且 `ok == false` | 整个字典上抛 |
| `dict` 且 `ok == true` | 取 `value` 放进目标槽 |
| 其它 | 原样放进目标槽 |

所以它同时服务 `T?` 和 `Result`，一条指令两件事。

---

## 2. 静态能证明非空就消解

`TryPropagate` 在 VM 里是 `#[inline(never)]` 的独立函数（M3.6：复杂逻辑不留在主循环），一次算上 call、`Value::clone`、match，实测比普通指令贵：

| 1e6 次 | best |
| --- | --- |
| 没有 `?` | 112.47 ms |
| 有 `?`，内层 `int?` | 119.21 ms |
| 有 `?`，内层 `int` | 109.82 ms |

每次约 8~10 ns。既然内层静态非空时这个检查恒真，就在 emit 层直接换成 `Move`。

### 判定来源

只认两种能拿到**带 `?` 的签名**的写法：

| 写法 | 依据 |
| --- | --- |
| `v?` | 局部变量的 `TyRef`（标注或类型表） |
| `f()?` | 本模块函数的 `FnSig.ret` |

字段、下标、跨模块调用查不到带 `?` 的返回类型，一律保守保留检查。

### 例外（不消解）

- `nullable == true`：`int?`、`any?`、`P?` 都可能返回 `None`；
- `Ty::Dynamic`：`any`；
- `Ty::Dict` / `DictOf`：可能是 `Result`；
- `Ty::Named("Result")`：**最容易踩的一个**。`Result` 是具名类型，但底层就是 dict，`ok: false` 必须上抛。第一版忘了排除它，三条 e2e 立刻挂（`Add` 不支持 `Dict` 与 `Int`）。

### 为什么安全

`as` 是断言，失败就 `Panic`，不会静默产生 `None`。所以静态类型是 `int` 的槽里不可能是 `None`，删掉检查不改变语义。

---

## 3. 类型参数：只有 `array` / `dict` 能带

`TypeRef.args` 是通用字段，解析器对任何名字都接受 `X<...>`。但 `check_type_ref` 以前只看 `name`：

```rua
fn f() -> Result<int, string> { Ok(1) }      // 检查通过
fn g(p: P<NoSuchType>) -> int { p.x }        // 检查通过
```

两个实参一个都没验，写什么都过。这是"文档说没有泛型、实现静默接受"的直接矛盾。

现在：`array` / `dict` 之后，任何非空 `args` 都报错；`Result` 给专属提示。

```rua
error: `Result` 不接受类型参数
  = 它就是普通字典（`#{ "ok": true, "value": ... }`）；取值要 `as`
```

> ⚠️ **本节的两条都被推翻了**（见 ADR-079）：
> ①"`Result` 不接受类型参数"→ 现在接**一到两个**（`Result<int, string>` 是
> `Ok` / `Err` 各自的载荷，`Result<int>` 是 `E = any` 的简写）；②"它就是普通字典"
> 在 ADR-028 就已经不成立（`Result` 是真的 enum，只是 `Ok` / `Err` 的载荷都是 `any`）。
> 原文保留作历史：当时的结论在当时的实现下是对的。

`function(int) -> int` 不受影响 —— 形参进 `fn_sig`，`args` 是空的。

---

## 4. 可空类型可以和 `None` 比

`comparable` 只看 `Ty`，看不到 `nullable`，于是 `int?` 判空会报"无法比较 `int` 和 `None`"。而 `p == None` 是可空值唯一的判空写法，这条路断了等于 `T?` 不能用。

现在 `==` / `!=` 下放行 `None` 与可空类型；`<` / `>` 仍按原规则（`None` 的大小没有意义）。

---

## 5. 改动位置

| 文件 | 内容 |
| --- | --- |
| `rua-compile/src/emit.rs` | `var_tyref`、`try_is_trivial`、`ExprKind::Try` 分支；`?` 报错文案去掉 `Option` |
| `rua-analysis/src/lib.rs` | `check_type_ref` 拒绝非容器类型参数 |
| `rua-analysis/src/types.rs` | `comparable` 收 `BinOp`，`None` 与可空类型放行 |
| `rua-analysis/tests/types.rs` | 新增 3 条：`Result` 带参数、具名类型带参数、`int? == None` |
| `doc/02-语言教程.md` | §`-> Result` 没有类型参数：补"写了报错" |

测试：311 → 314 条全过，20 个示例不变。
