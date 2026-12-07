# ADR-042：位运算落地、`string.len/substr`、`CheckNotNone`

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-syntax`（词法 `&` `^`、解析的位运算层）、`rua-analysis`（位运算类型规则）、
  `rua-compile`（算子映射、字面量静态类型、`CheckNotNone` 插点）、`rua-vm`（
  五个位的 arm、`arith` 的 int-only 分支、`null_access`）、`rua-std`（两个字符串宿主函数）

## 背景

用户把自己撞到的缺口列了一遍：`"abc".len()` 报"没有方法"、`"abc".nope()` 报内部文案、
`array.sort/map/filter/slice`、`string.substr/split_lines`、`int` 上的方法、
位运算 `& | ^ << >>`、AOT。这一份处理其中三件与语言核心相关的：

1. `string.len` / `string.substr`（外加 `nope` 的文案）
2. `CheckNotNone`（`T?` 位置取字段/调方法前的运行期检查）
3. 位运算 `& | ^ << >>`

剩下的（`array` 高阶方法、`int` 方法、AOT）不在这一份里。

## 一、`CheckNotNone`：把静态检查的漏网补上

ADR-005 §3.1 里 `CheckNotNone = 0x31` 一直是**只有编号、没有实现**的状态——
和 ADR-041 之前的 `CheckType` 一样。`T?` 的可空性在静态层管得住直写的
`p.x`（`p: P?` 时分析层会要求先 `as P`），但两条路会漏：

- `let p: P? = find(); if p != None { p.x }` —— 空性收窄只在 `if` 体内成立，
  跨函数、跨 `match` 之后就靠不住；
- 动态值被标注成 `T?` 之后（`b: array = a; let p: P? = b[0]`），静态已经断了链。

漏的后果不是"报个错"，而是 `GetFieldDyn` 撞上一个不是对象的槽，报一句
用户看不懂的内部文案。所以补一条指令：

```
CheckNotNone a        ; a = 槽号，值是 None 就抛 NullAccess
```

报错文案带上 ADR-029 的出路：

> 这个值是 None：标注是可空的（`T?`），要先用 `as T` 断言或用 `?` 取出值

`#[cold] #[inline(never)] fn null_access` 单独放，热路径只剩一次 tag 比较。
插点只有两处：`ExprKind::Field` 的 `GetFieldDyn` 前，和 `method_call` 里算出
接收者类型之后。**只在接收者是单段路径（变量名）且该变量标注带 `?` 时**才发——
其余情况静态层已经管住，多插一条就是纯开销（ADR-041 的教训：入口检查全插时
`03_call` +25%）。

## 二、位运算

### 已经是备好的地基

`op.rs` 里 `BitAnd 0x16 / BitOr 0x17 / BitXor 0x18 / Shl 0x19 / Shr 0x1A`
和助记符都在，ADR-005 §3.2 的语义也写好了（"移位量 ≥ 64 时为 0，不 panic"）
——缺的是从词法到 VM 的整条链。

### 词法：`&` `^` 加 token，`<<` `>>` **不加**

`&` 与 `^` 原来会落到 `_ =>` 报"无法识别的字符"。加两个 `Punct::Amp` /
`Punct::Caret` 就够了（`|` 早就有，`Punct::Pipe`，此前只服务模式 `A | B`）。

`<<` / `>>` 故意**不**做成词法 token。原因只有一个：

```
let g: array<array<int>> = ...;
```

类型里的 `>>` 是两个 `>`。词法器一旦贪心吐一个 `Shr`，类型解析就得在"少吃了
半个"的状态里往下走 —— 而类型解析是纯递归下降，没有回退点；要么在类型层
维护一个"待补的半个 `>`"标志（脏），要么拆 token（更脏）。

把移位放在**表达式**层认：两个相邻（`span.start == span.end`）且同一行的
`<`/`>` 视为移位。类型解析根本不走表达式层，两边各归各的，代价只是
`a < < b` 不算移位（本来也没人这么写）。

### 优先级：跟 Rust，不跟 C

```
! > * / % > + - > << >> > & > ^ > | > < <= > >= > == != > && > ||
```

C 的顺序里 `&` 比 `==` 松，于是 `a & b == 0` 读成 `a & (b == 0)` ——
用一个返回 `bool` 的表达式去做位与，是几十年的踩坑源。Rust 把位运算整层
提到比较之上，这里跟随。

### 类型：只认 int，不做隐式截断

分析层直接拦：

```
1.5 & 1     // ❌ `&` 的左操作数要是 int，这里是 float
```

不截断的理由和 ADR-032 的"溢出必须报错"同源：把 3.9 悄悄算成 3，是一个
合法的数，错误会一路流到几百行之后才露头。想截断就写 `to_int(x)`。

结果类型：两边都静态证明成 `int` 时结果 `int`，否则 `dyn`（`proven_ty` 同步扩展）。

### 运行期

`arith()` 里单独一支（不混进数值分派）：

- `& | ^` 直接用 Rust 运算符，不会溢出；
- `<<`：`checked_shl`，移量 ≥ 64 或为负按 ADR-005 的口径处理，左移全移出得 `0`；
- `>>`：**算术右移**，负数补符号位（`-8 >> 1 == -4`，`-1 >> 70 == -1`）；
- 移位量为负数报运行时错误（`TypeMismatch`，文案"移位量不能是负数"）。

主循环里单独列一支 `Op::BitAnd | ... => arith(...)`，和算术那支形状一致但
分开写：ADR-041 的教训是主循环对代码体积极敏感，能不动上面那支就不动。

## 三、`string.len` / `string.substr`

`len` 的符号早在 `compile_graph` 的预登记表里，但 `rua-std` 的 `install_string`
只给 array/dict 挂了实现，所以 `"abc".len()` 报"宿主没挂这个实现"。补两条：

| 方法 | 签名 | 口径 |
| --- | --- | --- |
| `len` | `(string) -> int` | **字符**数：`"中文".len() == 2` |
| `substr` | `(string, int, int) -> (string)` | `(起点, 长度)`，按字符；负起点报错，越界按 Python 切片截断 |

按字符不按字节，和 `index_of` / `split("")` / `s[i]` 一致：语言里所有字符串
下标都是字符口径，标准库不单独按字节开一个例外（否则 `index_of` 返回的是
字符下标、`substr` 吃的是字节下标，两者拼起来就是错的）。

`len` / `substr` 只给方法形式，没有 `string::len(s)`：一个字符串的长度没有
第二个参数要传，方法形式就够了。

### `"abc".nope()` 的文案

原来报"方法名 `nope` 不在符号表里（加内建方法时要同步 `compile_graph` 的
预登记表）"——这是写给编译器维护者的。原因是 `static_ty_of` 不认字符串字面量，
`builtin_ty` 为 `None`，走到了内部文案分支。

修法：`static_ty_of` 认 `Str` / `Interp` / `Bool` / `None` 字面量，
`method_call` 里 `self.slot_ty(r).or_else(|| self.static_ty_of(recv))`。现在报：

> `string` 没有方法 `nope`

## 未覆盖

- `array.sort/map/filter/slice`：`sort` 要吃比较器（函数值回调 + 稳定性约定），
  口径还没定；其余三个要定"返回新数组还是切片视图"。
- `string.split_lines`：等 `split` 的分隔符口径统一之后再补。
- `int` 上的方法（`abs` / `to_string` / `clamp`）：现在走 `math::abs(x)`，
  要不要开方法形式是口味问题，不是能力问题。
- 复合赋值 `&=` `|=` `^=` `<<=` `>>=`：**已补**（本 ADR 落地后追加）。三条左值路径
  （局部槽 / `SetFieldDyn` / `ArraySet`）都走"读 → 算 → 写"，左值只求值一次；
  `<<=` / `>>=` 在词法层按三字符优先于 `<=` / `>=`。测试：`e2e::bitwise_compound_assign_*`。
- AOT。
