# ADR-029 `?` 只管 `None`，`Result` 回到普通类型

- 状态：已采纳（已实施）
- 日期：2026-12-05
- 影响面：`rua-analysis`、`rua-compile`、`rua-vm`、`examples/try.rua`、文档

## 1. 背景

ADR-007 给了 Rua 两种"没有正常值"的表达：`Result`（带错误原因）和 `T?`（只标"可能为空"）。
`?` 同时服务两者，靠 `$tag` 判断：

| 值 | `?` 的行为 |
| --- | --- |
| `None` | 提前返回 `None` |
| `Result::Err` | 整个值上抛 |
| `Result::Ok` | 取出载荷继续 |
| 其它 | 原样透传 |

ADR-028 第 5 步把 `Ok` / `Err` 降成 `std.result` 里的真变体之后，`?` 的实现是"读 `$tag` 比数字"，
`TryPropagate` 还带了一个"成功变体的 tag"参数，静态类型也要为 `Result` 单开一支（取 `Ok` 的载荷）。

用户指出这个模型不对：**`Result` 本质是类型，`?` 的核心语义是"这个值是不是 `None`"**。
`Result` 参与 `?` 不是"错误传播"的一部分，而是把两件独立的事捆在了一个操作符上。

## 2. 决策

**`?` 只处理 `None`。`Result` 是普通类型，没有任何语法特权。**

- `?` 的规则只剩一条：值是 `None` 就提前 `return None`，其余原样透传。
- 因此 `?` 只能出现在返回**可空标注**（`T?` / `any?`）的函数里 —— 只有那种返回类型装得下 `None`。
  例外：没写返回标注的函数不检查（半强类型"标了才管"的既有口径，`check_value` 也一样），
  这时 `?` 照常生成，`None` 被当返回值丢给调用方。所以文档与示例一律标返回类型。
- `Ok(5)?` 还是 `Ok(5)`：既不解包载荷，也不上抛 `Err`。
- 错误传播一律 `match` + `return`：

```rua
fn half(a: int) -> Result {
    return match divide(a, 2) {
        Ok(q) => Ok(q),
        Err(e) => Err(e),
    };
}
```

## 3. 理由

1. **一个操作符管两套传播规则，静态上说不清。** 没有 `Try` trait（ADR-027 已明确不做关联类型、
   不做泛型 bound），"`?` 能用在哪些返回类型上"只能硬编码类型名。硬编码 `Result` + `nullable`
   两条路径，等于让编译器认一个标准库名字来决定语法行为 —— 而 `Result` 按 ADR-028 已经是
   纯 `.rua` 源码、可以被用户重定义的东西。
2. **`Result` 一旦能被 `?` 解包，它就不是"普通类型"了。** ADR-028 的目标是让 `Result` 变成
   `std.result` 里的一个 enum，和用户自己写的 `enum` 完全同构。保留 `?` 的特权，这个目标只完成一半：
   `Result` 依然有编译器内建知识，只是从 `Builtin::OkVal` 换成了 `desc.name == "Result"`。
3. **语义可以分别学。** "值可能为空"是 `T?` 一件事，"操作失败要带原因"是 `Result` 一件事。
   两者混在一个 `?` 上，解释成本高于省下的几行 `match`。
4. **代价明确且局部。** 多层链要一层层写 `Err(e) => Err(e)`。Rua 没有泛型，本来也没法用
   `impl From` 做错误转换，`?` 在 `Result` 上能省的只是"一次 `match` 的样板"，而不是类型工作。

## 4. 实施要点

### 4.1 emit：`ret_try_ok` 只看 `nullable`

```rust
c.ret_try_ok = decl.ret.as_ref().is_none_or(|t| t.nullable);
```

诊断文案改成「`?` 只能用在返回可空标注（`T?` / `any?`）的函数里」。`TryPropagate` 不再写 tag，
`Instr::new(Op::TryPropagate, dst, t, 0, 0)`。

### 4.2 VM：`try_propagate` 只剩一条分支

```text
value == None  →  把 None 写进返回槽，提前返回
其余           →  原样透传
```

签名去掉 `ok_tag`，不再读 `desc.name`、不再 `GetFieldDyn("$tag")`。

### 4.3 分析层：`Try` 的静态类型

回到「内层类型去掉 nullable」：

```rust
let mut t = self.expr(inner);
t.nullable = false;
t
```

ADR-028 5b 加的「内层是 `Result` 就取 `Ok` 载荷」那一支删掉。

### 4.4 示例与测试

- `examples/try.rua`：`double` 改成 `return match parse_positive(n) { Ok(v) => Ok(v * 2), Err(e) => Err(e) };`，
  `main` 用 `match double(-3) { .. }`。输出 `Ok(42)` / `Err(必须为正数)` / `失败：必须为正数`。
- `doc/examples/all.rua` 的 `half` 同样改成 `match` 版本，其余输出不变。
- `e2e.rs` 的 `?` 组重写为可空语义：解包、上抛、三层链；另加两条锁边界的用例 ——
  `try_operator_does_not_unwrap_result`（`Ok(41)?` 仍是 `Ok(41)`）和
  `try_operator_rejects_result_return`（`-> Result` 里用 `?` 编译错）。
  `Result` 的传播由 `result_propagates_with_match` / `result_chain_keeps_the_first_error` 覆盖。

## 5. 被否掉的替代方案

- **只改文档、不改实现**：文档说"`?` 只管 `None`"，实现仍解包 `Ok`。等于让文档撒谎，
  而且 `Ok(5)?` 的静态类型还是错的（`5` 而不是 `Ok(5)`）。
- **给 `Result` 加个普通方法承担传播**（如 `unwrap_or_return`）：没有泛型、没有 `?` 之外的控制流，
  方法只能返回 `any?` 之类的东西，反而把两套语义又搅在一起。要做也得等真正的 `Try` 机制。
- **让 `?` 只对 `Result` 生效、去掉 `None`**：方向反了 —— `None` 才是"没有值"的本义，
  而且可空标注是 Rua 替代 `Option` 的基础（ADR-025）。

## 6. 验证

- `cargo test -q --workspace`：**370** 全过（ADR-028 5b 后是 366；`?` 组从 6 条改成 8 条，
  其中 2 条是边界锁）。
- `examples/try.rua` → `Ok(42)` / `Err(必须为正数)` / `失败：必须为正数`。
- `doc/examples/all.rua` → `Point(3, 4)` / `12` / `Ok(5)` / `Ok(1)` / `Err(除以零)` / `x 大于 2` / `6`。

## 7. 影响

- `doc/02-语言教程.md` §12：`?` 从"上抛"一节独立成「`?` 只管"没有值"」，`Result` 的传播改由
  「match + return」一节示范。
- `doc/03-与-Rust-的差异.md`：`?` 那一行从"一样，但受返回类型限制"改成"不一样"，
  §6 重写为「`?` 不管 `Result`，只管 `None`」。
- `doc/05-能力边界.md`：能力清单、`std.result` 说明、`try/catch` 对照表同步。
- `std/result.rua` 头部注释：删掉"`?` 认这个类型"，改成"没有语法特权 + `match` 示范"。
- ADR-028 3f 的「`?` 读 `$tag`」「`?` 的静态类型是载荷」两节加"已被 ADR-029 撤掉"批注，
  原文保留作为当时的实现记录。
- ADR-007 加修订说明（见该文档末尾）。
