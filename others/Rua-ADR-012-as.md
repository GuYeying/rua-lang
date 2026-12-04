# ADR-012：`as` 是运行期类型断言

- 状态：已实现
- 日期：2026-12-04
- 影响面：`rua-syntax`（lexer、ast、parser）、`rua-analysis`（`expr`）、`rua-compile`（`emit`）、`rua-vm`（`Panic`、`op_is_type`）

## 背景

`03-与-Rust-的差异.md` 里记着一个真实缺口：**Rua 没有任何类型转换**。
更要命的是 `any` 一旦出现，静态类型链就断了——一个 `any` 参数会让整条调用链
退回动态路径，AOT/JIT 都无法为它生成快路径。

需要一个"从这里开始，我知道它是 `T`"的语法。

## 决定

`e as T` 做**运行期类型断言**，不是转换。

```rua
let x: any = get();
let n = x as int;       // 实际是 int → 通过；实际是 float → Panic
let p = x as Point;     // 实际是 Point → 通过；否则 Panic
```

### 不叫"转换"的理由

`1.9 as int` 在 Rust 里得到 `1`（截断）。Rua **不这么做**，直接 `Panic`。

因为截断是最难查的一类 bug：它不报错、结果"看起来合理"、错位几行之后才发散。
而 Rua 的分工一直很清楚：

- **可预测的错用** → `Result`（文件不存在、解析失败）
- **不可预测的错用** → `Panic`（除零、越界、类型断言失败）

"我以为它是 `int`"属于后者：写下 `as int` 的人已经声称知道类型，猜错就是逻辑错误。

要转换语义请用 M4 的标准库：`to_int(x)` 显式截断，且永不失败。

### 为什么这对 AOT 是关键一环

断言之后，编译器**重启类型推导**：

```rua
fn hot(n: int) -> int { ... }

fn main() {
    let x: any = read();
    hot(x as int);       // 这里之后，n 在 hot 内部是精确的 int
}
```

纯度不再是"整条链报废"，而是"在边界处检查一次，后面继续快"。
这就是把 `any` 的污染限制在一个点上，而不是让它顺着调用链扩散。

## 实现

### 编译

```
IsType  ok, s, type_id     // 只回答是/不是，不抛错
JumpIfNot ok, →panic
Move    dst, s             // 断言不改表示，直接搬
Jump    →end
panic:
LoadConst msg, "`as` 断言失败：这个值不是 int"
Panic   msg
end:
```

`as any`（目标是 `Dynamic`）跳过全部检查，只发一条 `Move` —— 什么值都是 `any`。

### `type_id` 的编号空间必须分段

内建类型住在 `0x100` 段，用户类型住在 `0..` 段（它们的 id 就是
`Unit.types` 的下标，反射靠这个下标直接取 descriptor）。

**两段不重叠是硬要求**：否则一个 id 恰好是 `0x103` 的 struct 会被
`x as int` 误判成整数。`Ty::type_id()` 与 `vm::op_is_type` 用的是同一套常量。

### `Panic` 指令

在此之前 `Op::Panic` 只有定义、没有实现（从未被 emit 生成过）。
现在补上：读 `stack[a]` 的字符串当错误消息，抛 `ErrorKind::UserError`。

消息在**编译期**拼好（目标类型名是静态已知的），运行期零格式化开销。
代价是消息里没有"实际是什么类型"——那需要在 VM 里拼串，为了一个错误路径不值得。

## 语义细则

| 写法 | `x` 是 `None` | `x` 类型匹配 | `x` 类型不匹配 |
| --- | --- | --- | --- |
| `x as Point` | Panic | 通过 | Panic |
| `x as Point?` | 通过（保持 None） | 通过 | Panic |
| `x as any` | 通过 | 通过 | 通过 |

- **不隐式提升**：`1.0 as int` 报错，不转。
- **容器**：`x as array<int>` 只检查"是不是数组"（`type_id` 与 `array` 相同），
  元素类型编译期已查过，运行期不逐元素验证。
- **优先级**：高于 `*` `/`，低于一元 `-`。`-1 as int` 读成 `(-1) as int`。

## 测试

`crates/rua/tests/e2e.rs`：

- `as_narrows_any_to_int`
- `as_accepts_matching_struct`
- `as_rejects_wrong_scalar_and_panics`
- `as_any_is_a_noop`
