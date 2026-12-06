# ADR-051：先看机器码，再决定改什么——`AddI` 否掉，真正的瓶颈是 tag 分派

状态：已采纳（`AddI` 不做；新增 `RUA_AOT_CLIF` 调试开关）
日期：2026-12-06

## 1. 为什么要先看机器码

前三轮（ADR-048/049/050）都在字节码层面数指令条数，结论一次比一次保守：
`Move` 折对在热循环里是 0 条、`checked_at` 在循环里是 0 条。原因很简单——
**字节码条数和机器指令条数不是一个东西**。一条 `Add` 可能变成 10 条机器码，
也可能变成 2 条。不看中间表示就只能靠猜，所以这次先加开关：

```
RUA_AOT_CLIF=1 rua-aot build x.ruab -o x.exe 2> clif.txt
```

`rua-codegen/src/emit.rs` 在 `define_function` 之前把 `ctx.func` 打出来。
这是排障用的正式资产，以后判断"某条字节码到底多贵"都靠它。

## 2. `AddI` 否掉

原本排队第 2 项是新增 `AddI dst, src, imm`，把 `i += 1` 的
`LoadConst k; Add d,s,k` 两条并成一条。看 `01_int_aot::hot` 的 CLIF：

```
block27:
    v84 = load.i64 v76+40       ; 左操作数 payload
    v85 = load.i64 v76+56       ; 右操作数 payload
    v86, v87 = sadd_overflow v84, v85
```

常量那条根本不在——`LoadConst` 早已被折成 `iconst` 并且进了操作数，
x86 后端会出 `add r, imm`。**`AddI` 在 AOT/JIT 侧的收益是 0**，只剩下
"字节码少一条、解释器少一次分派"这点边角。而新增操作码要同步改 VM 分派、
disasm、JIT/AOT 支持面、`.ruab` 兼容五处，代价远大于收益。不做。

## 3. 真正贵的地方：每条算术都要跑一遍动态 tag 分派

同一个循环体，`s += i` 一条 `Add` 展开成（去掉 ip/steps 记账）：

```
    v81 = icmp_imm eq v78, 2      ; 左操作数是不是 Int
    v82 = icmp_imm eq v80, 2      ; 右操作数是不是 Int
    v83 = band v81, v82
    brif v83, block27, block28    ; 是 Int 走这里
block27: ... sadd_overflow ... 再 store tag=2 + store payload
block28:
    v89 = icmp_imm eq v78, 3      ; 不是 Int，那是不是 Float
    ... fadd 再 store tag=3 ...
block29: ... call fn8(...)        ; 都不是 → 调 helper 走通用路径
```

也就是**每条算术 = 2 次 load + 2 次 cmp + band + brif + 结果 2 次 store
+ 三条分支路径**，再叠上每条字节码一次 `iadd_imm`（ip/steps 记账）和一次
`jump`。所以一字节码 ≈ 1ns、`01_int` 比 Rust 慢 20× 不是"某条指令多余的
问题"，是**每个操作都要在运行期重新确认类型**。

这也解释了之前那些数字为什么拧不动：删一条 `Move`、省一条 `LoadConst`，
在 10 条机器码里占不到一处分支预测，量出来自然全是噪声。

## 4. 下一步的靶子（按收益/风险排序）

1. **`type_meta` 驱动的单态快路径**（首选）。S6 修好的类型旁表正好是干这个的：
   两个操作数槽都标了 `Int` 且不可空，就跳过分派，直接 `sadd_overflow`
   + 一次 store，float 分支和 helper 兜底整段不生成。CLIF 里那 7 条能省掉，
   估计 `01_int` 能从 11.5ms 掉到 5ms 量级。前提是**局部变量要标类型**
   （`let i: int = 0`）——这正是"标了才管"模型该兑现的地方，基准也要跟着标。
2. **ip / steps 记账**：现在每字节码一条 `iadd_imm` 传给下一个 block 的
   block 参数。全部跳转都是静态的（`go(ip)`），ip 本身可以完全编译期常量，
   只有 steps 计数需要动态值——这一项要改超时的记账粒度，得单独设计。
3. **调用路径**：`fib(26)` 69ns/次调用，一次调用要穿 4 道 Rust 门
   （`rua_h_gccheck` → `rua_h_call` → `jit_call` → `rua_h_ret`）。
   要做成机器码直调，属于 ABI 级改动，放在单态快路径之后再谈。

顺带否掉一个假设：把 `INLINE_PCT` 从 55 调到 0（`main` 也编）实测
`03_call` 8.36ms、`04_fib` 16.88ms，与不编时（8.40 / 17.55）无差别。
说明这两个基准的瓶颈全在调用 helper 里，不在"main 被解释"。
55% 这个阈值维持不变。
