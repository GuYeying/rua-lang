# ADR-036：`for` 对类型未知的值走运行期派发

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-compile`（`for` 的编译）、`rua-vm`（一条错误文案）

## 背景：先说清楚上一轮的错误判断

上一轮我在总结里说"`for x in it` 对自定义类型无法推进：不支持字段赋值，
`next(self)` 里 `self.i += 1` 写不出来，于是死循环"。

**这是错的。** 字段赋值一直有：`emit` 的 `ExprKind::Assign` 分支里，
`Field` 目标走 `SetFieldDyn`、`Index` 目标走 `ArraySet`，连 `+=` 都脱糖成了
读 → 算 → 写。下面这段当时就能跑，打印 1 2 3：

```rua
struct Counter { i: int, n: int }
impl Counter {
    fn next(self) -> int? {
        if self.i >= self.n { return None; }
        self.i += 1;
        self.i
    }
}
fn main() -> int {
    let c = Counter { i: 0, n: 3 };
    for x in c { print(x); }
    0
}
```

误判的来源：我只读了 `assign_target`，那个函数是"目标既不是字段也不是下标"
时的兜底，报错文案"只支持给变量赋值"写得很像全局结论。实际上字段和下标的
赋值在调用它之前就已经各自处理完了。上一轮卡死的那个脚本是 `next` 里忘了
推进状态（恒返回 1），是脚本写错，不是语言缺陷。

**但顺着这条线查下去，查到了两个真的问题。**

## 真问题一：静态类型未知时，`for` 一律当数组

```rua
fn make() -> any { Counter { i: 0, n: 3 } }

for x in make() { print(x); }
// 运行时错误：类型不匹配: `len` 需要 array
```

`emit` 的判断是"静态类型是具名 struct 且有 `next` → 走协议，否则当数组"。
`make()` 的返回类型是 `any`，于是走数组循环，`ArrayLen` 在一个对象上炸掉。

这个错误尤其刺眼，因为上一轮刚把 `has` 改成认方法表（ADR-034）：同一个值
`v has Iterator` 通过，`for x in v` 却说"这不是数组"。双轨又对不上，只是
这次对不上的是 `for` 而不是 `has`。

## 真问题二：具名 struct 没有 `next` 时，错误在运行期才出现

```rua
struct P { v: int }
let p = P { v: 1 };
for x in p { }        // 运行时：`len` 需要 array
```

静态类型明明是 `P`，全程序的 impl 表里有没有 `next` 编译期一查就知道，
却要等运行期报一个提都不提 `P` 的错误。

## 决定

`for` 按被迭代值的静态类型分四条路：

| 静态类型 | 走法 |
| --- | --- |
| 具名类型，有 `next` | 静态调用（`Op::Call`，下标编译期定死） |
| 具名类型，没有 `next` | **编译错误**：`` `P` 没有 `next` 方法，不能 `for` `` |
| `array` / `array<T>` | 下标循环（不变） |
| 类型未知（`any`、`object`、推不出来） | **运行期派发** |
| 其它具体类型（`int` / `string` / `dict` …） | **编译错误**：`` `int` 不能 `for` `` |

运行期派发用两条现成指令，不新增操作码：

```text
IsType t, it, array        ; 是数组吗（type_id 0x107）
JumpIfNot t -> dyn
<下标循环>
Jump -> end
dyn:
<调 next 的循环：CallMethodDyn，aux = "next" 的 SymbolId>
end:
```

- `IsType` 只在循环外判一次，每轮不多一次分支。
- `CallMethodDyn` 本来就支持 array / dict / object 三种接收者，这里只会命中
  object 那一路；找不到方法时它就是"这个类型没有 `next`"。
- 代价是代码体积翻倍（两条完整循环），但只有静态看不见类型的 `for` 付这个
  代价。

顺带把动态分派的错误文案补上实际类型：以前是
`` `next` 的接收者不是对象（动态分派只认 struct 实例） ``，现在
`` `next` 不能在 `int` 上调用：动态分派只认 struct 实例 ``。`for x in 3`
至少能看出自己在 for 什么。

## 为什么不是"把 `for` 改成只认数组"

那样 ADR-027 的迭代器协议就白写了，而自定义集合（`Countdown`、文件行、
查询结果）是最常见的 `for` 目标。协议本身是好的，缺的只是类型未知时的入口。

## 为什么不是新增一条 `IterNext` 指令

需要下标 / 已开始标志这类**循环状态**，要么再加一个状态槽（`for` 每层都要
多一个槽），要么把下标藏进迭代器对象（对数组是非法副作用）。用 `IsType` 分
两条循环，状态各自留在自己那份代码里，最简单，也不用动指令编码、反汇编和
`Op` 的编号约定。

## 已知代价与遗留

- **动态 `for` 检查不到协议**：`next` 返回非 `T?` 时，静态可见的会编译报错，
  类型是 `any` 的检查不了 —— 返回值永远不是 `None`，循环不终止。文档
  （`doc/02` §8）写明了这条，不假装能查。
- **元素类型只能是 `any`**：迭代器本身是 `any`，元素自然推不出来，
  `sum + (x as int)` 要断言。类型信息本来就不存在，不编一个出来。
- **`for` 消耗源对象**：`self.n` 改的是那个对象（引用语义），`for` 结束后它
  停在末尾，再 `for` 一遍什么也没有。这是迭代器语义，不是 bug，已写进教程。
- **`dict` 不能直接 `for`**：要遍历用 `keys()` / `values()`。现在编译期就报
  `` `dict` 不能 `for` ``，不用等到运行期。

## 测试

- `for_over_an_any_iterator_still_uses_next`：`fn make() -> any` 返回迭代器，
  求和 6
- `for_over_an_any_array_still_indexes`：`fn make() -> any` 返回数组，
  求和 42
- `for_over_a_struct_without_next_is_a_compile_error`：编译期报"没有 `next` 方法"，
  并带出 `fn next(self) -> T?` 的修法
- `for_over_a_non_iterable_runtime_value_names_the_type`：`for x in 3` 的运行期
  错误里带 `int`
- 既有的 `for_uses_next_when_type_has_it`、`for_over_array` 仍绿

`doc/02` §8 补了"迭代器一次性、`for` 推进它本身"与"类型未知时运行期判断"两段。
