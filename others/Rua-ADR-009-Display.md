# ADR-009：Display 协议（`print` 的编译期特化）

- 状态：已实现
- 日期：2026-12-03
- 前置：ADR-004（调用约定）、ADR-008（匿名函数 / 可调用对象）

## 1. 问题

`print(obj)` 目前一律输出 `<类型#槽号>`：

```
<disp::Plain#1>
```

这对调试够用，但任何要"给人看"的输出都得手写 `to_string` 再拼。语言面收敛清单里这是最后一块。

要回答三个问题：

1. 默认实现不实现？（是不是每个类型都该能打印）
2. 用户怎么接管？
3. 在哪一层接管 —— 编译期还是运行期？

## 2. 决策

| 问题 | 决策 | 理由 |
|---|---|---|
| 默认实现 | **不实现** | 对象没有"自然字符串形式"，硬造一个只会有歧义；`:debug` 格式已经够用 |
| 接管方式 | `impl Display for T { fn fmt(self) -> string }` | 借 Rust 的名字，实现上只认**方法名 `fmt` + 有 `self`** |
| 接管层 | **编译期特化**，不加指令、不改主循环、不改 descriptor | 见 §3 |

用户可直接写：

```rua
struct Point { x: int, y: int }

impl Display for Point {
    fn fmt(self) -> string {
        return "({self.x}, {self.y})";
    }
}

print(p)      // (1, 2)
```

## 3. 为什么不做运行期分派

`print` 是**内建函数**（`Builtin::Print`），在当前实现里是同步返回的：

```rust
self.stack[dst] = ...;   // 一次 write，然后接着下一条指令
```

要让它调用脚本函数，就得压一个新帧、跑完 `fmt`、把返回值取回来。而主循环是 `loop { match op { ... } }`，**没有办法在内建函数内部同步跑完一帧** —— 除非：

- **改主循环**：让内建函数能"请求压帧并暂停"，主循环变成状态机。这会同时改动 60 条指令的分派结构，且让最热的循环多一层判断（违反 M3.6 的代码体积规则，`01_int` 会掉到 46 ms）。
- **加一条指令**（比如 `PrintFmt`）：同样让主循环变胖。
- **改 descriptor 加 vtbl**：为一次打印引入全类型的方法表，维护量远超收益。

编译期特化的代价是**零运行期成本**：`print(p)` 编译成 `Call fmt` + `print` 两条指令，和手写 `print(p.fmt())` 一模一样。

## 4. 契约

```rua
impl Display for T {
    fn fmt(self) -> string { ... }
}
```

编译器只检查三件事：

1. 方法名是 `fmt`
2. `has_self == true`（能拿到 `self`）
3. 名字能通过 `names.name_of()` 解析到同一个 symbol

**不检查返回值类型**，也不检查 `impl Display for` 里的 `Display` 是否存在 —— 半强类型的一贯口径："标注了才管，动态解析不到就退到运行期"。`Display` 在这里只是一个给人和文档看的名字。

## 5. 静态类型判定（关键约束）

特化必须在**求值之前**判断类型，否则会误判。`print(p.fmt())` 如果求值后再看槽类型，看到的是"方法返回值"（string），把字符串当对象传给 `fmt`，直接崩。

因此只认两种能在求值前确定类型的表达式：

| 表达式 | 能确定类型？ |
|---|---|
| `p`（单段变量名） | ✅ 查槽类型标注/推导 |
| `Point { x: 1 }`（struct 字面量） | ✅ 类型名直接可得 |
| `p.fmt()`、`f()`、`a[i]` | ❌ 不特化，走默认路径 |

这一条把"看起来像对象"和"确实是对象"区分开了，也顺手挡掉了 `print(arr[0])` 这类会被误判成对象的下标访问。

## 6. 实现

`emit.rs` 的 `call()` 内建分支：

```rust
if matches!(b, Builtin::Print) && args.len() == 1 {
    if let Some(fmt) = self.fmt_of_expr(&args[0]) {
        let v = self.expr(&args[0])?;
        if v != dst + 1 {
            self.emit(Instr::new(Op::Move, dst + 1, v, 0, 0), span);
        }
        self.emit(Instr::new(Op::Call, dst, 1, 0, fmt), span);
        self.emit(Instr::new(Op::Move, dst + 1, dst, 0, 0), span);
        self.emit(call_builtin(dst, 1, Builtin::Print), span);
        return Ok(());
    }
    ...
}
```

三个约束要记住：

- **`dst+1` 必须是空闲的**。`Call` 的参数窗口固定从 `dst+1` 开始；`print` 的 `dst` 是刚分配的返回值槽，所以 `dst+1` 是临时区。`v != dst+1` 时的 `Move` 是兜底。
- **`Move dst+1, dst` 必须在 `Call` 之后**。先把 `fmt` 的返回值搬回参数窗口，再让 `print` 读它。
- **`self` 占参数 0**。`Call dst, 1, fmt` 的 `argc=1` 就是"只有 self，没有别的参数"。

生成的字节码（`print(p)`）：

```
Move      r4  r1          ; p 进参数窗口
Call      r3  argc=1  fn#0  ; self = r4
Move      r4  r3          ; 返回值搬回窗口
Call      r3  argc=1  builtin print
```

## 7. 局限（写清楚，不假装没有）

1. **动态类型不特化**。`let o: Object = p; print(o)` 走默认格式 `<类型#槽号>`。半强类型下这是可接受的：标注成 `Object` 就是主动放弃静态信息。
2. **插值和 `to_string` 不走 `fmt`**。`"{p}"` 里的对象仍然是 `<P#1>`。`ConcatN` / `ToString` 是 VM 指令，同 §3 的理由不能同步调脚本函数。要改就得让 `ConcatN` 也变成编译期展开，代价是插值段的槽分配和现在完全不同，v1 不做。
3. **没有格式化参数**（`{:.2}`）。这不是 Display 的范畴，进"以后再说"。
4. **不检查 `fmt` 的返回类型**。返回 `int` 也编译得过，`print` 会打 `42`。半强类型的一贯取舍。
5. **不校验 `fmt` 的参数个数**。`fn fmt(self, x: int)` 也会被当成 `fmt` 选中，而特化只传 `self`，运行期会读到窗口外的槽。编译期拿不到函数参数表（`MethodDesc` 只有 `name/func/has_self`），所以这条靠约定：**`fmt` 只接 `self`**。

## 8. 不做的事

- 不做 `Display` 的 trait 对象 / vtbl。
- 不做默认实现（不自动生成 `类型名 { x: 1 }` 之类的格式）。
- 不做 `to_string` / `ConcatN` 的自动 `fmt`。
- 不做 `Debug` / `Display` 两套协议区分。
- 不做 `print` 的多参数格式化（`print("{}", x)`）。

## 9. 顺带修掉的 bug

实现这条时发现 `ConcatN` 读段槽时**没有加 `frame_base`**：

```rust
let base = b;                  // 错：顶层帧 base=0 掩盖了它
let base = r!(b);              // 对
```

后果是**所有函数内部的字符串插值都读别人的槽位**。`print(plain())` 返回 `11` 而不是 `(1)`；`fmt` 里的 `"({self.x}, {self.y})"` 输出 `(1`。

202 条测试没抓到，因为插值用例都写在顶层（`frame_base == 0`）。已补三条回归测试（`interpolation_inside_function_frame` 等，见 `e2e.rs`）。

## 10. 验收

1. `struct P` + `impl Display for P`，`print(p)` 输出 `fmt` 的返回值。
2. 没有 `fmt` 的对象，`print(q)` 输出 `<模块::类型#槽号>`。
3. `print(42)` / `print("hello")` 不受影响。
4. `print(p.fmt())` 不重复调 `fmt`（不崩、不错位）。
5. `print(p)` 不踩坏调用者后面的变量：`print(p); print(p.fmt()); print(p); p.x + 41` 得 42。
6. 函数内部的插值正确：`fn wrap(a) { "[{a}]" }` → `[7]`。
7. 字节码不含新指令，`print(p)` 只有 `Call` + `Move`。
8. `01_int` 循环体仍是 7 条，性能不回退。
9. 全量测试 205 条通过。

前 8 条已实测通过，第 9 条 `cargo test --workspace` = 205 passed / 0 failed。
