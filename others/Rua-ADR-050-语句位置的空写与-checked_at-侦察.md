# ADR-050：语句位置的空写消除，以及 `checked_at` 去重的前置侦察

状态：已采纳（`checked_at` 一项：侦察后判为不值得做）
日期：2026-12-06

## 1. 想做的事：用 `checked_at` 去重 `CheckType`

ADR-041 建了 `SlotType.checked_at`：记录"这个槽在第几条指令上做过类型检查"，
`0` 表示静态可证、根本没插检查。原本的设想是发射器在同一次检查已经发生过时
省掉重复的 `CheckType`。

**先量再改**：反汇编 `05_arr` / `06_obj` / `07_dict` 三个容器基准的 `main`，
`CheckType` 只出现在两处——

```
0002  CheckType  r2  #263     ; let a: array<int> = [] 之后（NewArray 的容器断言）
0021  CheckType  r1  #259     ; 函数末尾 LoadNone; Return 的返回类型兜底
```

**循环体内零条。** 全语料 1657 条指令里 `CheckType` 34 条（2.1%），全部落在
"入口断言"和"出口兜底"，没有一条能靠 `checked_at` 去掉。结论：这一项在热路径上的
可回收量是 0，不改。`checked_at` 字段继续留着（它此刻的作用是给 codegen 读，
区分"静态可证"与"运行期已检"，但既然检查点都不在循环里，它读不出收益）。

这条和 ADR-049 里两条被否掉的优化同属一类：**"看起来该省"不等于"省得出来"，
先看指令落在哪**。

## 2. 同一份反汇编暴露出来的真浪费：语句位置的 `LoadNone`

`06_obj` 的循环体里，`p.x = p.x + 1;` 展开成 7 条：

```
Move r8 r2        ; 接收者拷一份（给 SetFieldDyn，防别名）
Move r11 r2       ; 接收者再拷一份（给 GetFieldDyn）
GetFieldDyn r10 r11
LoadConst r11 #1
Add r9 r10 r11
SetFieldDyn r8 r9
LoadNone r7       ; ← 语句位置根本没人读这个值
```

最后那条 `LoadNone` 是空的：`Assign` 分支里 `+=` 形状（`if !self.discard`）
早就做了守卫，纯 `=` 形状漏了。`d[i] = v;`（`ArraySet`）同理。

修法：两处补上 `if !self.discard`（`emit.rs` 的 `Assign` 分支，`SetFieldDyn`
与 `ArraySet` 的纯赋值路径）。

### 实测（`bench/aot`，Rounds 9，min-of-9）

| 用例 | 改前 AOT | 改后 AOT | Δ |
| --- | --- | --- | --- |
| 06_obj（2M） | 90.70 ms | **84.72 ms** | −6.6% |
| 07_dict（200k） | 27.71 ms | **23.57 ms** | −15.0% |
| 05_arr（300k） | 27.53 ms | 28.15 ms | 噪声 |
| 01_int / 02_float / 03_call / 04_fib | — | — | 不变（循环里没有赋值语句） |

`06_obj` 循环体 24 → 20 条指令（每轮省 2 条），`07_dict` 13 → 12 条。
收益和指令数降幅对得上，不是噪声。

测试：259（workspace）/ 261（jit）/ 263（jit,jit-hooks）/ 2 条 AOT e2e 全绿。

## 3. 记下但没动的两处

- `SetFieldDyn` 与 `GetFieldDyn` 各自的接收者 `Move`（每轮 2 条）。看着像纯浪费，
  但它是**别名保护**：`p.x = <改写了 p 的表达式>` 时，写入必须落在求值前那份 `p` 上。
  真要去掉得先证明右值不写这个槽，属于需要数据流的小改动，留给以后的
  "`Move` 消减"专项。
- `07_dict` 里 `d[i] = i*2` 编成 `ArraySet`（运行期按 tag 分派 array/dict），
  不是 `DictSet`。语义正确，但意味着 dict 的写路径每次都要判 tag。
